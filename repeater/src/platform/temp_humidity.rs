//! The interface that each temperature and relative humidity sensor crate,
//! such as `mcrs-sht4x`, implements, and the telemetry readings from
//! whichever sensor answers.
//!
//! [`first_of!`](crate::first_of) chains the sensors a board might have, so
//! that one image works with any of them. [`TempHumidity`] reports the chosen
//! sensor's readings to the repeater, and looks for a sensor again after a
//! failed measurement, so one can be plugged in or replaced while the repeater
//! runs.

use super::sensors::{SensorReadings, SensorValue, Sensors};
use core::future::Future;
use defmt::{debug, info, warn};

/// One measurement.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Measurement {
    /// Thousandths of a degree Celsius.
    pub milli_celsius: i32,
    /// Thousandths of a percent relative humidity.
    pub milli_percent_rh: i32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, defmt::Format)]
pub enum Error {
    /// The I²C transfer failed, usually because nothing answered.
    Bus,
    /// The sensor's data failed its checksum.
    Checksum,
    /// The sensor did not finish in time.
    Timeout,
}

/// A temperature and humidity sensor.
pub trait TempHumiditySensor {
    /// The sensor's name, for logs.
    fn name(&self) -> &'static str;

    /// Checks that the sensor answers, and readies it to measure. This comes
    /// before the first measurement, and again after any that fails.
    fn probe(&mut self) -> impl Future<Output = Result<(), Error>>;

    /// Measures, after a successful probe.
    fn measure(&mut self) -> impl Future<Output = Result<Measurement, Error>>;
}

/// Whichever of two sensors answers a probe, preferring the first.
pub struct FirstOf<A, B> {
    first: A,
    second: B,
    chosen: Option<Choice>,
}

#[derive(Clone, Copy)]
enum Choice {
    First,
    Second,
}

impl<A, B> FirstOf<A, B> {
    pub fn new(first: A, second: B) -> Self {
        Self {
            first,
            second,
            chosen: None,
        }
    }
}

impl<A: TempHumiditySensor, B: TempHumiditySensor> TempHumiditySensor for FirstOf<A, B> {
    fn name(&self) -> &'static str {
        match self.chosen {
            Some(Choice::First) => self.first.name(),
            Some(Choice::Second) => self.second.name(),
            None => "none",
        }
    }

    async fn probe(&mut self) -> Result<(), Error> {
        self.chosen = None;
        if self.first.probe().await.is_ok() {
            self.chosen = Some(Choice::First);
            return Ok(());
        }
        self.second.probe().await?;
        self.chosen = Some(Choice::Second);
        Ok(())
    }

    async fn measure(&mut self) -> Result<Measurement, Error> {
        match self.chosen {
            Some(Choice::First) => self.first.measure().await,
            Some(Choice::Second) => self.second.measure().await,
            None => Err(Error::Bus),
        }
    }
}

/// Chains temperature and humidity sensors with
/// [`FirstOf`](crate::platform::temp_humidity::FirstOf), preferring the
/// earlier ones: `first_of!(a, b, c)` is `FirstOf::new(a, FirstOf::new(b, c))`.
#[macro_export]
macro_rules! first_of {
    ($sensor:expr $(,)?) => {
        $sensor
    };
    ($first:expr, $($rest:expr),+ $(,)?) => {
        $crate::platform::temp_humidity::FirstOf::new($first, $crate::first_of!($($rest),+))
    };
}

/// Reports a sensor's temperature and humidity on one telemetry channel.
pub struct TempHumidity<S> {
    sensor: S,
    channel: u8,
    ready: bool,
}

impl<S> TempHumidity<S> {
    pub fn new(sensor: S, channel: u8) -> Self {
        Self {
            sensor,
            channel,
            ready: false,
        }
    }
}

impl<S: TempHumiditySensor> Sensors for TempHumidity<S> {
    async fn sample(&mut self, readings: &mut SensorReadings) {
        if !self.ready {
            if let Err(error) = self.sensor.probe().await {
                debug!("no sensor found ({})", error);
                return;
            }
            info!("found sensor: {}", self.sensor.name());
            self.ready = true;
        }
        match self.sensor.measure().await {
            Ok(measurement) => {
                readings.push(
                    self.channel,
                    SensorValue::Temperature(decicelsius(measurement.milli_celsius)),
                );
                readings.push(
                    self.channel,
                    SensorValue::RelativeHumidity(half_percent(measurement.milli_percent_rh)),
                );
            }
            Err(error) => {
                warn!(
                    "{} reading failed ({})",
                    self.sensor.name(),
                    error
                );
                // Look for a sensor again next time, in case it was replaced.
                self.ready = false;
            }
        }
    }
}

/// Rounds halves away from zero.
fn decicelsius(milli_celsius: i32) -> i16 {
    let rounded = milli_celsius.saturating_add(if milli_celsius < 0 { -50 } else { 50 }) / 100;
    rounded.clamp(i16::MIN.into(), i16::MAX.into()) as i16
}

/// The nearest half percent, from 0 to 200.
fn half_percent(milli_percent: i32) -> u8 {
    ((milli_percent.clamp(0, 100_000) + 250) / 500) as u8
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::sensors::SensorReading;
    use alloc::vec::Vec;
    use embassy_futures::block_on;

    struct Fake {
        name: &'static str,
        present: bool,
        result: Result<Measurement, Error>,
        probes: u32,
    }

    fn fake(name: &'static str, present: bool, result: Result<Measurement, Error>) -> Fake {
        Fake {
            name,
            present,
            result,
            probes: 0,
        }
    }

    impl TempHumiditySensor for Fake {
        fn name(&self) -> &'static str {
            self.name
        }

        async fn probe(&mut self) -> Result<(), Error> {
            self.probes += 1;
            if self.present { Ok(()) } else { Err(Error::Bus) }
        }

        async fn measure(&mut self) -> Result<Measurement, Error> {
            self.result
        }
    }

    const MEASUREMENT: Measurement = Measurement {
        milli_celsius: 21_350,
        milli_percent_rh: 56_249,
    };

    fn sample<S: TempHumiditySensor>(sensor: &mut TempHumidity<S>) -> Vec<SensorReading> {
        let mut readings = SensorReadings::default();
        block_on(sensor.sample(&mut readings));
        readings.iter().copied().collect()
    }

    #[test]
    fn readings_are_in_telemetry_units_on_the_channel() {
        let mut sensor = TempHumidity::new(fake("A", true, Ok(MEASUREMENT)), 2);
        assert_eq!(
            sample(&mut sensor),
            [
                SensorReading {
                    channel: 2,
                    value: SensorValue::Temperature(214),
                },
                SensorReading {
                    channel: 2,
                    value: SensorValue::RelativeHumidity(112),
                },
            ]
        );
    }

    #[test]
    fn conversions_round_and_clamp() {
        assert_eq!(decicelsius(-25), 0);
        assert_eq!(decicelsius(-50), -1);
        assert_eq!(decicelsius(i32::MAX), i16::MAX);
        assert_eq!(decicelsius(i32::MIN), i16::MIN);
        assert_eq!(half_percent(-3_000), 0);
        assert_eq!(half_percent(249), 0);
        assert_eq!(half_percent(250), 1);
        assert_eq!(half_percent(104_000), 200);
    }

    #[test]
    fn first_of_prefers_earlier_sensors_and_falls_back() {
        let other = Measurement {
            milli_celsius: 0,
            milli_percent_rh: 0,
        };
        let mut sensor = first_of!(
            fake("A", false, Ok(MEASUREMENT)),
            fake("B", true, Ok(other)),
            fake("C", true, Ok(MEASUREMENT)),
        );
        assert_eq!(sensor.name(), "none");
        assert_eq!(block_on(sensor.measure()), Err(Error::Bus));
        assert_eq!(block_on(sensor.probe()), Ok(()));
        assert_eq!(sensor.name(), "B");
        assert_eq!(block_on(sensor.measure()), Ok(other));
        assert_eq!(sensor.second.second.probes, 0);

        sensor.first.present = true;
        assert_eq!(block_on(sensor.probe()), Ok(()));
        assert_eq!(sensor.name(), "A");
        assert_eq!(block_on(sensor.measure()), Ok(MEASUREMENT));
    }

    #[test]
    fn nothing_answering_gives_no_readings() {
        let mut sensor = TempHumidity::new(
            first_of!(
                fake("A", false, Ok(MEASUREMENT)),
                fake("B", false, Ok(MEASUREMENT))
            ),
            2,
        );
        assert!(sample(&mut sensor).is_empty());
        assert!(!sensor.ready);
        assert_eq!(sensor.sensor.second.probes, 1);
    }

    #[test]
    fn a_failed_measurement_probes_again() {
        let mut sensor = TempHumidity::new(fake("A", true, Err(Error::Checksum)), 2);
        assert!(sample(&mut sensor).is_empty());
        assert!(!sensor.ready);
        sensor.sensor.result = Ok(MEASUREMENT);
        assert_eq!(sample(&mut sensor).len(), 2);
        assert_eq!(sensor.sensor.probes, 2);
        // A working sensor is not probed again.
        assert_eq!(sample(&mut sensor).len(), 2);
        assert_eq!(sensor.sensor.probes, 2);
    }
}
