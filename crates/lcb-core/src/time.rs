//! Parse the common millisecond view without changing a codec's original clock fields.
use chrono::{Datelike, FixedOffset, Local, NaiveDate, NaiveDateTime, NaiveTime, TimeDelta, TimeZone};
use serde_json::Value;

/// Parse an integer epoch in milliseconds (including a decimal string) or ISO 8601.
/// Offset-free dates and times use the host's local timezone. Codecs with a different
/// numeric unit, such as fractional Unix seconds, must convert it explicitly.
/// Keep the original value separately if the output can preserve more precision.
pub fn parse_ms(input: &Value) -> Option<i64> {
    if let Some(ms) = input.as_i64() {
        return Some(ms);
    }
    let text = input.as_str()?.trim();
    if let Ok(ms) = text.parse::<i64>() {
        return Some(ms);
    }
    let date = NaiveDate::parse_from_str(text.get(..10)?, "%Y-%m-%d").ok()?;
    if date.year() < 1 {
        return None;
    }
    let (time, offset) = match text.get(10..)? {
        "" => (NaiveTime::MIN, None),
        rest => {
            let clock = rest.strip_prefix(['T', 't', ' '])?;
            let end = clock.find(['+', '-', 'Z']).unwrap_or(clock.len());
            let (time, zone) = clock.split_at(end);
            let time = parse_time(time)?;
            let offset = match zone {
                "" => None,
                "Z" => FixedOffset::east_opt(0),
                _ => Some(parse_offset(zone)?),
            };
            (time, offset)
        }
    };
    let wall = date.and_time(time);
    let offset = match offset {
        Some(offset) => offset,
        None => local_offset(wall)?,
    };
    let instant = offset.from_local_datetime(&wall).single()?;
    // Python's datetime keeps six fractional digits. int(timestamp * 1000)
    // truncates towards zero even before the epoch, unlike timestamp_millis().
    Some(instant.timestamp_micros() / 1000)
}

fn pair(value: &str) -> Option<u32> {
    match *value.as_bytes() {
        [a @ b'0'..=b'9', b @ b'0'..=b'9'] => Some(u32::from((a - b'0') * 10 + b - b'0')),
        _ => None,
    }
}

// Accept basic and extended clock forms without accepting malformed partial
// fields. Trim fractions to Python's microseconds, never rounding into a new second.
fn parse_time(clock: &str) -> Option<NaiveTime> {
    let (hms, micros) = match clock.split_once(['.', ',']) {
        None => (clock, 0),
        Some((hms, digits)) => {
            if digits.is_empty() || !digits.as_bytes().iter().all(u8::is_ascii_digit) {
                return None;
            }
            let fraction = &digits[..digits.len().min(6)];
            let micros = fraction.parse::<u32>().ok()? * 10_u32.pow(6 - fraction.len() as u32);
            (hms, micros)
        }
    };
    let hours = pair(hms.get(..2)?)?;
    let (minutes, seconds) = match hms.get(2..)? {
        "" => (0, 0),
        rest if rest.starts_with(':') => {
            let mut fields = rest[1..].split(':');
            let minutes = pair(fields.next()?)?;
            let seconds = pair(fields.next().unwrap_or("00"))?;
            if fields.next().is_some() {
                return None;
            }
            (minutes, seconds)
        }
        rest => (pair(rest.get(..2)?)?, pair(if rest.len() == 2 { "00" } else { rest.get(2..)? })?),
    };
    NaiveTime::from_hms_micro_opt(hours, minutes, seconds, micros)
}

fn parse_offset(zone: &str) -> Option<FixedOffset> {
    let sign = match zone.as_bytes().first()? {
        b'+' => 1,
        b'-' => -1,
        _ => return None,
    };
    let difference = parse_time(&zone[1..])? - NaiveTime::MIN;
    let seconds = difference.num_seconds();
    if difference != TimeDelta::seconds(seconds) {
        return None;
    }
    FixedOffset::east_opt(sign * seconds as i32)
}

fn local_offset(wall: NaiveDateTime) -> Option<FixedOffset> {
    // Match the default fold=0 behavior of naive datetime.timestamp(): use
    // the first occurrence at a fall-back and the pre-transition offset in a gap.
    if let Some(local) = Local.from_local_datetime(&wall).earliest() {
        return Some(*local.offset());
    }
    let before = wall.checked_sub_signed(TimeDelta::days(1))?;
    Local.from_local_datetime(&before).latest().map(|d| *d.offset())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn explicit_zone_is_independent_of_local_time() {
        for value in [
            "1970-01-01T00:00:00.123456789Z",
            "1970-01-01 05:30:00.123456+05:30",
            " 1969-12-31T20:30:00.123-0330 ",
            "1970-01-01T010000,123+01",
            "1970-01-01T00:00:30.123456789123+00:00:30",
        ] {
            assert_eq!(parse_ms(&json!(value)), Some(123));
        }
        assert_eq!(parse_ms(&json!("1969-12-31T23:59:59.9989Z")), Some(-1));
        assert_eq!(parse_ms(&json!("1970-01-01T00:00:00.5Z")), Some(500));
        assert_eq!(parse_ms(&json!("1970-01-01T00:00Z")), Some(0));
    }

    #[test]
    fn naive_clock_uses_the_host_offset() {
        let local = Local.timestamp_millis_opt(0).single().unwrap();
        let value = local.format("%Y-%m-%dT%H:%M:%S.000").to_string();
        assert_eq!(parse_ms(&json!(value)), Some(0));
    }

    #[test]
    fn absence_and_malformed_values_are_distinct_from_zero() {
        assert_eq!(parse_ms(&json!(0)), Some(0));
        assert_eq!(parse_ms(&json!("-1")), Some(-1));
        assert_eq!(parse_ms(&json!(i64::MAX)), Some(i64::MAX));
        for value in [
            json!(null), json!(false), json!(""), json!({}), json!(u64::MAX),
            json!("2025-02-29"), json!("2020-01-01T12:34:60Z"),
            json!("2025-09-10T1:23:45"), json!("2025-09-10T00:00:00.1xZ"),
            json!("2025-09-10T00:00:00+0100x"), json!("2025-09-10T00:00:00+0λ"),
            json!("2025-09-10T00:00:00+00:99"), json!("2025-09-10T00:00:00+24:00"),
        ] {
            assert_eq!(parse_ms(&value), None);
        }
    }
}
