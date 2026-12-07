//! NMEA 0183 parsing for boards with a serial GNSS receiver.
//!
//! Only the sentences a repeater needs are decoded: GGA carries the fix
//! quality, the satellite count and the position, which is everything the
//! advert needs. The receiver's own configuration is left at its defaults.

/// The longest sentence this parser will look at, excluding the line ending.
pub const MAX_SENTENCE_LEN: usize = 96;

/// A position and fix quality decoded from a GGA sentence.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Fix {
    pub latitude_microdegrees: i32,
    pub longitude_microdegrees: i32,
    pub satellites: u8,
    pub quality: u8,
}

/// What one GSV sentence says about the sky.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SkyView {
    /// Satellites this constellation reports in view.
    pub satellites: u8,
    /// Strongest carrier-to-noise ratio in the sentence, in dB-Hz.
    pub best_cno: u8,
}

/// Decodes a `$..GSV` sentence, which carries four fields per satellite:
/// PRN, elevation, azimuth and C/N0.
pub fn parse_gsv(line: &[u8]) -> Option<SkyView> {
    let fields = checked_fields(line)?;
    if fields.get(2..5) != Some(b"GSV") {
        return None;
    }
    let mut fields = fields.split(|&byte| byte == b',').skip(1);
    let _messages = fields.next()?;
    let _number = fields.next()?;
    let satellites = parse_u8(fields.next()?)?;

    let mut best_cno = 0;
    for (index, field) in fields.enumerate() {
        // Four fields per satellite; the fourth is its signal strength.
        if index % 4 == 3 && !field.is_empty() {
            best_cno = best_cno.max(parse_u8(field).unwrap_or(0));
        }
    }

    Some(SkyView {
        satellites,
        best_cno,
    })
}

/// What one GSA sentence says about the solution.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FixQuality {
    /// Raw NMEA fix type: 1 is no fix, 2 is a 2D fix, 3 is a 3D fix.
    pub fix_type: u8,
    /// Horizontal dilution of precision in hundredths, when reported.
    pub hdop_centi: Option<u16>,
}

/// Decodes a `$..GSA` sentence.
///
/// The fix type comes from the receiver's own solution, which is more reliable
/// than inferring it from a satellite count.
pub fn parse_gsa(line: &[u8]) -> Option<FixQuality> {
    let fields = checked_fields(line)?;
    if fields.get(2..5) != Some(b"GSA") {
        return None;
    }
    let mut fields = fields.split(|&byte| byte == b',').skip(1);
    let _mode = fields.next()?;
    let fix_type = parse_u8(fields.next()?)?;
    // Twelve satellite slots follow, then PDOP, HDOP and VDOP.
    let hdop_centi = fields.nth(13).and_then(parse_hundredths);
    Some(FixQuality {
        fix_type,
        hdop_centi,
    })
}

/// Parses a decimal field such as `1.32` into hundredths.
fn parse_hundredths(field: &[u8]) -> Option<u16> {
    let point = field.iter().position(|&byte| byte == b'.')?;
    let whole = parse_u8(&field[..point])?;
    let fraction = &field[point + 1..];
    let hundredths = match fraction.len() {
        0 => 0,
        1 => parse_u8(fraction)? * 10,
        _ => parse_u8(&fraction[..2])?,
    };
    Some(u16::from(whole) * 100 + u16::from(hundredths))
}

/// Returns the payload when the framing and checksum are valid.
///
/// Diagnostics use this to count good and bad sentences without decoding them.
pub fn sentence_payload(line: &[u8]) -> Option<&[u8]> {
    checked_fields(line)
}

/// Strips the framing, verifies the checksum and returns the payload.
///
/// Both decoders share this so they agree on what counts as a valid sentence.
fn checked_fields(line: &[u8]) -> Option<&[u8]> {
    let line = trim_line_ending(line);
    let body = line.strip_prefix(b"$")?;
    let star = body.iter().position(|&byte| byte == b'*')?;
    let (payload, checksum) = body.split_at(star);
    if checksum.len() < 3 {
        return None;
    }
    let expected = (hex_digit(checksum[1])? << 4) | hex_digit(checksum[2])?;
    let actual = payload.iter().fold(0u8, |acc, &byte| acc ^ byte);
    if actual != expected {
        return None;
    }
    Some(payload)
}

/// Decodes a `$..GGA` sentence into a fix.
///
/// Returns `None` when the checksum is wrong or the sentence is truncated.
/// A receiver that is still searching reports quality 0 with no position; that
/// is returned so callers can tell "no fix yet" from "no receiver", and they
/// must check `quality` before using the position.
pub fn parse_gga(line: &[u8]) -> Option<Fix> {
    let fields = checked_fields(line)?;
    // The talker ID varies ($GNGGA, $GPGGA), so only the sentence type is fixed.
    if fields.get(2..5) != Some(b"GGA") {
        return None;
    }

    let mut fields = fields.split(|&byte| byte == b',');
    let _sentence = fields.next()?;
    let _time = fields.next()?;
    let latitude = fields.next()?;
    let latitude_hemisphere = fields.next()?;
    let longitude = fields.next()?;
    let longitude_hemisphere = fields.next()?;
    // With no fix, some receivers leave the quality and satellite fields
    // empty rather than writing zeros.
    let quality = parse_u8_or_zero(fields.next()?)?;
    let satellites = parse_u8_or_zero(fields.next()?)?;

    // A receiver without a fix sends empty coordinate and hemisphere fields.
    let latitude_microdegrees = if latitude.is_empty() {
        0
    } else {
        parse_coordinate(latitude, *latitude_hemisphere.first()?)?
    };
    let longitude_microdegrees = if longitude.is_empty() {
        0
    } else {
        parse_coordinate(longitude, *longitude_hemisphere.first()?)?
    };

    Some(Fix {
        latitude_microdegrees,
        longitude_microdegrees,
        satellites,
        quality,
    })
}

fn trim_line_ending(line: &[u8]) -> &[u8] {
    let mut end = line.len();
    while end > 0 && matches!(line[end - 1], b'\r' | b'\n') {
        end -= 1;
    }
    &line[..end]
}

/// NMEA checksums are two hex digits; some receivers send them in lower case.
fn hex_digit(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// Like [`parse_u8`], but an empty field counts as zero.
fn parse_u8_or_zero(field: &[u8]) -> Option<u8> {
    if field.is_empty() {
        return Some(0);
    }
    parse_u8(field)
}

fn parse_u8(field: &[u8]) -> Option<u8> {
    let mut value = 0u16;
    if field.is_empty() {
        return None;
    }
    for &byte in field {
        if !byte.is_ascii_digit() {
            return None;
        }
        value = value.checked_mul(10)?.checked_add(u16::from(byte - b'0'))?;
    }
    u8::try_from(value).ok()
}

/// Converts `ddmm.mmmm` or `dddmm.mmmm` plus a hemisphere into microdegrees.
fn parse_coordinate(field: &[u8], hemisphere: u8) -> Option<i32> {
    let mut value = 0u64;
    let mut fraction_digits = 0u32;
    let mut seen_point = false;
    for &byte in field {
        match byte {
            b'0'..=b'9' => {
                value = value.checked_mul(10)?.checked_add(u64::from(byte - b'0'))?;
                if seen_point {
                    fraction_digits += 1;
                }
            }
            b'.' if !seen_point => seen_point = true,
            _ => return None,
        }
    }
    let scale = 10u64.checked_pow(fraction_digits)?;
    let degrees = value / (100 * scale);
    let minutes_scaled = value % (100 * scale);
    // minutes_scaled is minutes * scale, so this is minutes in micro-units.
    let micro_minutes = minutes_scaled.checked_mul(1_000_000)? / scale;
    let mut microdegrees =
        i64::try_from(degrees).ok()? * 1_000_000 + i64::try_from(micro_minutes).ok()? / 60;
    if matches!(hemisphere, b'S' | b'W') {
        microdegrees = -microdegrees;
    }
    i32::try_from(microdegrees).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_a_fix() {
        let fix = parse_gga(
            b"$GNGGA,121212.00,5412.3456,N,00048.7654,W,1,08,0.9,120.0,M,46.9,M,,*60\r\n",
        )
        .expect("fix");
        // 54 degrees + 12.3456 minutes; 0 degrees + 48.7654 minutes west.
        assert_eq!(fix.latitude_microdegrees, 54_205_760);
        assert_eq!(fix.longitude_microdegrees, -812_756);
        assert_eq!(fix.satellites, 8);
        assert_eq!(fix.quality, 1);
    }

    #[test]
    fn reports_a_searching_receiver() {
        let fix =
            parse_gga(b"$GPGGA,000001.00,0000.0000,N,00000.0000,E,0,00,99.9,0.0,M,0.0,M,,*65")
                .expect("sentence");
        assert_eq!(fix.quality, 0);
        assert_eq!(fix.satellites, 0);
    }

    #[test]
    fn parses_a_three_dimensional_fix_with_hdop() {
        let quality =
            parse_gsa(b"$GPGSA,A,3,04,05,,09,12,,,24,,,,,2.5,1.3,2.1*39").expect("sentence");
        assert_eq!(quality.fix_type, 3);
        assert_eq!(quality.hdop_centi, Some(130));
    }

    #[test]
    fn parses_a_two_dimensional_fix() {
        let quality =
            parse_gsa(b"$GPGSA,A,2,04,05,,09,12,,,24,,,,,2.5,1.3,2.1*38").expect("sentence");
        assert_eq!(quality.fix_type, 2);
    }

    #[test]
    fn parses_rmc_time_and_date() {
        let utc = parse_rmc(b"$GNRMC,005519.00,A,5436.1234,N,00112.3456,W,0.0,,090826,,,A*77")
            .expect("sentence");
        assert_eq!(
            utc,
            Utc {
                year: 2026,
                month: 8,
                day: 9,
                hour: 0,
                minute: 55,
                second: 19
            }
        );
        assert_eq!(unix_seconds(utc), Some(1_786_236_919));
    }

    #[test]
    fn rejects_rmc_without_a_fix() {
        assert!(parse_rmc(b"$GNRMC,005519.00,V,,,,,,,090826,,,N,V*14").is_none());
    }

    #[test]
    fn accepts_empty_quality_and_satellites() {
        let fix = parse_gga(b"$GNGGA,005520.00,,,,,0,,,,,,,*78").expect("sentence");
        assert_eq!(fix.quality, 0);
        assert_eq!(fix.satellites, 0);
    }

    #[test]
    fn accepts_a_lowercase_checksum() {
        let fix =
            parse_gga(b"$GNGGA,121208.00,5412.3456,N,00048.7654,W,1,08,0.9,120.0,M,46.9,M,,*6b")
                .expect("fix");
        assert_eq!(fix.quality, 1);
    }

    #[test]
    fn rejects_a_bad_checksum() {
        assert!(
            parse_gga(b"$GNGGA,121212.00,5412.3456,N,00048.7654,W,1,08,0.9,120.0,M,46.9,M,,*61")
                .is_none()
        );
    }

    #[test]
    fn ignores_other_sentences() {
        assert!(
            parse_gga(b"$GNRMC,121212.00,A,5412.3456,N,00048.7654,W,0.0,,120626,,,A*6A").is_none()
        );
    }
}

/// UTC date and time decoded from an RMC sentence.
///
/// NMEA already reports UTC, so no leap-second correction is involved; only the
/// two-digit year needs a century, which is read as 20xx.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Utc {
    pub year: u16,
    pub month: u8,
    pub day: u8,
    pub hour: u8,
    pub minute: u8,
    pub second: u8,
}

/// Decodes a `$..RMC` sentence into UTC, but only when it reports an active fix.
///
/// A receiver without a fix sends status `V` and a date it has not verified, so
/// returning `None` there keeps callers from setting the clock from a stale
/// value.
pub fn parse_rmc(line: &[u8]) -> Option<Utc> {
    let fields = checked_fields(line)?;
    if fields.get(2..5) != Some(b"RMC") {
        return None;
    }
    let mut fields = fields.split(|&byte| byte == b',').skip(1);
    let time = fields.next()?;
    if !matches!(fields.next()?, b"A") {
        return None;
    }
    let _latitude = fields.next()?;
    let _north_south = fields.next()?;
    let _longitude = fields.next()?;
    let _east_west = fields.next()?;
    let _speed = fields.next()?;
    let _course = fields.next()?;
    let date = fields.next()?;
    if time.len() < 6 || date.len() < 6 {
        return None;
    }
    let utc = Utc {
        year: 2000 + parse_u8(&date[4..6])? as u16,
        month: parse_u8(&date[2..4])?,
        day: parse_u8(&date[0..2])?,
        hour: parse_u8(&time[0..2])?,
        minute: parse_u8(&time[2..4])?,
        second: parse_u8(&time[4..6])?,
    };
    if !(1..=12).contains(&utc.month)
        || !(1..=31).contains(&utc.day)
        || utc.hour > 23
        || utc.minute > 59
        || utc.second > 59
    {
        return None;
    }
    Some(utc)
}

/// Seconds since the Unix epoch for a decoded UTC value.
pub fn unix_seconds(utc: Utc) -> Option<u32> {
    // Days since 1970-01-01 by the usual civil-calendar shift, which keeps the
    // arithmetic exact for every date this parser can produce.
    let year = utc.year as i32;
    let month = utc.month as i32;
    let shifted_year = if month <= 2 { year - 1 } else { year };
    let era = if shifted_year >= 0 {
        shifted_year
    } else {
        shifted_year - 399
    } / 400;
    let year_of_era = shifted_year - era * 400;
    let shifted_month = (month + 9) % 12;
    let day_of_year = (153 * shifted_month + 2) / 5 + utc.day as i32 - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    let days = era as i64 * 146_097 + day_of_era as i64 - 719_468;
    let seconds =
        days * 86_400 + utc.hour as i64 * 3_600 + utc.minute as i64 * 60 + utc.second as i64;
    u32::try_from(seconds).ok()
}
