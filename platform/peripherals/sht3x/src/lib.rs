#![no_std]
//! A Sensirion SHT3x (SHT30, SHT31 or SHT35), through the `embedded-sht3x`
//! crate.

use embedded_hal_async::{delay::DelayNs, i2c::I2c};
use embedded_sht3x::{Repeatability, Sht3x as Driver};
use mcrs_repeater::platform::temp_humidity::{Error, Measurement, TempHumiditySensor};

/// The driver resets the sensor as it is built, and keeps the bus, so each
/// probe builds it afresh from copies of the bus handle and delay.
pub struct Sht3x<I2C, D> {
    i2c: I2C,
    address: u8,
    delay: D,
    sensor: Option<Driver<I2C, D>>,
}

impl<I2C, D> Sht3x<I2C, D> {
    /// `address` is 0x44, or 0x45 if the sensor's ADDR pin is high.
    pub fn new(i2c: I2C, address: u8, delay: D) -> Self {
        Self {
            i2c,
            address,
            delay,
            sensor: None,
        }
    }
}

impl<I2C: I2c + Clone, D: DelayNs + Clone> TempHumiditySensor for Sht3x<I2C, D> {
    fn name(&self) -> &'static str {
        "SHT3x"
    }

    async fn probe(&mut self) -> Result<(), Error> {
        self.sensor = None;
        let mut sensor = Driver::new(self.i2c.clone(), self.address, self.delay.clone())
            .await
            .map_err(error)?;
        // Anything at the address acknowledges the reset, but only an SHT3x
        // sends a status register with a valid checksum.
        sensor.get_status().await.map_err(error)?;
        sensor.repeatability = Repeatability::High;
        self.sensor = Some(sensor);
        Ok(())
    }

    async fn measure(&mut self) -> Result<Measurement, Error> {
        let sensor = self.sensor.as_mut().ok_or(Error::Bus)?;
        let measurement = sensor.single_measurement().await.map_err(error)?;
        Ok(Measurement {
            milli_celsius: thousandths(measurement.temperature.0),
            milli_percent_rh: thousandths(measurement.relative_humidity.value()),
        })
    }
}

fn error<E: embedded_hal_async::i2c::Error>(error: embedded_sht3x::Error<E>) -> Error {
    match error {
        embedded_sht3x::Error::BadCrc => Error::Checksum,
        _ => Error::Bus,
    }
}

/// To the nearest thousandth. The driver gives degrees and percent as `f32`.
fn thousandths(value: f32) -> i32 {
    let thousandths = value * 1_000.0;
    // `as` saturates, and takes NaN to zero.
    (thousandths + if thousandths < 0.0 { -0.5 } else { 0.5 }) as i32
}

#[cfg(test)]
mod tests {
    use super::thousandths;

    #[test]
    fn values_round_to_the_nearest_thousandth() {
        assert_eq!(thousandths(21.3456), 21_346);
        assert_eq!(thousandths(-10.25), -10_250);
        assert_eq!(thousandths(100.0), 100_000);
        assert_eq!(thousandths(f32::NAN), 0);
        assert_eq!(thousandths(1e12), i32::MAX);
    }
}
