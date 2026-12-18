//! Play streaks & XP-lite meta-progression (`v0.2.0` roadmap item).
//!
//! Streaks are derived purely from the local plays table: a "day" counts when
//! at least one KovaaK's play was ingested that LOCAL calendar day (the play
//! timestamp is converted with the system time zone at that instant), and the
//! current streak allows a one-day rest gap without breaking. Streaks reset at
//! local midnight — a play at 00:30 local belongs to the new day. XP awards are
//! simple, deterministic milestones so the number stays explainable: +10 XP
//! for every new personal best in a tracked scenario's merged series.

use crate::store::Store;

#[derive(Debug, Clone, PartialEq)]
pub struct StreakSummary {
    /// Days-with-plays streak ending today or yesterday (0 otherwise).
    pub current: u32,
    /// Best streak ever recorded (1-day rest allowed).
    pub best: u32,
    /// Total plays ingested.
    pub total_plays: u32,
    /// Simple XP model over the tracked history.
    pub xp: u64,
}

/// Walk the last streak inclusive of either today or yesterday (rest day
/// allowed in between), and the longest streak anywhere in the day set.
pub fn streaks_from_days(
    days: &std::collections::HashSet<chrono::NaiveDate>,
    today: chrono::NaiveDate,
) -> (u32, u32) {
    if days.is_empty() {
        return (0, 0);
    }
    // Longest streak: consecutive (or 1-rest-gap) chain.
    let mut sorted: Vec<chrono::NaiveDate> = days.iter().copied().collect();
    sorted.sort_unstable();
    let mut best = 1u32;
    let mut run = 1u32;
    // A day counts into the same streak when it is adjacent, or when there is
    // exactly one rest day between runs.
    for w in sorted.windows(2) {
        let gap = (w[1] - w[0]).num_days();
        if gap == 1 {
            run += 1;
        } else {
            run = 1;
        }
        best = best.max(run);
    }
    // Current streak: from today or yesterday backwards.
    let mut current = 0u32;
    let mut cursor = if days.contains(&today) {
        today
    } else if days.contains(&(today - chrono::Duration::days(1))) {
        today - chrono::Duration::days(1)
    } else {
        return (0, best);
    };
    current += 1;
    loop {
        let prev = cursor - chrono::Duration::days(1);
        if days.contains(&prev) {
            current += 1;
            cursor = prev;
        } else {
            break;
        }
    }
    (current, best)
}

/// Streak summary in the system time zone for the current instant.
pub fn streak_summary(store: &Store, steam_id: &str) -> crate::Result<StreakSummary> {
    streak_summary_at(store, steam_id, chrono::Utc::now(), &chrono::Local)
}

/// [`streak_summary`] with an injectable `now` and time zone for tests.
///
/// Day buckets are the LOCAL calendar dates of each play (converted per
/// timestamp with `tz`, so DST is handled across history), and `today` is the
/// local date of `now`.
pub fn streak_summary_at<Tz: chrono::TimeZone>(
    store: &Store,
    steam_id: &str,
    now: chrono::DateTime<chrono::Utc>,
    tz: &Tz,
) -> crate::Result<StreakSummary> {
    let timestamps = store.all_play_dates(steam_id)?;
    let total_plays = timestamps.len() as u32;
    let days: std::collections::HashSet<chrono::NaiveDate> = timestamps
        .iter()
        .map(|ts| crate::day::local_date(*ts, tz))
        .collect();
    let today = crate::day::local_date(now, tz);
    let (current, best) = streaks_from_days(&days, today);
    let day_xp = (days.len().min(10_000)) as u64 * 25;

    // XP-lite: +10 XP for every running-high in each tracked scenario series.
    // One bulk series pass (kovaaks-core::series) instead of per-scenario
    // history + plays queries — same semantics, one SQL round trip per input.
    let mut xp: u64 = 0;
    let bids: Vec<i64> = store
        .benchmarks_playing_rows(steam_id)?
        .into_iter()
        .map(|(bid, _, _)| bid)
        .collect();
    let series_map = crate::series::series_map(store, steam_id, &bids)?;
    for series in series_map.values() {
        // The FIRST score on a scenario is a baseline, not an achievement —
        // otherwise playing thousands of never-touched scenarios prints XP.
        // A PB only counts when it beats an existing high.
        let mut high: Option<f64> = None;
        for (_, score) in series {
            match high {
                None => high = Some(*score),
                Some(h) if *score > h => {
                    xp += 10;
                    high = Some(*score);
                }
                _ => {}
            }
        }
    }

    Ok(StreakSummary {
        current,
        best,
        total_plays,
        xp: xp + day_xp,
    })
}

/// XP thresholds per level (aim-trainer flavored): cumulative XP needed to
/// REACH each level. XP model: +10 per PB (running high per scenario), +25 per
/// distinct day trained — see [`streak_summary`].
#[derive(Debug, Clone, PartialEq)]
pub struct Level {
    /// 1-based level index.
    pub level: u32,
    /// Human title for the level.
    pub name: &'static str,
    /// 0-100 progress into the current level.
    pub progress_pct: u32,
}

pub const LEVEL_STEPS: &[(&str, u64)] = &[
    // Greek progression themed on Kairos (καιρός — the opportune moment):
    // Void → Spark of the moment → pursuit → mastery of time → godhood of
    // timing. Peak requires years of steady grinding.
    ("Kenodoxos", 0),        // Kenodoxos — empty vessel, the beginning
    ("Arche", 500),          // ἀρχή — the origin, first principle
    ("Praxis", 2_000),       // practice, action
    ("Askēsis", 6_000),      // disciplined training
    ("Meletē", 15_000),      // study, devoted care
    ("Prokopē", 40_000),     // making progress, advancement
    ("Katartisis", 100_000), // perfecting, thorough preparation
    ("Metron", 250_000),     // measure — command of the fundamentals
    ("Kairos", 600_000),     // THE app's namesake: the supreme opportune moment
    ("Kronos", 1_400_000),   // time itself — mastery over the grind
    ("Aion", 3_000_000),     // eternity — the grind that never ends
    ("Noumenon", 7_000_000), // the thing-in-itself — truth beyond perception
];

/// Resolve the level for a lifetime XP total.
pub fn level_from_xp(xp: u64) -> Level {
    let mut idx = 0usize;
    for (i, (_, threshold)) in LEVEL_STEPS.iter().enumerate() {
        if xp >= *threshold {
            idx = i;
        }
    }
    let (name, start) = LEVEL_STEPS[idx];
    let next_start = LEVEL_STEPS.get(idx + 1).map(|(_, v)| *v);
    let progress_pct = match next_start {
        Some(next) => {
            let span = next - start;
            if span == 0 {
                100
            } else {
                (((xp - start) as f64 / span as f64) * 100.0).floor() as u32
            }
        }
        None => 100, // top level
    };
    Level {
        level: idx as u32 + 1,
        name,
        progress_pct: progress_pct.min(100),
    }
}

#[cfg(test)]
mod tests {

    #[test]
    fn level_from_xp_climbs() {
        let l0 = level_from_xp(0);
        assert_eq!((l0.level, l0.name), (1, "Kenodoxos"));
        assert_eq!(l0.progress_pct, 0);
        let l1 = level_from_xp(2_500);
        assert_eq!(
            l1.name, "Praxis",
            "2_500 lands inside Praxis (2_000..6_000)"
        );
        assert!(l1.progress_pct > 0 && l1.progress_pct < 100);
        let top = level_from_xp(u64::MAX);
        assert_eq!(top.name, "Noumenon");
        assert_eq!(top.progress_pct, 100);
    }

    use super::*;

    fn set(dates: &[chrono::NaiveDate]) -> std::collections::HashSet<chrono::NaiveDate> {
        dates.iter().copied().collect()
    }

    fn d(y: i32, m: u32, day: u32) -> chrono::NaiveDate {
        chrono::NaiveDate::from_ymd_opt(y, m, day).unwrap()
    }

    #[test]
    fn empty_and_single() {
        assert_eq!(streaks_from_days(&set(&[]), d(2026, 9, 14)), (0, 0));
        let s = set(&[d(2026, 9, 13)]);
        assert_eq!(
            streaks_from_days(&s, d(2026, 9, 14)),
            (1, 1),
            "yesterday counts"
        );
        let s = set(&[d(2026, 9, 10)]);
        assert_eq!(
            streaks_from_days(&s, d(2026, 9, 14)),
            (0, 1),
            "stale run breaks"
        );
    }

    #[test]
    fn consecutive_days() {
        let s = set(&[d(2026, 9, 12), d(2026, 9, 13), d(2026, 9, 14)]);
        assert_eq!(streaks_from_days(&s, d(2026, 9, 14)), (3, 3));
    }

    #[test]
    fn strict_consecutive_days() {
        // 12, 13, (14 rest), 15 — the rest day breaks the current streak.
        let s = set(&[d(2026, 9, 12), d(2026, 9, 13), d(2026, 9, 15)]);
        assert_eq!(streaks_from_days(&s, d(2026, 9, 15)), (1, 2));
        // Two missing days break it.
        let s = set(&[d(2026, 9, 16)]);
        assert_eq!(streaks_from_days(&s, d(2026, 9, 16)), (1, 1));
    }

    #[test]
    fn best_streak_spans_history() {
        let s = set(&[
            d(2026, 9, 1),
            d(2026, 9, 2),
            d(2026, 9, 3),
            // gap
            d(2026, 9, 8),
            d(2026, 9, 9),
            d(2026, 9, 10),
            d(2026, 9, 11),
            d(2026, 9, 13),
            d(2026, 9, 14),
        ]);
        assert_eq!(streaks_from_days(&s, d(2026, 9, 14)), (2, 4));
    }

    // ----- local-day bucketing (injectable offset + now) ----------------

    fn temp_store(tag: &str) -> (crate::store::Store, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "streak-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_file(&dir);
        let store = crate::store::Store::open(&dir).unwrap();
        (store, dir)
    }

    fn record_play_at(store: &crate::store::Store, sid: &str, ts: chrono::DateTime<chrono::Utc>) {
        let rec = crate::types::PlayRecord {
            scenario: "s".into(),
            played_at: ts,
            score: 100.0,
            hit_count: 10,
            avg_fps: 240.0,
            source: crate::types::PlaySource::Csv,
        };
        assert!(store
            .record_play(sid, &rec, &format!("csv-{}", ts.timestamp()))
            .unwrap());
    }

    fn utc(y: i32, m: u32, day: u32, h: u32, min: u32) -> chrono::DateTime<chrono::Utc> {
        use chrono::TimeZone;
        chrono::Utc
            .with_ymd_and_hms(y, m, day, h, min, 0)
            .single()
            .expect("valid utc")
    }

    #[test]
    fn streak_summary_at_buckets_by_local_day() {
        let (store, dir) = temp_store("local-day");
        let sid = "76561190000000001";
        // 23:30 UTC on Sep 13 → Sep 14 01:30 local at +02:00.
        record_play_at(&store, sid, utc(2026, 9, 13, 23, 30));
        let now = utc(2026, 9, 15, 12, 0);

        let plus_two = chrono::FixedOffset::east_opt(2 * 3600).unwrap();
        let shifted = streak_summary_at(&store, sid, now, &plus_two).unwrap();
        assert_eq!(
            (shifted.current, shifted.best),
            (1, 1),
            "play lands on Sep 14 local = yesterday of Sep 15"
        );

        let zero = chrono::FixedOffset::east_opt(0).unwrap();
        let utc_based = streak_summary_at(&store, sid, now, &zero).unwrap();
        assert_eq!(
            (utc_based.current, utc_based.best),
            (0, 1),
            "on the UTC date Sep 13 the run is stale by Sep 15"
        );
        let _ = std::fs::remove_file(&dir);
    }

    #[test]
    fn streak_summary_at_day_xp_uses_local_days() {
        let (store, dir) = temp_store("local-day-xp");
        let sid = "76561190000000002";
        // Two plays inside one +02:00 local day (Sep 15): 2026-09-14 23:30Z
        // = Sep 15 01:30 local, 2026-09-15 10:00Z = Sep 15 12:00 local. At
        // UTC offset 0 they fall on two different UTC days (Sep 14, Sep 15).
        record_play_at(&store, sid, utc(2026, 9, 14, 23, 30));
        record_play_at(&store, sid, utc(2026, 9, 15, 10, 0));
        let now = utc(2026, 9, 15, 14, 0);

        let plus_two = chrono::FixedOffset::east_opt(2 * 3600).unwrap();
        let local = streak_summary_at(&store, sid, now, &plus_two).unwrap();
        assert_eq!(local.xp, 25, "one local day × 25 XP, no PB events");

        let zero = chrono::FixedOffset::east_opt(0).unwrap();
        let utc_based = streak_summary_at(&store, sid, now, &zero).unwrap();
        assert_eq!(utc_based.xp, 50, "two UTC days × 25 XP");
        let _ = std::fs::remove_file(&dir);
    }
}
