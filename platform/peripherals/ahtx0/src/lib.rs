#![no_std]
//! An Aosong AHT10 or AHT20 (also sold as the DHT20), through the `ahtx0`
//! crate.

use ahtx0::AHTx0;
use embedded_hal_async::{delay::DelayNs, i2c::I2c};
use mcrs_repeater::platform::temp_humidity::{Error, Measurement, TempHumiditySensor};

pub struct Ahtx0<I2C: I2c, D> {
    sensor: AHTx0<I2C>,
    delay: D,
}

impl<I2C: I2c, D: DelayNs> Ahtx0<I2C, D> {
    pub fn new(i2c: I2C, delay: D) -> Self {
        Self {
            sensor: AHTx0::new(i2c),
            delay,
        }
    }
}

impl<I2C: I2c, D: DelayNs> TempHumiditySensor for Ahtx0<I2C, D> {
    fn name(&self) -> &'static str {
        "AHTx0"
    }

    /// Loads the sensor's calibration, which it must have to measure.
    async fn probe(&mut self) -> Result<(), Error> {
        self.sensor.calibrate(&mut self.delay).await.map_err(error)
    }

    async fn measure(&mut self) -> Result<Measurement, Error> {
        let measurement = self
            .sensor
            .measure(&mut self.delay)
            .await
            .map_err(error)?;
        Ok(Measurement {
            milli_celsius: measurement.temperature.as_millidegrees_celsius(),
            milli_percent_rh: measurement.humidity.as_millipercent(),
        })
    }
}

fn error<E: embedded_hal_async::i2c::Error>(error: ahtx0::Error<E>) -> Error {
    match error {
        ahtx0::Error::Crc => Error::Checksum,
        ahtx0::Error::Timeout => Error::Timeout,
        _ => Error::Bus,
    }
}
