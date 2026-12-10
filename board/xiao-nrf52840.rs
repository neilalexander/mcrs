//! XIAO nRF52840 with Wio-SX1262 radio and a USB CDC terminal.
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
use embassy_time::Delay;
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
        NoButton, NoDisplay,
        led::{GpioLed, PinState},
    },
};
use mcrs_sx1262::{BoardConfig, Sx1262, TcxoCtrlVoltage};
use panic_probe as _;

const MODEL: &str = "XIAO nRF52840";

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
    // XIAO nRF52840 has the external components for the VDD DC/DC converter.
    config.dcdc.reg1 = true;
    let p = embassy_nrf::init(config);

    // Setting HICHG low sets the charging current to 100 mA.
    let _charge_current = Output::new(p.P0_13, Level::Low, OutputDrive::Standard);

    let mut nss = Output::new(p.P0_04, Level::High, OutputDrive::Standard);
    let mut reset = Output::new(p.P0_28, Level::Low, OutputDrive::Standard);
    let mut rx_enable = Output::new(p.P0_05, Level::Low, OutputDrive::Standard);

    let mut battery = NrfBattery::new(
        p.SAADC,
        Irqs,
        p.P0_31,
        Some(Output::new(p.P0_14, Level::Low, OutputDrive::Standard)),
        BatteryConfig::xiao(),
    );
    let mut storage = NrfStorage::new(Nvmc::new(p.NVMC));
    let mut watchdog = sleep::check_startup_voltage(&mut battery, &mut storage, p.WDT).await;
    storage.initialize();
    reset.set_high();

    // Match the upstream board's USB identity for local bring-up.
    let mut usb_config = embassy_usb::Config::new(0x2886, 0x8044);
    usb_config.manufacturer = Some("Seeed Studio");
    usb_config.product = Some("MCRS XIAO nRF52840");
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

    let dio1 = Input::new(p.P0_03, Pull::Down);
    let busy = Input::new(p.P0_29, Pull::None);

    let mut spi_config = spim::Config::default();
    spi_config.frequency = spim::Frequency::M2;
    let mut spim = Spim::new(p.TWISPI1, Irqs, p.P1_13, p.P1_14, p.P1_15, spi_config);
    let spi = ExclusiveDevice::new(&mut spim, &mut nss, Delay).unwrap();

    let mut radio = Sx1262::new(
        spi,
        &mut reset,
        dio1,
        busy,
        Some(&mut rx_enable),
        Delay,
        BoardConfig {
            tcxo_ctrl: Some(TcxoCtrlVoltage::Ctrl1V8),
            use_dcdc: true,
        },
    );
    let platform = NrfPlatform::new(MODEL, Rng::new_blocking(p.RNG));

    let mut led = GpioLed::new(
        Output::new(p.P0_26, Level::High, OutputDrive::Standard),
        PinState::Low,
    )
    .unwrap();
    let mut display = NoDisplay;
    let mut button = NoButton;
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
    // Keep USB responsive during mesh processing, including without a host.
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
    drop(radio);
    drop(spim);
    drop(sensors);
    if !radio_asleep {
        reset.set_low();
    }
    rx_enable.set_low();
    sleep::enter(sleep_request, lowvoltage, &mut battery, Some(&mut watchdog)).await
}
