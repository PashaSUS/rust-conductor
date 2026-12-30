//! When a WAIT task ends by itself: after its `duration` or at its `until` time.

use std::str::FromStr;

use chrono::{DateTime, Duration, NaiveDate, NaiveDateTime, NaiveTime, TimeZone, Utc};
use chrono_tz::Tz;
use serde_json::Value;

/// `None` = only a signal or an update ends the task.
pub(crate) fn wait_end(input: &Value, now: DateTime<Utc>) -> Result<Option<DateTime<Utc>>, String> {
    let text = |name: &str| match input.get(name) {
        Some(Value::String(s)) if !s.trim().is_empty() => Some(s.trim().to_string()),
        Some(Value::Number(n)) => Some(n.to_string()),
        _ => None,
    };
    match (text("duration"), text("until")) {
        (Some(_), Some(_)) => {
            Err("Both 'duration' and 'until' specified. Please provide only one input".into())
        }
        (Some(duration), None) => parse_duration(&duration)
            .and_then(|d| now.checked_add_signed(d))
            .map(Some)
            .ok_or_else(|| format!("Not a valid duration: {duration}")),
        (None, Some(until)) => parse_until(&until)
            .map(Some)
            .ok_or_else(|| format!("Not a valid date: {until}")),
        (None, None) => Ok(None),
    }
}

/// `10s`, `5m`, `2 hours`, `1 day 30 minutes`. A bare number is in seconds.
fn parse_duration(text: &str) -> Option<Duration> {
    if let Ok(seconds) = text.parse::<i64>() {
        return Duration::try_seconds(seconds);
    }
    let mut total = Duration::zero();
    let mut rest = text;
    while !rest.is_empty() {
        let digits = rest.find(|c: char| !c.is_ascii_digit())?;
        let (number, tail) = rest.split_at(digits);
        let tail = tail.trim_start();
        let end = tail
            .find(|c: char| !c.is_ascii_alphabetic())
            .unwrap_or(tail.len());
        let (unit, tail) = tail.split_at(end);
        let seconds: i64 = match unit.to_ascii_lowercase().as_str() {
            "s" | "sec" | "secs" | "second" | "seconds" => 1,
            "m" | "min" | "mins" | "minute" | "minutes" => 60,
            "h" | "hr" | "hrs" | "hour" | "hours" => 3600,
            "d" | "day" | "days" => 86400,
            _ => return None,
        };
        let part = number.parse::<i64>().ok()?.checked_mul(seconds)?;
        total = total.checked_add(&Duration::try_seconds(part)?)?;
        rest = tail.trim_start();
    }
    Some(total)
}

/// `yyyy-MM-dd`, `yyyy-MM-dd HH:mm` or `yyyy-MM-dd HH:mm z`, in UTC without a zone.
fn parse_until(text: &str) -> Option<DateTime<Utc>> {
    let mut parts = text.split_whitespace();
    let date = NaiveDate::parse_from_str(parts.next()?, "%Y-%m-%d").ok()?;
    let time = match parts.next() {
        Some(time) => NaiveTime::parse_from_str(time, "%H:%M").ok()?,
        None => NaiveTime::MIN,
    };
    let local = NaiveDateTime::new(date, time);
    let zone = parts.next().unwrap_or("UTC");
    if parts.next().is_some() {
        return None;
    }
    if let Ok(tz) = Tz::from_str(zone) {
        return tz
            .from_local_datetime(&local)
            .earliest()
            .map(|t| t.with_timezone(&Utc));
    }
    // GMT+2, UTC-05:30, +02:00
    let offset = zone.trim_start_matches("GMT").trim_start_matches("UTC");
    let sign = match offset.chars().next()? {
        '+' => 1,
        '-' => -1,
        _ => return None,
    };
    let (hours, minutes) = offset[1..].split_once(':').unwrap_or((&offset[1..], "0"));
    let minutes = hours.parse::<i64>().ok()? * 60 + minutes.parse::<i64>().ok()?;
    if minutes > 18 * 60 {
        return None;
    }
    Some(local.and_utc() - Duration::minutes(sign * minutes))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn end(input: Value) -> Result<Option<DateTime<Utc>>, String> {
        wait_end(&input, "2027-01-01T00:00:00Z".parse().unwrap())
    }

    fn at(text: &str) -> Result<Option<DateTime<Utc>>, String> {
        Ok(Some(text.parse().unwrap()))
    }

    #[test]
    fn durations_take_several_units() {
        assert_eq!(
            end(json!({ "duration": "2 seconds" })),
            at("2027-01-01T00:00:02Z")
        );
        assert_eq!(
            end(json!({ "duration": "1d2h 30 minutes" })),
            at("2027-01-02T02:30:00Z")
        );
        assert_eq!(end(json!({ "duration": 90 })), at("2027-01-01T00:01:30Z"));
    }

    #[test]
    fn dates_take_a_time_and_a_zone() {
        assert_eq!(
            end(json!({ "until": "2027-07-01" })),
            at("2027-07-01T00:00:00Z")
        );
        assert_eq!(
            end(json!({ "until": "2027-07-01 10:30" })),
            at("2027-07-01T10:30:00Z")
        );
        assert_eq!(
            end(json!({ "until": "2027-07-01 10:30 Europe/Belgrade" })),
            at("2027-07-01T08:30:00Z")
        );
        assert_eq!(
            end(json!({ "until": "2027-07-01 10:30 GMT+02:00" })),
            at("2027-07-01T08:30:00Z")
        );
    }

    #[test]
    fn anything_else_waits_for_a_signal_or_is_refused() {
        assert_eq!(end(json!({ "x": 1 })), Ok(None));
        for bad in [
            json!({ "duration": "soon" }),
            json!({ "duration": "99999999999999999d" }),
            json!({ "until": "tomorrow" }),
            json!({ "until": "2027-07-01 10:30 Nowhere" }),
            json!({ "duration": "1s", "until": "2027-07-01" }),
        ] {
            assert!(end(bad.clone()).is_err(), "{bad}");
        }
    }
}
