//! The SX1262 LoRa transceiver as a repeater [`Radio`].
#![no_std]

mod metrics;
#[cfg(test)]
mod tests;

use crate::metrics::PacketMetrics;
use core::fmt;
use embassy_time::{Duration, Instant, Timer, with_deadline};
use embedded_hal::digital::OutputPin;
use embedded_hal_async::{delay::DelayNs, digital::Wait, spi::SpiDevice};
use lora_phy::{
    RxMode,
    iv::GenericSx126xInterfaceVariant,
    mod_params::{
        Bandwidth, CodingRate, ModulationParams, PacketParams, RadioError, RadioMode,
        SpreadingFactor,
    },
    mod_traits::{IrqState, RadioKind},
    sx126x::{self, Config, Sx126x},
};
use mcrs_repeater::{
    app::config::{self, RadioConfig},
    platform::{ChannelStatus, Radio, ReceivedPacket},
};

pub use lora_phy::sx126x::TcxoCtrlVoltage;

// MeshCore's packet format, see [`Radio`].
// The sync word selected by lora-phy's private-network mode for the SX1262.
const MESHCORE_SYNC_WORD: u16 = 0x1424;
const IMPLICIT_HEADER: bool = false;
const CRC_ON: bool = true;
const IQ_INVERTED: bool = false;
/// The longest LoRa payload.
const MAX_PAYLOAD_LEN: u8 = 255;
const RX_MODE: RadioMode = RadioMode::Receive(RxMode::Continuous);
const CAD_MODE: RadioMode = RadioMode::ChannelActivityDetection;

/// How the board wires the SX1262.
pub struct BoardConfig {
    pub tcxo_ctrl: Option<TcxoCtrlVoltage>,
    pub use_dcdc: bool,
}

impl BoardConfig {
    pub const fn heltec_v3() -> Self {
        Self {
            tcxo_ctrl: Some(TcxoCtrlVoltage::Ctrl1V8),
            use_dcdc: true,
        }
    }

    pub const fn heltec_v4() -> Self {
        Self {
            tcxo_ctrl: Some(TcxoCtrlVoltage::Ctrl1V8),
            use_dcdc: true,
        }
    }
}

type Chip<SPI, CTRL, WAIT> = Sx126x<SPI, GenericSx126xInterfaceVariant<CTRL, WAIT>, sx126x::Sx1262>;

/// An SX1262 on `spi`, with `dio1` as its interrupt. Nothing reaches the chip
/// until the repeater starts it.
pub struct Sx1262<SPI, CTRL, WAIT, DLY>
where
    SPI: SpiDevice<u8>,
    CTRL: OutputPin,
    WAIT: Wait,
    DLY: DelayNs,
{
    /// The hardware, until [`Radio::start`] hands it to the driver.
    hardware: Option<Hardware<SPI, CTRL, WAIT, DLY>>,
    started: Option<Started<SPI, CTRL, WAIT, DLY>>,
    log_fmt: fn(fmt::Arguments<'_>),
}

struct Hardware<SPI, CTRL, WAIT, DLY> {
    spi: SPI,
    reset: CTRL,
    dio1: WAIT,
    busy: WAIT,
    delay: DLY,
    board: BoardConfig,
    rx_enable: Option<CTRL>,
}

/// The driver, with the modulation and packet parameters of the repeater's
/// radio settings.
struct Started<SPI, CTRL, WAIT, DLY>
where
    SPI: SpiDevice<u8>,
    CTRL: OutputPin,
    WAIT: Wait,
    DLY: DelayNs,
{
    chip: Chip<SPI, CTRL, WAIT>,
    delay: DLY,
    modulation_params: ModulationParams,
    rx_packet_params: PacketParams,
    config: RadioConfig,
    listening: bool,
    receiving_until_ms: Option<u64>,
    receive_timeout_ms: u32,
    cad_duration_us: u32,
    log_fmt: fn(fmt::Arguments<'_>),
}

impl<SPI, CTRL, WAIT, DLY> Sx1262<SPI, CTRL, WAIT, DLY>
where
    SPI: SpiDevice<u8>,
    CTRL: OutputPin,
    WAIT: Wait,
    DLY: DelayNs,
{
    pub fn new(
        spi: SPI,
        reset: CTRL,
        dio1: WAIT,
        busy: WAIT,
        rx_enable: Option<CTRL>,
        delay: DLY,
        board: BoardConfig,
    ) -> Self {
        Self {
            hardware: Some(Hardware {
                spi,
                reset,
                dio1,
                busy,
                delay,
                board,
                rx_enable,
            }),
            started: None,
            log_fmt: |_| {},
        }
    }

    fn started(&mut self) -> Result<&mut Started<SPI, CTRL, WAIT, DLY>, ()> {
        let log_fmt = self.log_fmt;
        self.started
            .as_mut()
            .ok_or_else(|| log_fmt(format_args!("sx1262: not started")))
    }
}

impl<SPI, CTRL, WAIT, DLY> Radio for Sx1262<SPI, CTRL, WAIT, DLY>
where
    SPI: SpiDevice<u8>,
    CTRL: OutputPin,
    WAIT: Wait,
    DLY: DelayNs,
{
    fn set_console_log(&mut self, log_fmt: fn(fmt::Arguments<'_>)) {
        self.log_fmt = log_fmt;
        if let Some(started) = &mut self.started {
            started.log_fmt = log_fmt;
        }
    }

    async fn start(&mut self, config: RadioConfig) -> Result<(), ()> {
        let log_fmt = self.log_fmt;
        if let Some(hardware) = self.hardware.take() {
            // Retain the bus and pins before the first fallible I/O.
            self.started = Some(Started::new(hardware, config, log_fmt).map_err(|error| {
                log_fmt(format_args!("invalid sx1262 configuration: {error:?}"));
            })?);
        }
        let started = self.started()?;
        if started.config != config {
            log_fmt(format_args!("sx1262: changed settings require reboot"));
            return Err(());
        }
        started.initialize().await.map_err(|error| {
            log_fmt(format_args!("failed to initialize sx1262: {error:?}"));
        })?;
        log_fmt(format_args!("radio initialized"));
        Ok(())
    }

    async fn start_receive(&mut self) -> Result<(), ()> {
        let log_fmt = self.log_fmt;
        self.started()?.start_receive().await.map_err(|error| {
            log_fmt(format_args!("sx1262 start receive: {error:?}"));
        })
    }

    async fn wait_for_irq(&mut self) -> Result<(), ()> {
        let log_fmt = self.log_fmt;
        let started = self.started()?;
        started.chip.await_irq().await.map_err(|error| {
            started.listening = false;
            log_fmt(format_args!("sx1262 IRQ wait: {error:?}"));
        })
    }

    async fn read_received(
        &mut self,
        buffer: &mut [u8],
        now_ms: u64,
    ) -> Result<Option<ReceivedPacket>, ()> {
        let started = self.started()?;
        let result = started.read_received(buffer, now_ms).await;
        if result.is_err() {
            started.listening = false;
        }
        result
    }

    async fn channel_status(&mut self, now_ms: u64) -> Result<ChannelStatus, ()> {
        let log_fmt = self.log_fmt;
        self.started()?
            .channel_status(now_ms)
            .await
            .map_err(|error| {
                log_fmt(format_args!("CAD: {error:?}"));
            })
    }

    async fn sample_noise_floor(&mut self) -> Option<i16> {
        let log_fmt = self.log_fmt;
        let started = self.started().ok()?;
        match started.sample_noise_floor().await {
            Ok(sample) => sample,
            Err(error) => {
                // Force a real RX re-arm if an idle-channel probe failed.
                // Silence or an in-progress packet alone requires no action.
                started.listening = false;
                log_fmt(format_args!("sx1262 noise floor: {error:?}"));
                None
            }
        }
    }

    async fn transmit(&mut self, payload: &[u8]) -> Result<(), ()> {
        let log_fmt = self.log_fmt;
        self.started()?.transmit(payload).await.map_err(|error| {
            log_fmt(format_args!("tx: {error:?}"));
        })
    }

    async fn shutdown(&mut self) -> Result<(), ()> {
        let log_fmt = self.log_fmt;
        let started = self.started()?;
        started.listening = false;
        // Cancelling continuous receive leaves the chip in RX. SetSleep is
        // only valid from standby.
        started.chip.set_standby().await.map_err(|error| {
            log_fmt(format_args!("sx1262 shutdown standby: {error:?}"));
        })?;
        started
            .chip
            .set_sleep(false, &mut started.delay)
            .await
            .map_err(|error| {
                log_fmt(format_args!("error on shutdown sx1262: {error:?}"));
            })
    }
}

impl<SPI, CTRL, WAIT, DLY> Started<SPI, CTRL, WAIT, DLY>
where
    SPI: SpiDevice<u8>,
    CTRL: OutputPin,
    WAIT: Wait,
    DLY: DelayNs,
{
    fn new(
        hardware: Hardware<SPI, CTRL, WAIT, DLY>,
        config: RadioConfig,
        log_fmt: fn(fmt::Arguments<'_>),
    ) -> Result<Self, RadioError> {
        let Hardware {
            spi,
            reset,
            dio1,
            busy,
            delay,
            board,
            rx_enable,
        } = hardware;

        let interface = GenericSx126xInterfaceVariant::new(reset, dio1, busy, rx_enable, None)?;
        let chip = Sx126x::new(
            spi,
            interface,
            Config {
                chip: sx126x::Sx1262,
                tcxo_ctrl: board.tcxo_ctrl,
                use_dcdc: board.use_dcdc,
                rx_boost: config.rx_boost,
            },
        );
        let modulation_params = chip.create_modulation_params(
            spreading_factor(config.spreading_factor),
            bandwidth(config.bandwidth),
            coding_rate(config.coding_rate),
            config.receive_frequency_hz,
        )?;
        let rx_packet_params = chip.create_packet_params(
            RadioConfig::PREAMBLE_LENGTH,
            IMPLICIT_HEADER,
            MAX_PAYLOAD_LEN,
            CRC_ON,
            IQ_INVERTED,
            &modulation_params,
        )?;
        Ok(Self {
            log_fmt,
            chip,
            delay,
            modulation_params,
            rx_packet_params,
            config,
            listening: false,
            receiving_until_ms: None,
            receive_timeout_ms: config.packet_airtime_ms(usize::from(MAX_PAYLOAD_LEN))
                + u32::from(RadioConfig::PREAMBLE_LENGTH) * config.symbol_time_ms(),
            // The pinned SX1262 driver scans eight symbols. Allow another
            // symbol for processing and 2 ms for radio startup.
            cad_duration_us: (9_000_000u64 << config.spreading_factor.factor())
                .div_ceil(u64::from(config.bandwidth.hz())) as u32
                + 2_000,
        })
    }

    async fn initialize(&mut self) -> Result<(), RadioError> {
        self.listening = false;
        self.receiving_until_ms = None;
        self.chip.reset(&mut self.delay).await?;
        self.chip.ensure_ready(RadioMode::Sleep).await?;
        self.chip.set_standby().await?;
        self.chip.init_lora(MESHCORE_SYNC_WORD).await?;
        self.chip.set_tx_power_and_ramp_time(0, None, false).await?;

        self.chip
            .calibrate_image(self.config.receive_frequency_hz)
            .await?;
        self.chip
            .set_modulation_params(&self.modulation_params)
            .await?;
        self.chip
            .set_channel(self.config.receive_frequency_hz)
            .await?;

        Ok(())
    }

    async fn start_receive(&mut self) -> Result<(), RadioError> {
        if self.listening {
            return Ok(());
        }
        self.chip.set_standby().await?;
        self.chip.set_packet_params(&self.rx_packet_params).await?;
        self.chip.clear_irq_status().await?;
        self.chip.set_irq_params(Some(RX_MODE)).await?;
        self.chip.do_rx(RxMode::Continuous).await?;
        self.listening = true;
        self.receiving_until_ms = None;
        Ok(())
    }

    async fn read_received(
        &mut self,
        buffer: &mut [u8],
        now_ms: u64,
    ) -> Result<Option<ReceivedPacket>, ()> {
        let log_fmt = self.log_fmt;
        let irq = self.chip.get_irq_state(RX_MODE, None).await;
        self.chip.clear_irq_status().await.map_err(|error| {
            log_fmt(format_args!("sx1262 clear IRQ: {error:?}"));
        })?;
        match irq {
            Ok(Some(IrqState::Done)) => self.receiving_until_ms = None,
            Ok(Some(IrqState::PreambleReceived)) => {
                // Remember the preamble after clearing its IRQ.
                let deadline = now_ms.saturating_add(u64::from(self.receive_timeout_ms));
                self.receiving_until_ms = Some(deadline);
                return Ok(None);
            }
            Ok(None) => {
                if self
                    .receiving_until_ms
                    .is_some_and(|until_ms| until_ms <= now_ms)
                {
                    self.receiving_until_ms = None;
                }
                return Ok(None);
            }
            Err(error @ (RadioError::CrcError | RadioError::HeaderError)) => {
                self.receiving_until_ms = None;
                log_fmt(format_args!("sx1262 receive error: {error:?}"));
                return Ok(None);
            }
            Err(error) => {
                log_fmt(format_args!("sx1262 receive error: {error:?}"));
                return Err(());
            }
        }
        let (len, status) = self.rx_result(buffer).await.map_err(|error| {
            log_fmt(format_args!("sx1262 receive result: {error:?}"));
        })?;
        Ok(Some(ReceivedPacket {
            len: len as usize,
            rssi: status.rssi_dbm,
            snr_quarters: status.snr_quarters,
        }))
    }

    async fn rx_result(&mut self, buffer: &mut [u8]) -> Result<(u8, PacketMetrics), RadioError> {
        let len = self
            .chip
            .get_rx_payload(&self.rx_packet_params, buffer)
            .await?;
        let status = self.chip.get_rx_packet_status().await?;
        Ok((len, status.into()))
    }

    async fn sample_noise_floor(&mut self) -> Result<Option<i16>, RadioError> {
        if !self.listening || self.receiving_until_ms.is_some() {
            return Ok(None);
        }
        // Reject packets arriving during the read; leave IRQs intact.
        if self.chip.get_irq_state(RX_MODE, None).await?.is_some() {
            return Ok(None);
        }
        let rssi = self.chip.get_rssi().await?;
        Ok(self
            .chip
            .get_irq_state(RX_MODE, None)
            .await?
            .is_none()
            .then_some(rssi))
    }

    async fn channel_status(&mut self, now_ms: u64) -> Result<ChannelStatus, RadioError> {
        if self.listening {
            match self.chip.get_irq_state(RX_MODE, None).await {
                Ok(Some(_))
                | Err(
                    RadioError::CrcError | RadioError::HeaderError | RadioError::ReceiveTimeout,
                ) => {
                    return Ok(ChannelStatus::Receiving { until_ms: now_ms });
                }
                Ok(None) => {}
                Err(error) => return Err(error),
            }
            if let Some(until_ms) = self
                .receiving_until_ms
                .filter(|&until_ms| until_ms > now_ms)
            {
                return Ok(ChannelStatus::Receiving { until_ms });
            }
        }

        let was_listening = core::mem::replace(&mut self.listening, false);
        self.receiving_until_ms = None;
        self.chip.set_standby().await?;
        // A packet can finish between the last IRQ check and SetStandby.
        if was_listening {
            match self.chip.get_irq_state(RX_MODE, None).await {
                Ok(Some(IrqState::Done)) => {
                    return Ok(ChannelStatus::Receiving { until_ms: now_ms });
                }
                Ok(_)
                | Err(
                    RadioError::CrcError | RadioError::HeaderError | RadioError::ReceiveTimeout,
                ) => {}
                Err(error) => return Err(error),
            }
        }

        self.chip.clear_irq_status().await?;
        self.chip.set_irq_params(Some(CAD_MODE)).await?;
        let result = self.run_cad().await;
        // Restore standby and clear the CAD flags even if there was no result.
        self.chip.set_standby().await?;
        self.chip.clear_irq_status().await?;
        Ok(if result? {
            ChannelStatus::Busy
        } else {
            ChannelStatus::Clear
        })
    }

    async fn run_cad(&mut self) -> Result<bool, RadioError> {
        self.chip.do_cad(&self.modulation_params).await?;
        // Read the latched result after the scan window, independently of DIO1.
        self.delay.delay_us(self.cad_duration_us).await;
        let mut busy = false;
        match self.chip.get_irq_state(CAD_MODE, Some(&mut busy)).await? {
            Some(IrqState::Done) => Ok(busy),
            _ => Err(RadioError::Irq),
        }
    }

    async fn transmit(&mut self, payload: &[u8]) -> Result<(), RadioError> {
        if core::mem::replace(&mut self.listening, false) {
            self.chip.set_standby().await?;
        }
        self.chip
            .set_tx_power_and_ramp_time(
                self.config.transmit_power_dbm,
                Some(&self.modulation_params),
                true,
            )
            .await?;
        let packet_params = PacketParams {
            payload_length: u8::try_from(payload.len())
                .map_err(|_| RadioError::PayloadSizeUnexpected(payload.len()))?,
            ..self.rx_packet_params
        };
        self.chip.set_packet_params(&packet_params).await?;
        self.chip.set_payload(payload).await?;
        self.chip.clear_irq_status().await?;
        self.chip.set_irq_params(Some(RadioMode::Transmit)).await?;
        let result = async {
            self.chip.do_tx().await?;
            let timeout_ms = self.config.packet_airtime_ms(payload.len())
                + 2 * self.config.symbol_time_ms()
                + 100;
            let deadline = Instant::now() + Duration::from_millis(u64::from(timeout_ms));
            if let Ok(Ok(())) = with_deadline(deadline, self.chip.await_irq()).await {
                if self.chip.get_irq_state(RadioMode::Transmit, None).await? == Some(IrqState::Done)
                {
                    return Ok(());
                }
                // A spurious high pin can wake immediately on every wait.
                Timer::at(deadline).await;
            }
            // TX_DONE can latch without a usable DIO1 interrupt.
            match self.chip.get_irq_state(RadioMode::Transmit, None).await? {
                Some(IrqState::Done) => Ok(()),
                _ => Err(RadioError::TransmitTimeout),
            }
        }
        .await;
        if result.is_err() {
            let _ = self.chip.set_standby().await;
        }
        // A cleanup error must not cause a retry of a confirmed TX.
        let _ = self.chip.clear_irq_status().await;
        result
    }
}

fn spreading_factor(spreading_factor: config::SpreadingFactor) -> SpreadingFactor {
    match spreading_factor {
        config::SpreadingFactor::Sf5 => SpreadingFactor::_5,
        config::SpreadingFactor::Sf6 => SpreadingFactor::_6,
        config::SpreadingFactor::Sf7 => SpreadingFactor::_7,
        config::SpreadingFactor::Sf8 => SpreadingFactor::_8,
        config::SpreadingFactor::Sf9 => SpreadingFactor::_9,
        config::SpreadingFactor::Sf10 => SpreadingFactor::_10,
        config::SpreadingFactor::Sf11 => SpreadingFactor::_11,
        config::SpreadingFactor::Sf12 => SpreadingFactor::_12,
    }
}

fn bandwidth(bandwidth: config::Bandwidth) -> Bandwidth {
    match bandwidth {
        config::Bandwidth::Khz7_8 => Bandwidth::_7KHz,
        config::Bandwidth::Khz10_4 => Bandwidth::_10KHz,
        config::Bandwidth::Khz15_6 => Bandwidth::_15KHz,
        config::Bandwidth::Khz20_8 => Bandwidth::_20KHz,
        config::Bandwidth::Khz31_25 => Bandwidth::_31KHz,
        config::Bandwidth::Khz41_7 => Bandwidth::_41KHz,
        config::Bandwidth::Khz62_5 => Bandwidth::_62KHz,
        config::Bandwidth::Khz125 => Bandwidth::_125KHz,
        config::Bandwidth::Khz250 => Bandwidth::_250KHz,
        config::Bandwidth::Khz500 => Bandwidth::_500KHz,
    }
}

fn coding_rate(coding_rate: config::CodingRate) -> CodingRate {
    match coding_rate {
        config::CodingRate::Cr4_5 => CodingRate::_4_5,
        config::CodingRate::Cr4_6 => CodingRate::_4_6,
        config::CodingRate::Cr4_7 => CodingRate::_4_7,
        config::CodingRate::Cr4_8 => CodingRate::_4_8,
    }
}
