#![no_std]
//! A Sensirion SHT4x (SHT40, SHT41 or SHT45), through the `sht4x` crate.

use embedded_hal_async::{delay::DelayNs, i2c::I2c};
use mcrs_repeater::platform::temp_humidity::{Error, Measurement, TempHumiditySensor};
use sht4x::{Precision, Sht4xAsync};

pub use sht4x::Address;

pub struct Sht4x<I2C, D> {
    sensor: Sht4xAsync<I2C, D>,
    delay: D,
}

impl<I2C: I2c, D: DelayNs> Sht4x<I2C, D> {
    pub fn new(i2c: I2C, address: Address, delay: D) -> Self {
        Self {
            sensor: Sht4xAsync::new_with_address(i2c, address),
            delay,
        }
    }
}

impl<I2C: I2c, D: DelayNs> TempHumiditySensor for Sht4x<I2C, D> {
    fn name(&self) -> &'static str {
        "SHT4x"
    }

    /// Reads the serial number. An SHT3x, which shares the SHT4x's
    /// addresses, refuses to.
    async fn probe(&mut self) -> Result<(), Error> {
        self.sensor
            .serial_number(&mut self.delay)
            .await
            .map(|_| ())
            .map_err(error)
    }

    async fn measure(&mut self) -> Result<Measurement, Error> {
        let measurement = self
            .sensor
            .measure(Precision::High, &mut self.delay)
            .await
            .map_err(error)?;
        Ok(Measurement {
            milli_celsius: measurement.temperature_milli_celsius(),
            milli_percent_rh: measurement.humidity_milli_percent(),
        })
    }
}

fn error<E: embedded_hal_async::i2c::Error>(error: sht4x::Error<E>) -> Error {
    match error {
        sht4x::Error::Crc => Error::Checksum,
        _ => Error::Bus,
    }
}
