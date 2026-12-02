//! MCRS repeater for the SenseCAP Solar Node P1 with a USB CDC terminal. It
//! reports a temperature and humidity sensor on the Grove port when one is
//! fitted.
#![no_std]
#![no_main]

extern crate alloc;

use defmt_rtt as _;
use embassy_embedded_hal::shared_bus::asynch::i2c::I2cDevice;
use embassy_nrf::{
    bind_interrupts,
    gpio::{Input, Level, Output, OutputDrive, Pull},
    nvmc::Nvmc,
    peripherals,
    rng::Rng,
    spim::{self, Spim},
    twim::{self, Twim},
};
use embassy_sync::{blocking_mutex::raw::NoopRawMutex, mutex::Mutex};
use embassy_time::Delay;
use embedded_alloc::LlffHeap as Heap;
use embedded_hal_bus::spi::ExclusiveDevice;
use mcrs_ahtx0::Ahtx0;
use mcrs_nrf::{
    HEAP_SIZE, NrfPlatform, NrfStorage,
    battery::{BatteryConfig, NrfBattery},
    sensors::NrfSensors,
    sleep, usb_console,
};
use mcrs_repeater::{
    Repeater,
    app::config::AppConfig,
    first_of,
    platform::{
        NoDisplay,
        led::{GpioLed, PinState},
        temp_humidity::TempHumidity,
    },
};
use mcrs_sht3x::Sht3x;
use mcrs_sht4x::{Address as Sht4xAddress, Sht4x};
use mcrs_shtc3::Shtc3;
use mcrs_sx1262::{BoardConfig, Sx1262, TcxoCtrlVoltage};
use panic_probe as _;

const MODEL: &str = "SenseCAP Solar Node P1";
/// Telemetry channel for the Grove temperature and humidity sensor. Channel 1
/// is the nRF52840's own temperature.
const GROVE_SENSOR_CHANNEL: u8 = 2;

#[global_allocator]
static HEAP: Heap = Heap::empty();

bind_interrupts!(struct Irqs {
    TEMP => embassy_nrf::temp::InterruptHandler;
    USBD => embassy_nrf::usb::InterruptHandler<peripherals::USBD>;
    CLOCK_POWER => embassy_nrf::usb::vbus_detect::InterruptHandler;
    SAADC => embassy_nrf::saadc::InterruptHandler;
    TWISPI0 => twim::InterruptHandler<peripherals::TWISPI0>;
    TWISPI1 => spim::InterruptHandler<peripherals::TWISPI1>;
});

#[embassy_executor::main]
async fn main(_spawner: embassy_executor::Spawner) -> ! {
    unsafe {
        embedded_alloc::init!(HEAP, HEAP_SIZE);
    }

    let mut config = embassy_nrf::config::Config::default();
    config.lfclk_source = embassy_nrf::config::LfclkSource::ExternalXtal;
    // Solar P1 (XIAO nRF52840 Plus) has the external components for the VDD DC/DC converter.
    config.dcdc.reg1 = true;
    let p = embassy_nrf::init(config);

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
    sleep::check_startup_voltage(&mut battery, &mut storage).await;
    storage.initialize();
    reset.set_high();

    let mut usb_config = embassy_usb::Config::new(0x2886, 0x0059);
    usb_config.manufacturer = Some("Seeed Studio");
    usb_config.product = Some("MCRS SenseCAP Solar Node P1");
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
        Output::new(p.P0_15, Level::Low, OutputDrive::Standard),
        PinState::High,
    )
    .unwrap();
    let mut display = NoDisplay;
    let mut button = Input::new(p.P1_07, Pull::Up);

    // The Grove port has SDA on P0.09 and SCL on P0.10. Each supported sensor
    // gets a handle to the bus, and the first to answer is used.
    let mut twim_config = twim::Config::default();
    twim_config.sda_pullup = true;
    twim_config.scl_pullup = true;
    // EasyDMA cannot send commands that the compiler has placed in flash.
    let mut twim_ram_buffer = [0u8; 16];
    let grove = Mutex::<NoopRawMutex, _>::new(Twim::new(
        p.TWISPI0,
        Irqs,
        p.P0_09,
        p.P0_10,
        twim_config,
        &mut twim_ram_buffer,
    ));
    // The SHT4x goes first, as it shares its addresses with the SHT3x.
    let grove_sensor = first_of!(
        Sht4x::new(I2cDevice::new(&grove), Sht4xAddress::Address0x44, Delay),
        Sht4x::new(I2cDevice::new(&grove), Sht4xAddress::Address0x45, Delay),
        Sht3x::new(I2cDevice::new(&grove), 0x44, Delay),
        Sht3x::new(I2cDevice::new(&grove), 0x45, Delay),
        Shtc3::new(I2cDevice::new(&grove), Delay),
        Ahtx0::new(I2cDevice::new(&grove), Delay),
    );
    let mut sensors = (
        NrfSensors(embassy_nrf::temp::Temp::new(p.TEMP, Irqs)),
        TempHumidity::new(grove_sensor, GROVE_SENSOR_CHANNEL),
    );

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
    let radio_asleep = sleep::shutdown_radio(&mut radio).await;
    drop(radio);
    rx_enable.set_low();
    drop(spim);
    drop(sensors);
    drop(grove);
    if !radio_asleep {
        reset.set_low();
    }
    sleep::enter(sleep_request, lowvoltage, &mut battery).await
}
