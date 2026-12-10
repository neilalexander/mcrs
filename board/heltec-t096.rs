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
};
use embassy_time::{Delay, Timer};
use embedded_alloc::LlffHeap as Heap;
use embedded_hal_bus::spi::ExclusiveDevice;
use mcrs_nrf::{
    HEAP_SIZE, NrfPlatform, NrfStorage,
    battery::{BatteryConfig, NrfBattery},
    sleep, usb_console,
};
use mcrs_repeater::{
    Repeater,
    app::config::AppConfig,
    platform::{
        BoardRadio, NoDisplay, RadioFrontend,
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
});

#[embassy_executor::main]
async fn main(_spawner: embassy_executor::Spawner) -> ! {
    unsafe {
        embedded_alloc::init!(HEAP, HEAP_SIZE);
    }

    let mut config = embassy_nrf::config::Config::default();
    config.lfclk_source = embassy_nrf::config::LfclkSource::ExternalXtal;
    let p = embassy_nrf::init(config);

    // Hold VEXT off for the unused TFT and GPS.
    Output::new(p.P0_26, Level::Low, OutputDrive::Standard).persist();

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
    let mut watchdog = sleep::check_startup_voltage(&mut battery, &mut storage, p.WDT).await;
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
    let sleep_request = repeater
        .run(
            true,
            async {
                if let Some(usb) = &mut usb {
                    usb.run().await;
                }
            },
            || watchdog.pet(),
        )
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
    sleep::enter(sleep_request, lowvoltage, &mut battery, Some(&mut watchdog)).await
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
