//! Heltec Mesh Node T096 (nRF52840, SX1262 + KCT8103L front end) as a
//! repeater with a USB CDC terminal.
//!
//! Pin map from Heltec's Mesh_Node_T096 schematic. The display and the
//! UC6580 GNSS are not driven: repeaters run headless and MCRS has no
//! sensors yet.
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
        NoDisplay,
        led::{GpioLed, PinState},
    },
};
use mcrs_sx1262::{BoardConfig, Sx1262, TcxoCtrlVoltage};
use panic_probe as _;

const MODEL: &str = "Heltec T096";

/// The KCT8103L adds about 13 dB between the SX1262 and the antenna.
const FRONTEND_GAIN_DBM: i8 = 13;

#[global_allocator]
static HEAP: Heap = Heap::empty();

bind_interrupts!(struct Irqs {
    TEMP => embassy_nrf::temp::InterruptHandler;
    SAADC => embassy_nrf::saadc::InterruptHandler;
    USBD => embassy_nrf::usb::InterruptHandler<peripherals::USBD>;
    CLOCK_POWER => embassy_nrf::usb::vbus_detect::InterruptHandler;
    SPIM3 => spim::InterruptHandler<peripherals::SPI3>;
});

#[embassy_executor::main]
async fn main(_spawner: embassy_executor::Spawner) -> ! {
    unsafe {
        embedded_alloc::init!(HEAP, HEAP_SIZE);
    }

    let mut config = embassy_nrf::config::Config::default();
    config.lfclk_source = embassy_nrf::config::LfclkSource::ExternalXtal;
    // The board has the external components for the VDD DC/DC converter.
    config.dcdc.reg1 = true;
    let p = embassy_nrf::init(config);

    // VFEM_Ctrl powers the front end, PA_CSD enables it and PA_CTX selects
    // the transmit path. PA_CTX low selects the receive LNA; DIO2 gates the
    // PA per transmission, so the select pin only follows the direction.
    let mut fem_power = Output::new(p.P0_30, Level::Low, OutputDrive::Standard);
    let mut fem_enable = Output::new(p.P0_12, Level::Low, OutputDrive::Standard);
    let mut tx_select = Output::new(p.P1_09, Level::Low, OutputDrive::Standard);
    fem_power.set_high();
    Timer::after_millis(1).await;
    fem_enable.set_high();

    // ADC_Ctrl enables the battery divider, which then stays on.
    let _battery_enable = Output::new(p.P1_15, Level::High, OutputDrive::Standard);

    let mut nss = Output::new(p.P0_05, Level::High, OutputDrive::Standard);
    let mut reset = Output::new(p.P0_16, Level::Low, OutputDrive::Standard);

    // 390k/100k divider on P0.03 gives 4.9:1. With the internal reference and
    // a 1/5 gain the pin reads 0-3.0 V, so the battery range is 0-14.7 V.
    let mut battery = NrfBattery::new(
        p.SAADC,
        Irqs,
        p.P0_03,
        None,
        BatteryConfig {
            gain: embassy_nrf::saadc::Gain::Gain1_5,
            full_scale_battery_uv: 14_700_000,
            settle_ms: 5,
        },
    );
    let mut storage = NrfStorage::new(Nvmc::new(p.NVMC));
    sleep::check_startup_voltage(&mut battery, &mut storage).await;
    storage.initialize();
    reset.set_high();

    // Heltec's Adafruit-derived bootloader enumerates with this vendor ID.
    let mut usb_config = embassy_usb::Config::new(0x239a, 0x80a9);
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
    let mut spim = Spim::new(p.SPI3, Irqs, p.P1_08, p.P0_14, p.P0_11, spi_config);
    let spi = ExclusiveDevice::new(&mut spim, &mut nss, Delay).unwrap();

    let mut radio = Sx1262::new_with_switches(
        spi,
        &mut reset,
        dio1,
        busy,
        None,
        Some(&mut tx_select),
        Delay,
        BoardConfig {
            tcxo_ctrl: Some(TcxoCtrlVoltage::Ctrl1V8),
            use_dcdc: true,
            tx_power_offset_dbm: FRONTEND_GAIN_DBM,
        },
    );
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
    // USB enumeration and mesh processing both run without a host connected.
    let context = repeater.context();
    let sleep_request = repeater
        .run(true, async {
            if let Some(usb) = &mut usb {
                usb.run().await;
            }
        })
        .await;
    if let Some(usb) = &mut usb {
        usb.disable().await;
    }
    let lowvoltage = context.with_config(|config| config.lowvoltage()).await;
    battery.shutdown();
    sleep::shutdown_radio(&mut radio).await;
    drop(radio);
    drop(spim);
    drop(sensors);
    nss.set_low();
    reset.set_low();
    // Put the front end back to sleep, matching the bootloader's pin state.
    fem_enable.set_low();
    fem_power.set_low();
    sleep::enter(sleep_request, lowvoltage, &mut battery).await
}
