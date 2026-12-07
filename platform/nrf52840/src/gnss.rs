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

/// Decodes a `$..GGA` sentence into a fix.
///
/// Returns `None` when the checksum is wrong or the sentence is truncated.
/// A receiver that is still searching reports quality 0 with no position; that
/// is returned so callers can tell "no fix yet" from "no receiver", and they
/// must check `quality` before using the position.
pub fn parse_gga(line: &[u8]) -> Option<Fix> {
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
    // The talker ID varies ($GNGGA, $GPGGA), so only the sentence type is fixed.
    if payload.get(2..5) != Some(b"GGA") {
        return None;
    }

    let mut fields = payload.split(|&byte| byte == b',');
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
