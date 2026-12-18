//! Local-calendar-day bucketing helpers.
//!
//! Timestamps stay stored and compared as UTC instants everywhere. Only
//! day-derived values (streak days, weekly `days_played` / `plays_per_day`,
//! the calendar heatmap) bucket by the player's LOCAL calendar day: the date
//! of a timestamp after converting it with the system time zone at that
//! instant. Conversion happens per timestamp, so DST transitions across
//! half-year boundaries apply the offset active at each play.
//!
//! Tests inject a fixed offset (`chrono::FixedOffset`) instead of the system
//! zone so results never depend on the machine time zone.

use chrono::{DateTime, NaiveDate, TimeZone, Utc};

/// The calendar date of `ts` in `tz` (conversion per timestamp).
pub fn local_date<Tz: TimeZone>(ts: DateTime<Utc>, tz: &Tz) -> NaiveDate {
    ts.with_timezone(tz).date_naive()
}

/// The system-local calendar date of `ts` (production path).
pub fn system_date(ts: DateTime<Utc>) -> NaiveDate {
    local_date(ts, &chrono::Local)
}

/// The system-local today for the instant `now`.
pub fn system_today(now: DateTime<Utc>) -> NaiveDate {
    system_date(now)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::FixedOffset;

    fn utc(y: i32, m: u32, d: u32, h: u32, min: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(y, m, d, h, min, 0)
            .single()
            .expect("valid utc")
    }

    fn date(y: i32, m: u32, d: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, d).expect("valid date")
    }

    #[test]
    fn late_utc_evening_lands_on_next_local_day_for_positive_offsets() {
        let ts = utc(2026, 9, 10, 23, 30);
        let plus_two = FixedOffset::east_opt(2 * 3600).unwrap();
        let minus_five = FixedOffset::east_opt(-5 * 3600).unwrap();
        let zero = FixedOffset::east_opt(0).unwrap();
        assert_eq!(local_date(ts, &plus_two), date(2026, 9, 11));
        assert_eq!(local_date(ts, &zero), date(2026, 9, 10));
        assert_eq!(local_date(ts, &minus_five), date(2026, 9, 10));
    }

    #[test]
    fn per_timestamp_offsets_follow_each_instant() {
        // DST-adjacent pair: pre-switch play under +01:00 and the next day's
        // play under +02:00 both cross local midnight.
        let a = utc(2026, 3, 28, 23, 30);
        let b = utc(2026, 3, 29, 22, 30);
        let cet = FixedOffset::east_opt(3600).unwrap();
        let cest = FixedOffset::east_opt(2 * 3600).unwrap();
        assert_eq!(local_date(a, &cet), date(2026, 3, 29));
        assert_eq!(local_date(b, &cest), date(2026, 3, 30));
    }
}
