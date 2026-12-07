//! Heltec T096 repeater with a USB CDC terminal.
#![no_std]
#![no_main]

extern crate alloc;

use defmt_rtt as _;
use embassy_nrf::{
    bind_interrupts,
    gpio::{Input, Level, Output, OutputDrive, Pull},
    nvmc::Nvmc,
    peripherals,
    rng::Rng,
    spim::{self, Spim},
    uarte::{self, Uarte},
};
use embassy_time::{Delay, Duration, Instant, Timer};
use embedded_alloc::LlffHeap as Heap;
use embedded_hal_bus::spi::ExclusiveDevice;
use mcrs_nrf::{
    HEAP_SIZE, NrfPlatform, NrfStorage,
    battery::{BatteryConfig, NrfBattery},
    sleep, usb_console,
};
use mcrs_repeater::{
    Repeater,
    app::{AppContext, config::AppConfig},
    platform::{
        BoardRadio, GnssStatus, NoDisplay, Platform, RadioFrontend,
        led::{GpioLed, PinState},
    },
};
use mcrs_sx1262::{BoardConfig, Sx1262, TcxoCtrlVoltage};
use panic_probe as _;

const MODEL: &str = "Heltec T096";

#[global_allocator]
static HEAP: Heap = Heap::empty();

bind_interrupts!(struct Irqs {
    TEMP => embassy_nrf::temp::InterruptHandler;
    USBD => embassy_nrf::usb::InterruptHandler<peripherals::USBD>;
    CLOCK_POWER => embassy_nrf::usb::vbus_detect::InterruptHandler;
    SAADC => embassy_nrf::saadc::InterruptHandler;
    TWISPI1 => spim::InterruptHandler<peripherals::TWISPI1>;
    UARTE0 => uarte::InterruptHandler<peripherals::UARTE0>;
});

#[embassy_executor::main]
async fn main(_spawner: embassy_executor::Spawner) -> ! {
    unsafe {
        embedded_alloc::init!(HEAP, HEAP_SIZE);
    }

    let mut config = embassy_nrf::config::Config::default();
    config.lfclk_source = embassy_nrf::config::LfclkSource::ExternalXtal;
    let p = embassy_nrf::init(config);

    let mut nss = Output::new(p.P0_05, Level::High, OutputDrive::Standard);
    let mut reset = Output::new(p.P0_16, Level::Low, OutputDrive::Standard);
    let mut frontend = T096Frontend {
        power: Output::new(p.P0_30, Level::Low, OutputDrive::Standard),
        csd: Output::new(p.P0_12, Level::Low, OutputDrive::Standard),
        ctx: Output::new(p.P1_09, Level::Low, OutputDrive::Standard),
    };

    let mut battery = NrfBattery::new(
        p.SAADC,
        Irqs,
        p.P0_03,
        Some(Output::new(p.P1_15, Level::Low, OutputDrive::Standard)),
        BatteryConfig::heltec_t096(),
    );
    let mut storage = NrfStorage::new(Nvmc::new(p.NVMC));
    sleep::check_startup_voltage(&mut battery, &mut storage).await;
    storage.initialize();

    frontend.enable().await;
    reset.set_high();

    // Heltec's HT-n5262G application VID/PID.
    let mut usb_config = embassy_usb::Config::new(0x239a, 0x8071);
    usb_config.manufacturer = Some("Heltec");
    usb_config.product = Some("MCRS Heltec T096");
    let serial = alloc::format!(
        "{:08X}{:08X}",
        embassy_nrf::pac::FICR.deviceid(1).read(),
        embassy_nrf::pac::FICR.deviceid(0).read()
    );
    usb_config.serial_number = Some(&serial);
    let mut usb_buffers = usb_console::UsbBuffers::new();
    let (mut usb, mut console) = usb_console::build_console(
        AppConfig::load_console_enabled(&mut storage),
        || {
            embassy_nrf::usb::Driver::new(
                p.USBD,
                Irqs,
                embassy_nrf::usb::vbus_detect::HardwareVbusDetect::new(Irqs),
            )
        },
        usb_config,
        &mut usb_buffers,
    );

    let dio1 = Input::new(p.P0_21, Pull::Down);
    let busy = Input::new(p.P0_19, Pull::None);
    let mut spi_config = spim::Config::default();
    spi_config.frequency = spim::Frequency::M2;
    let mut spim = Spim::new(p.TWISPI1, Irqs, p.P1_08, p.P0_14, p.P0_11, spi_config);
    let spi = ExclusiveDevice::new(&mut spim, &mut nss, Delay).unwrap();
    let radio = Sx1262::new(
        spi,
        &mut reset,
        dio1,
        busy,
        None,
        Delay,
        BoardConfig {
            tcxo_ctrl: Some(TcxoCtrlVoltage::Ctrl1V8),
            use_dcdc: true,
        },
    );
    let mut radio = BoardRadio::new(radio, frontend);
    let platform = NrfPlatform::new(MODEL, Rng::new_blocking(p.RNG));

    let mut led = GpioLed::new(
        Output::new(p.P0_28, Level::Low, OutputDrive::Standard),
        PinState::High,
    )
    .unwrap();
    let mut display = NoDisplay;
    let mut button = Input::new(p.P1_10, Pull::Up);
    let mut sensors = mcrs_nrf::sensors::NrfSensors(embassy_nrf::temp::Temp::new(p.TEMP, Irqs));

    let repeater = Repeater::new(
        platform,
        storage,
        &mut radio,
        &mut console,
        &mut display,
        &mut button,
        &mut battery,
        &mut sensors,
        &mut led,
    );
    let context = repeater.context();
    // The receiver stays unpowered unless it has been enabled: Vext feeds it
    // together with the display, so leaving the flag clear keeps both off.
    let gnss_enabled = context.with_config(|config| config.gnss_enabled()).await;
    let gnss_interval_hours = context
        .with_config(|config| config.gnss_interval_hours())
        .await;
    let (gnss_uart, gnss_power) = if gnss_enabled {
        let power = GnssPower::new(
            Output::new(p.P0_26, Level::Low, OutputDrive::Standard),
            Output::new(p.P0_06, Level::High, OutputDrive::Standard),
            Output::new(p.P1_14, Level::Low, OutputDrive::Standard),
        );
        // A polled receiver is powered for a fix and then shut down, so the
        // position has to outlive the gap between polls.
        let ttl = if gnss_interval_hours == 0 {
            GNSS_FIX_TTL_SECONDS
        } else {
            gnss_interval_hours * 3_600 + GNSS_POLL_TIMEOUT_SECONDS + 600
        };
        context.platform.set_gnss_fix_ttl(ttl);
        // Arm the receiver only now, so nothing can overrun it while the rest of
        // the board is still starting up.
        let uart = Uarte::new(p.UARTE0, p.P0_23, p.P0_25, Irqs, uarte::Config::default());
        (Some(uart), Some(power))
    } else {
        // Drive the shared rail down and hold the receiver disabled rather than
        // leaving the pins floating, which is what they are after reset.
        Output::new(p.P0_26, Level::Low, OutputDrive::Standard).persist();
        Output::new(p.P0_06, Level::High, OutputDrive::Standard).persist();
        Output::new(p.P1_14, Level::Low, OutputDrive::Standard).persist();
        (None, None)
    };
    let gnss = gnss_task(
        gnss_uart,
        gnss_power,
        gnss_interval_hours,
        &context.platform,
        context,
    );
    let sleep_request = repeater
        .run(true, async {
            if let Some(usb) = &mut usb {
                embassy_futures::join::join(usb.run(), gnss).await;
            } else {
                gnss.await;
            }
        })
        .await;
    if let Some(usb) = &mut usb {
        usb.disable().await;
    }
    let lowvoltage = context.with_config(|config| config.lowvoltage()).await;
    battery.shutdown();
    let radio_asleep = sleep::shutdown_radio(&mut radio).await;
    // Keep the frontend pins driven low while the transceiver releases its pins.
    let (radio, _frontend) = radio.into_parts();
    drop(radio);
    drop(spim);
    drop(sensors);
    if !radio_asleep {
        reset.set_low();
    }
    sleep::enter(sleep_request, lowvoltage, &mut battery).await
}

struct T096Frontend {
    power: Output<'static>,
    csd: Output<'static>,
    ctx: Output<'static>,
}

impl T096Frontend {
    async fn enable(&mut self) {
        self.power.set_high();
        Timer::after_millis(1).await;
        self.set_rx_mode();
        Timer::after_millis(1).await;
    }
}

impl RadioFrontend for T096Frontend {
    fn set_rx_mode(&mut self) {
        // CTX stays high in MeshCore's default RX bypass mode. DIO2 switches RF paths.
        self.ctx.set_high();
        self.csd.set_high();
    }

    fn set_tx_mode(&mut self) {
        // TX uses the same CTX and CSD levels as RX bypass.
        self.set_rx_mode();
    }

    fn shutdown(&mut self) {
        self.csd.set_low();
        self.ctx.set_low();
        self.power.set_low();
    }
}

/// Reads NMEA from the UC6580 and publishes each fix to the platform.
/// A constellation's count is dropped if it has not reported for this long.
const GNSS_VIEW_WINDOW_SECONDS: u32 = 60;

/// How long a fix stays usable when the receiver runs continuously.
const GNSS_FIX_TTL_SECONDS: u32 = 300;

/// How long a poll waits to refresh an existing fix before shutting the
/// receiver down. A poll that is still looking for its first fix has no limit.
const GNSS_POLL_TIMEOUT_SECONDS: u32 = 240;

/// How often the idle wait checks for a manual poll request.
const GNSS_IDLE_TICK_SECONDS: u32 = 5;

/// The shared rail and the receiver's control pins.
struct GnssPower {
    vext: Output<'static>,
    enable: Output<'static>,
    reset: Output<'static>,
}

impl GnssPower {
    fn new(vext: Output<'static>, enable: Output<'static>, reset: Output<'static>) -> Self {
        Self {
            vext,
            enable,
            reset,
        }
    }

    /// Vext first, then enable, then release reset, which is the vendor order.
    async fn power_on(&mut self) {
        self.vext.set_high();
        self.enable.set_low();
        self.reset.set_low();
        Timer::after_millis(100).await;
        self.reset.set_high();
    }

    fn power_off(&mut self) {
        self.vext.set_low();
        self.enable.set_high();
        self.reset.set_low();
    }
}

async fn gnss_task(
    uart: Option<Uarte<'static>>,
    power: Option<GnssPower>,
    interval_hours: u32,
    platform: &'static NrfPlatform,
    context: &'static AppContext<NrfPlatform, NrfStorage>,
) {
    let (Some(mut uart), Some(mut power)) = (uart, power) else {
        // Disabled: stay parked so the other board tasks keep running.
        loop {
            Timer::after_secs(3_600).await;
        }
    };

    if interval_hours == 0 {
        power.power_on().await;
        read_sentences(&mut uart, platform, context, None, false).await;
        return;
    }

    // Polled: awake for one fix, then unpowered until the next interval. The
    // receiver draws tens of milliamps, which a solar repeater cannot spare.
    loop {
        // A receiver with no fix gets as long as it needs: a node that has just
        // been installed can take minutes to see the sky, and one that gave up
        // here would never fix at all. Once a fix is held, one window is enough
        // to refresh it.
        let has_fix = platform
            .gnss_status()
            .is_some_and(|status| status.quality > 0);
        power.power_on().await;
        let deadline =
            has_fix.then(|| Instant::now() + Duration::from_secs(GNSS_POLL_TIMEOUT_SECONDS.into()));
        read_sentences(&mut uart, platform, context, deadline, true).await;
        power.power_off();

        // Idle until the next scheduled poll, ticking so a manual request can
        // shorten the wait without disturbing the schedule.
        let next = Instant::now() + Duration::from_secs(u64::from(interval_hours) * 3_600);
        loop {
            if let Some(minutes) = platform.take_gnss_poll_request() {
                power.power_on().await;
                let deadline = Instant::now() + Duration::from_secs(u64::from(minutes) * 60);
                read_sentences(&mut uart, platform, context, Some(deadline), true).await;
                power.power_off();
            }
            if Instant::now() >= next {
                break;
            }
            Timer::after_secs(u64::from(GNSS_IDLE_TICK_SECONDS)).await;
        }
    }
}

/// Two fixes must agree to this before either is stored, so a wild first fix
/// cannot overwrite the position. Roughly 33 metres.
const GNSS_SETTLE_MICRODEGREES: i32 = 300;

/// How far a fix must move before it replaces the stored position.
///
/// Roughly 110 metres: far enough that a stationary node's jitter never writes
/// to flash, close enough that a move is recorded.
const GNSS_PERSIST_THRESHOLD_MICRODEGREES: i32 = 1_000;

/// Stores a fix as the node's location, so it survives a reboot and stays as
/// the fallback position in adverts.
async fn persist_position(
    context: &AppContext<NrfPlatform, NrfStorage>,
    fix: &mcrs_nrf::gnss::Fix,
) {
    let stored = context.with_config(|config| config.location()).await;
    if let Some((latitude, longitude)) = stored
        && (latitude - fix.latitude_microdegrees).abs() <= GNSS_PERSIST_THRESHOLD_MICRODEGREES
        && (longitude - fix.longitude_microdegrees).abs() <= GNSS_PERSIST_THRESHOLD_MICRODEGREES
    {
        return;
    }

    let _ = context
        .update_config(|config| {
            config.set_latitude_microdegrees(Some(fix.latitude_microdegrees))?;
            config.set_longitude_microdegrees(Some(fix.longitude_microdegrees))?;
            Ok(())
        })
        .await;
}

/// Reads NMEA until a fix arrives, or until `deadline` passes when polling.
///
/// Returns true when a fix was captured. With no deadline it never returns.
async fn read_sentences(
    uart: &mut Uarte<'static>,
    platform: &'static NrfPlatform,
    context: &'static AppContext<NrfPlatform, NrfStorage>,
    deadline: Option<Instant>,
    stop_on_fix: bool,
) -> bool {
    let mut chunk = [0u8; 64];
    let mut line = [0u8; mcrs_nrf::gnss::MAX_SENTENCE_LEN];
    let mut len = 0;
    // Each constellation reports its own satellite count, so they are summed.
    let mut view_by_talker: [([u8; 2], u8, u32); 6] = [(*b"--", 0, 0); 6];
    // Previous fix, used to confirm the position is stable before storing it.
    let mut candidate: Option<(i32, i32)> = None;
    loop {
        if let Some(deadline) = deadline
            && Instant::now() >= deadline
        {
            return false;
        }
        // Sentences arrive in bursts, so read short and don't let a quiet line
        // park the task. A read that times out only costs a partial sentence.
        let read = embassy_time::with_timeout(Duration::from_secs(2), uart.read(&mut chunk)).await;
        if !matches!(read, Ok(Ok(()))) {
            Timer::after_millis(20).await;
            continue;
        }
        platform.note_gnss_bytes(chunk.len() as u32);
        let mut fixed = false;
        for &byte in &chunk {
            match byte {
                b'\n' => {
                    let sentence = &line[..len];
                    if sentence.first() == Some(&b'$') {
                        let checksum_ok = mcrs_nrf::gnss::sentence_payload(sentence).is_some();
                        let is_gga = sentence.get(3..6) == Some(b"GGA");
                        let is_gsv = sentence.get(3..6) == Some(b"GSV");
                        platform.note_gnss_sentence(checksum_ok, checksum_ok && is_gga);
                        if is_gsv {
                            platform.note_gnss_raw(sentence);
                        }
                        if checksum_ok && let Some(sky) = mcrs_nrf::gnss::parse_gsv(sentence) {
                            let now = platform.now_seconds();
                            let talker = [sentence[1], sentence[2]];
                            let slot = view_by_talker
                                .iter()
                                .position(|entry| entry.0 == talker)
                                // An unused slot still carries its placeholder
                                // talker, so it is free before it is ever stale.
                                .or_else(|| {
                                    view_by_talker.iter().position(|entry| entry.0 == *b"--")
                                })
                                .or_else(|| {
                                    view_by_talker.iter().position(|entry| {
                                        now.saturating_sub(entry.2) > GNSS_VIEW_WINDOW_SECONDS
                                    })
                                })
                                .unwrap_or(0);
                            view_by_talker[slot] = (talker, sky.satellites, now);
                            let total = view_by_talker
                                .iter()
                                .filter(|entry| {
                                    now.saturating_sub(entry.2) <= GNSS_VIEW_WINDOW_SECONDS
                                })
                                .fold(0u8, |total, entry| total.saturating_add(entry.1));
                            platform.note_gnss_visible(total, sky.best_cno);
                        }
                        if checksum_ok && let Some(quality) = mcrs_nrf::gnss::parse_gsa(sentence) {
                            platform.note_gnss_fix_mode(quality.fix_type, quality.hdop_centi);
                        }
                    }
                    if let Some(utc) = mcrs_nrf::gnss::parse_rmc(sentence) {
                        if let Some(epoch) = mcrs_nrf::gnss::unix_seconds(utc) {
                            // There is no RTC, so after a power cycle the clock
                            // restarts near zero. Take the receiver's time when it
                            // runs ahead; never step backwards, which would
                            // invalidate the time checks around remote sessions.
                            if epoch > platform.now_seconds().saturating_add(60) {
                                platform.set_wall_clock_if_forward(epoch);
                            }
                        }
                    }
                    if let Some(fix) = mcrs_nrf::gnss::parse_gga(sentence) {
                        if fix.quality > 0 {
                            let settled = candidate.is_some_and(|(latitude, longitude)| {
                                (latitude - fix.latitude_microdegrees).abs()
                                    <= GNSS_SETTLE_MICRODEGREES
                                    && (longitude - fix.longitude_microdegrees).abs()
                                        <= GNSS_SETTLE_MICRODEGREES
                            });
                            if settled {
                                persist_position(context, &fix).await;
                            } else {
                                candidate =
                                    Some((fix.latitude_microdegrees, fix.longitude_microdegrees));
                            }
                        }
                        fixed |= fix.quality > 0;
                        platform.set_gnss_status(Some(GnssStatus {
                            latitude_microdegrees: fix.latitude_microdegrees,
                            longitude_microdegrees: fix.longitude_microdegrees,
                            satellites: fix.satellites,
                            quality: fix.quality,
                        }));
                    }
                    len = 0;
                }
                _ if len < line.len() => {
                    line[len] = byte;
                    len += 1;
                }
                _ => len = 0,
            }
        }
        if fixed && stop_on_fix {
            return true;
        }
    }
}
