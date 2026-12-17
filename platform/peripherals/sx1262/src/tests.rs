use super::*;
use core::{
    cell::Cell,
    future::{Future, pending},
    pin::pin,
    task::{Context, Poll, Waker},
};
use embedded_hal::digital::{ErrorType as DigitalErrorType, OutputPin};
use embedded_hal_async::spi::{ErrorKind, ErrorType as SpiErrorType, Operation};

const RX_DONE: u16 = 0x02;
const PREAMBLE_DETECTED: u16 = 0x04;
const CAD_DONE: u16 = 0x80;
const CAD_DETECTED: u16 = 0x100;

#[derive(Default)]
struct RadioState {
    flags: Cell<u16>,
    fail_next_io: Cell<bool>,
    cad_result: Cell<u16>,
    cad_scans: Cell<u32>,
    standby_commands: Cell<u32>,
    rx_starts: Cell<u32>,
    finish_on_standby: Cell<bool>,
}

struct Spi<'a>(&'a RadioState);

impl SpiErrorType for Spi<'_> {
    type Error = ErrorKind;
}

impl SpiDevice for Spi<'_> {
    async fn transaction(&mut self, ops: &mut [Operation<'_, u8>]) -> Result<(), Self::Error> {
        let radio = self.0;
        if radio.fail_next_io.replace(false) {
            return Err(ErrorKind::Other);
        }
        let Operation::Write(command) = &ops[0] else {
            panic!("missing SPI command");
        };
        let opcode = command[0];
        match opcode {
            0x02 => radio.flags.set(0), // ClearIrqStatus
            0x80 => {
                // SetStandby
                radio.standby_commands.set(radio.standby_commands.get() + 1);
                if radio.finish_on_standby.replace(false) {
                    radio.flags.set(RX_DONE);
                }
            }
            0x82 => radio.rx_starts.set(radio.rx_starts.get() + 1), // SetRx
            0xc5 => {
                // SetCad
                radio.cad_scans.set(radio.cad_scans.get() + 1);
                radio.flags.set(radio.cad_result.get());
            }
            _ => {}
        }
        match (opcode, ops) {
            (0x12, [_, Operation::Read(status), Operation::Read(data)]) => {
                status.fill(0x24);
                data.copy_from_slice(&radio.flags.get().to_be_bytes());
            }
            (0x13, [_, Operation::Read(status), Operation::Read(data)]) => {
                status.fill(0x24);
                data.copy_from_slice(&[1, 0]);
            }
            (0x1e, [_, Operation::Read(data)]) => data.fill(0x42),
            (_, ops) => {
                for op in ops {
                    if let Operation::Read(buffer) = op {
                        buffer.fill(0);
                    }
                }
            }
        }
        Ok(())
    }
}

struct Pin;

impl DigitalErrorType for Pin {
    type Error = core::convert::Infallible;
}

impl OutputPin for Pin {
    fn set_high(&mut self) -> Result<(), Self::Error> {
        Ok(())
    }
    fn set_low(&mut self) -> Result<(), Self::Error> {
        Ok(())
    }
}

impl Wait for Pin {
    async fn wait_for_high(&mut self) -> Result<(), Self::Error> {
        pending().await
    }
    async fn wait_for_low(&mut self) -> Result<(), Self::Error> {
        Ok(())
    }
    async fn wait_for_rising_edge(&mut self) -> Result<(), Self::Error> {
        pending().await
    }
    async fn wait_for_falling_edge(&mut self) -> Result<(), Self::Error> {
        pending().await
    }
    async fn wait_for_any_edge(&mut self) -> Result<(), Self::Error> {
        pending().await
    }
}

struct Delay;

impl DelayNs for Delay {
    async fn delay_ns(&mut self, _: u32) {}
}

fn run<T>(future: impl Future<Output = T>) -> T {
    let Poll::Ready(result) = pin!(future).poll(&mut Context::from_waker(Waker::noop())) else {
        panic!("radio waited for a GPIO interrupt");
    };
    result
}

fn new_radio(state: &RadioState) -> Sx1262<Spi<'_>, Pin, Pin, Delay> {
    Sx1262::new(
        Spi(state),
        Pin,
        Pin,
        Pin,
        None,
        Delay,
        BoardConfig::heltec_v3(),
    )
}

fn config() -> RadioConfig {
    RadioConfig {
        receive_frequency_hz: 869_618_000,
        spreading_factor: config::SpreadingFactor::Sf8,
        bandwidth: config::Bandwidth::Khz62_5,
        coding_rate: config::CodingRate::Cr4_8,
        transmit_power_dbm: 14,
        rx_boost: true,
        fem_rx_gain: true,
        fem_tx_gain: true,
    }
}

fn start(state: &RadioState) -> Sx1262<Spi<'_>, Pin, Pin, Delay> {
    let mut radio = new_radio(state);
    run(radio.start(config())).unwrap();
    run(radio.start_receive()).unwrap();
    radio
}

#[test]
fn cad_waits_for_active_receive_and_preserves_pending_packet() {
    let state = RadioState::default();
    let mut radio = start(&state);
    let standby_commands = state.standby_commands.get();
    let mut buffer = [0];

    state.flags.set(PREAMBLE_DETECTED);
    assert!(matches!(
        run(radio.channel_status(20)),
        Ok(ChannelStatus::Receiving { until_ms: 20 })
    ));
    assert!(run(radio.read_received(&mut buffer, 20)).unwrap().is_none());
    assert!(
        matches!(run(radio.channel_status(21)), Ok(ChannelStatus::Receiving { until_ms }) if until_ms > 21)
    );

    state.flags.set(RX_DONE);
    assert!(matches!(
        run(radio.channel_status(22)),
        Ok(ChannelStatus::Receiving { until_ms: 22 })
    ));
    assert_eq!(
        run(radio.read_received(&mut buffer, 22))
            .unwrap()
            .unwrap()
            .len,
        1
    );
    assert_eq!(buffer, [0x42]);
    assert_eq!(state.standby_commands.get(), standby_commands);
    assert_eq!(state.cad_scans.get(), 0);

    state.finish_on_standby.set(true);
    assert!(matches!(
        run(radio.channel_status(23)),
        Ok(ChannelStatus::Receiving { until_ms: 23 })
    ));
    assert!(run(radio.read_received(&mut buffer, 23)).unwrap().is_some());
    assert_eq!(state.cad_scans.get(), 0);
}

#[test]
fn cad_reads_result_without_dio1_and_recovers_without_cad_done() {
    let state = RadioState::default();
    let mut radio = start(&state);
    for flags in [0, CAD_DETECTED] {
        state.cad_result.set(flags);
        assert!(run(radio.started().unwrap().channel_status(20)).is_err());
        assert_eq!(state.flags.get(), 0);
        run(radio.start_receive()).unwrap();
    }
    assert_eq!(state.rx_starts.get(), 3);

    state.cad_result.set(CAD_DONE | CAD_DETECTED);
    assert!(matches!(
        run(radio.channel_status(21)),
        Ok(ChannelStatus::Busy)
    ));
    state.cad_result.set(CAD_DONE);
    assert!(matches!(
        run(radio.channel_status(22)),
        Ok(ChannelStatus::Clear)
    ));
    assert_eq!(state.cad_scans.get(), 4);
}

#[test]
fn tx_checks_latched_status_when_dio1_never_asserts() {
    let state = RadioState::default();
    let mut radio = start(&state);
    let clock = embassy_time::MockDriver::get();
    let mut cx = Context::from_waker(Waker::noop());

    for (flags, expected) in [(1, Ok(())), (0, Err(RadioError::TransmitTimeout))] {
        {
            let mut tx = pin!(radio.started().unwrap().transmit(&[0x42]));
            assert!(tx.as_mut().poll(&mut cx).is_pending());
            state.flags.set(flags);
            clock.advance(Duration::from_secs(1));
            assert_eq!(tx.as_mut().poll(&mut cx), Poll::Ready(expected));
        }
        assert_eq!(state.flags.get(), 0);
        run(radio.start_receive()).unwrap();
    }
}

#[test]
fn startup_io_failure_and_restart_keep_the_same_hardware() {
    let state = RadioState::default();
    let mut radio = new_radio(&state);
    state.fail_next_io.set(true);
    assert!(run(radio.start(config())).is_err());
    run(radio.start(config())).unwrap();
    run(radio.start_receive()).unwrap();
    assert_eq!(state.rx_starts.get(), 1);

    state.flags.set(PREAMBLE_DETECTED);
    assert!(run(radio.read_received(&mut [0], 20)).unwrap().is_none());
    assert!(radio.started().unwrap().receiving_until_ms.is_some());
    run(radio.start(config())).unwrap();
    assert!(radio.started().unwrap().receiving_until_ms.is_none());
    run(radio.start_receive()).unwrap();
    assert_eq!(state.rx_starts.get(), 2);

    state.flags.set(RX_DONE);
    let mut buffer = [0];
    assert!(run(radio.read_received(&mut buffer, 21)).unwrap().is_some());
    assert_eq!(buffer, [0x42]);
}

#[test]
fn idle_probe_io_failure_forces_rx_rearm_but_pending_packet_does_not() {
    let state = RadioState::default();
    let mut radio = start(&state);
    state.flags.set(RX_DONE);
    assert_eq!(run(radio.sample_noise_floor()), None);
    run(radio.start_receive()).unwrap();
    assert_eq!(state.rx_starts.get(), 1);
    assert_eq!(state.flags.get(), RX_DONE);
    state.flags.set(0);
    state.fail_next_io.set(true);
    assert_eq!(run(radio.sample_noise_floor()), None);
    run(radio.start_receive()).unwrap();
    assert_eq!(state.rx_starts.get(), 2);
}
