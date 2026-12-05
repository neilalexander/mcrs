#![no_std]
//! A Sensirion SHTC3, through the `shtcx2` crate. It sleeps between
//! measurements, drawing under 1 µA instead of 45 µA.

use embedded_hal_async::{delay::DelayNs, i2c::I2c};
use mcrs_repeater::platform::temp_humidity::{Error, Measurement, TempHumiditySensor};
use shtcx2::asynchronous::{AsyncLowPower, AsyncShtC3, PowerMode, shtc3};

pub struct Shtc3<I2C, D> {
    sensor: AsyncShtC3<I2C>,
    delay: D,
}

impl<I2C: I2c, D: DelayNs> Shtc3<I2C, D> {
    pub fn new(i2c: I2C, delay: D) -> Self {
        Self {
            sensor: shtc3(i2c),
            delay,
        }
    }

    async fn wake(&mut self) {
        // An SHTC3 that is already awake may refuse this; the next command
        // shows whether it is there.
        let _ = self.sensor.wakeup(&mut self.delay).await;
    }
}

impl<I2C: I2c, D: DelayNs> TempHumiditySensor for Shtc3<I2C, D> {
    fn name(&self) -> &'static str {
        "SHTC3"
    }

    /// Reads the ID register, whose bits 11 and 5 to 0 identify an SHTC3.
    async fn probe(&mut self) -> Result<(), Error> {
        self.wake().await;
        let id = self.sensor.raw_id_register().await.map_err(error)?;
        if id & 0x083f != 0x0807 {
            return Err(Error::Bus);
        }
        self.sensor.sleep().await.map_err(error)
    }

    async fn measure(&mut self) -> Result<Measurement, Error> {
        self.wake().await;
        let measurement = self
            .sensor
            .measure(PowerMode::NormalMode, &mut self.delay)
            .await;
        let _ = self.sensor.sleep().await;
        let measurement = measurement.map_err(error)?;
        Ok(Measurement {
            milli_celsius: measurement.temperature.as_millidegrees_celsius(),
            milli_percent_rh: measurement.humidity.as_millipercent(),
        })
    }
}

fn error<E: embedded_hal_async::i2c::Error>(error: shtcx2::Error<E>) -> Error {
    match error {
        shtcx2::Error::Crc => Error::Checksum,
        _ => Error::Bus,
    }
}
