use chrono::{DateTime, NaiveDateTime, Timelike, Utc};
use serde::Serializer;

// ai: claude-sonnet-5-5 | 2026-12-17
/// A `timestamp without time zone` (UTC) as pydantic writes it: ISO 8601, no zone suffix,
/// six fractional digits when there are any and none when the microseconds are zero.
/// chrono's own format would print three digits for a whole number of milliseconds.
pub fn naive_timestamp<S: Serializer>(value: &NaiveDateTime, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.serialize_str(&format_naive(value))
}

pub fn naive_timestamp_option<S: Serializer>(
    value: &Option<NaiveDateTime>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    match value {
        Some(value) => naive_timestamp(value, serializer),
        None => serializer.serialize_none(),
    }
}

fn format_naive(value: &NaiveDateTime) -> String {
    let base = value.format("%Y-%m-%dT%H:%M:%S").to_string();
    match value.nanosecond() / 1_000 {
        0 => base,
        micros => format!("{base}.{micros:06}"),
    }
}

// ai: claude-sonnet-5-5 | 2026-12-17
/// A `timestamptz` as pydantic writes it: the same, with a `Z` suffix for UTC.
pub fn utc_timestamp<S: Serializer>(value: &DateTime<Utc>, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.serialize_str(&format!("{}Z", format_naive(&value.naive_utc())))
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::NaiveDate;

    fn at(micros: u32) -> NaiveDateTime {
        NaiveDate::from_ymd_opt(2026, 12, 17).unwrap().and_hms_micro_opt(9, 5, 3, micros).unwrap()
    }

    #[test]
    fn writes_six_digits_only_when_there_are_microseconds() {
        assert_eq!(format_naive(&at(0)), "2026-12-17T09:05:03");
        assert_eq!(format_naive(&at(123_000)), "2026-12-17T09:05:03.123000");
        assert_eq!(format_naive(&at(7)), "2026-12-17T09:05:03.000007");
    }
}
