//! Weekly report (`v0.2.0` roadmap item): a week-at-a-glance summary derived
//! purely from local data — plays, personal bests, top scenario improvements
//! (this week vs the week before, trend arrows), and benchmark rank changes.

use crate::metrics;
use crate::store::Store;

/// One scenario improvement row in the report.
#[derive(Debug, Clone, PartialEq)]
pub struct ImprovementRow {
    pub scenario: String,
    pub benchmark_id: i64,
    /// avg(last 7d) − avg(previous 7d), display units.
    pub delta: f64,
    /// direction: +1 improving, −1 regressing, 0 flat.
    pub trend: i8,
    /// New personal best landed inside the report week.
    pub pb_this_week: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct WeeklyReport {
    /// UTC week start (the trailing-7-day instant window).
    pub since: chrono::DateTime<chrono::Utc>,
    /// Number of days (of the 7) with at least one play.
    pub days_played: u32,
    /// Plays inside the week.
    pub plays: u32,
    /// Distinct scenarios touched inside the week.
    pub scenarios_played: u32,
    /// Personal-best events (new highs) inside the week.
    pub pb_events: u32,
    /// Estimated alive-time ("scored time") across the week, in seconds.
    pub scored_seconds: f64,
    /// Max play-streak from streaks module (current streak at report time).
    pub current_streak: u32,
    pub xp: u64,
    /// Lifetime level derived from xp (1-based index + progress 0-100).
    pub level_name: String,
    pub level: u32,
    pub level_progress_pct: u32,
    /// Full 12-step Greek ladder (name, cumulative XP threshold) for the frieze.
    pub level_steps: Vec<(String, u64)>,
    /// Plays per local calendar day, trailing 7 days, oldest → newest (torch
    /// strip).
    pub plays_per_day: [u32; 7],
    /// Top 5 improvements by delta (improving then regressing rows).
    pub improvements: Vec<ImprovementRow>,
    /// Benchmark rank changes inside the week: (benchmark_id, benchmark,
    /// from → to tiers).
    pub rank_changes: Vec<(i64, String, String, String)>,
}

/// Aggregate the trailing-7-day report in the system local zone. `now` is
/// injectable for tests.
///
/// The window bound (`since`) is a UTC instant; day-derived values
/// (`days_played`, `plays_per_day`, the streak) bucket by the player's local
/// calendar day, converted per timestamp so DST is handled.
pub fn weekly_report(
    store: &Store,
    steam_id: &str,
    now: chrono::DateTime<chrono::Utc>,
) -> crate::Result<WeeklyReport> {
    weekly_report_at(store, steam_id, now, &chrono::Local)
}

/// [`weekly_report`] with an injectable time zone for deterministic tests.
pub fn weekly_report_at<Tz: chrono::TimeZone>(
    store: &Store,
    steam_id: &str,
    now: chrono::DateTime<chrono::Utc>,
    tz: &Tz,
) -> crate::Result<WeeklyReport> {
    let since = now - chrono::Duration::days(7);

    // Plays inside the week (from the plays table, all scenarios). The
    // instant filter stays UTC; day buckets below are local calendar days.
    let all_plays = store.all_play_dates(steam_id)?;
    let week_plays: Vec<chrono::DateTime<chrono::Utc>> = all_plays
        .iter()
        .filter(|ts| **ts >= since)
        .copied()
        .collect();
    let days: std::collections::HashSet<chrono::NaiveDate> = week_plays
        .iter()
        .map(|ts| crate::day::local_date(*ts, tz))
        .collect();
    let days_played = days.len() as u32;
    // Distinct scenarios: approximate via plays scenarios this week.
    let scenarios_played: u32 = store.plays_scenarios(steam_id)?.len() as u32;

    // Improvements + PB events share ONE series pass per (benchmark, scenario).
    // Bulk loads: every play (854 rows) arrives in ONE query; per-bid history
    // is loaded once and reused for the series + the rank-change pass below.
    // Improvements + PB events share ONE bulk series pass over every
    // benchmark snapshotted in the reporting week (or earlier — prev-week
    // pairs still need a current series). The merged-series semantics live
    // in kovaaks-core::series (the single dedup owner).
    let bids: Vec<i64> = store.snapshot_benchmark_ids(steam_id, since)?;
    let mut rows: Vec<ImprovementRow> = Vec::new();
    let mut pb_events: u32 = 0;
    let series_map = crate::series::series_map(store, steam_id, &bids)?;
    let mut histories: std::collections::HashMap<i64, Vec<crate::store::StoredSnapshot>> =
        Default::default();
    for bid in bids.clone() {
        let history = store.history(steam_id, bid)?;
        let Some(latest) = history.last() else {
            continue;
        };
        histories.insert(bid, history.clone());
        let mut seen: std::collections::HashSet<String> = Default::default();
        for row in &latest.scenarios {
            if !seen.insert(row.scenario.clone()) {
                continue;
            }
            let Some(series) = series_map.get(&(bid, row.scenario.clone())) else {
                continue;
            };
            let week = metrics::compute_window(series, now, chrono::Duration::days(7));
            let prev = metrics::compute_window(
                series,
                now - chrono::Duration::days(7),
                chrono::Duration::days(7),
            );
            if week.samples == 0 {
                continue;
            }
            let delta = week.avg_score - prev.avg_score;
            if delta.abs() < 0.01 {
                continue;
            }
            // PB inside the week: best of series > best before the week start.
            // Count PB events for the whole scenario here (not only when the
            // delta row qualifies) — the old separate loop recomputed every series.
            let pre_best = series
                .iter()
                .filter(|(ts, _)| *ts < since)
                .map(|(_, s)| *s)
                .fold(0.0_f64, f64::max);
            let mut inweek_pb = false;
            for (ts, s) in series.iter() {
                if *ts >= since && *s > pre_best && *s > 0.0 {
                    inweek_pb = true;
                    break;
                }
            }
            if inweek_pb {
                pb_events += 1;
            }
            rows.push(ImprovementRow {
                scenario: row.scenario.clone(),
                benchmark_id: bid,
                delta,
                trend: if delta > 0.0 {
                    1
                } else if delta < 0.0 {
                    -1
                } else {
                    0
                },
                pb_this_week: inweek_pb,
            });
        }
    }
    // Fold same-name rows (a scenario can appear under several categories).
    let mut deduped: Vec<ImprovementRow> = Vec::new();
    let mut seen_names: std::collections::HashSet<String> = Default::default();
    for r in rows {
        if seen_names.insert(r.scenario.clone()) {
            deduped.push(r);
        }
    }
    rows = deduped;
    rows.sort_by(|a, b| b.delta.total_cmp(&a.delta));
    // Keep improving first, then regression rows.
    let improving: Vec<ImprovementRow> = rows
        .iter()
        .filter(|r| r.delta > 0.0)
        .take(5)
        .cloned()
        .collect();
    let regressing: Vec<ImprovementRow> = rows
        .iter()
        .filter(|r| r.delta < 0.0)
        .take(5)
        .cloned()
        .collect();
    rows = improving;
    rows.extend(regressing);

    // Rank changes: diff consecutive snapshots inside the week window
    // (histories reused from the fused pass — no re-query). Ranks come from
    // the engine, never the stored `overall_rank` column.
    let registry = crate::registry::Registry;
    let mut rank_changes: Vec<(i64, String, String, String)> = Vec::new();
    for bid in bids.clone() {
        let Some(history) = histories.get(&bid) else {
            continue;
        };
        // iterate by reference — cloning stored snapshots (with all their
        // scenario rows) here was the multi-second hotspot
        // consecutive snapshot rank transitions inside the window
        let mut prevs: Vec<&crate::store::StoredSnapshot> =
            history.iter().filter(|s| s.captured_at >= since).collect();
        if !history.is_empty() && history.first().unwrap().captured_at < since {
            // include the boundary snapshot as the "from" base
            let boundary = history
                .iter()
                .rev()
                .find(|s| s.captured_at < since)
                .unwrap();
            prevs.insert(0, boundary);
        }
        prevs = trim(prevs);
        for w in prevs.windows(2) {
            let (Some((from_rank, from_name)), Some((to_rank, to_name))) = (
                crate::rankdiff::engine_rank_for_snapshot(&registry, w[0]),
                crate::rankdiff::engine_rank_for_snapshot(&registry, w[1]),
            ) else {
                continue; // not engine-computable — skip silently
            };
            if from_rank != to_rank && w[1].captured_at >= since {
                let name = registry
                    .by_id(bid as u64)
                    .map(|(b, _)| b.name.clone())
                    .unwrap_or_else(|| format!("benchmark {bid}"));
                rank_changes.push((bid, name, from_name, to_name));
            }
        }
    }

    let streak = crate::streaks::streak_summary_at(store, steam_id, now, tz).unwrap_or(
        crate::streaks::StreakSummary {
            current: 0,
            best: 0,
            total_plays: 0,
            xp: 0,
        },
    );
    let level = crate::streaks::level_from_xp(streak.xp);
    Ok(WeeklyReport {
        since,
        days_played,
        plays: week_plays.len() as u32,
        scenarios_played,
        pb_events,
        current_streak: streak.current,
        xp: streak.xp,
        level_name: level.name.to_string(),
        level: level.level,
        level_progress_pct: level.progress_pct,
        level_steps: crate::streaks::LEVEL_STEPS
            .iter()
            .map(|(n, xp)| (n.to_string(), *xp))
            .collect(),
        plays_per_day: {
            let mut counts = [0u32; 7];
            // Slot 0 anchors on the local date of the window start (`since`).
            // Clamp both ends so DST-offset shifts near midnight can never
            // index outside 0..=6.
            let since_day = crate::day::local_date(since, tz);
            for ts in &week_plays {
                let day = (crate::day::local_date(*ts, tz) - since_day)
                    .num_days()
                    .clamp(0, 6) as usize;
                counts[day] += 1;
            }
            counts
        },
        scored_seconds: store.scored_seconds_since(steam_id, since)?,
        improvements: rows.clone(),
        rank_changes,
    })
}

/// Dense day-by-day play counts for the trailing `days`-day calendar window
/// in the system local zone, oldest first and ending today (local date).
///
/// Missing days are zero-filled here, in the backend, so the wire payload is a
/// gap-free array the heatmap can lay out without client-side hole patching.
pub fn plays_calendar(
    store: &Store,
    steam_id: &str,
    days: u32,
) -> crate::Result<Vec<(chrono::NaiveDate, u32)>> {
    let today = crate::day::system_today(chrono::Utc::now());
    plays_calendar_at(store, steam_id, days, today)
}

/// [`plays_calendar`] with an injectable `today` for tests; buckets with the
/// system local zone.
pub fn plays_calendar_at(
    store: &Store,
    steam_id: &str,
    days: u32,
    today: chrono::NaiveDate,
) -> crate::Result<Vec<(chrono::NaiveDate, u32)>> {
    plays_calendar_in(store, steam_id, days, today, &chrono::Local)
}

/// [`plays_calendar_at`] with an injectable time zone for deterministic tests.
///
/// Reads raw UTC play timestamps (one query) and buckets them by local
/// calendar day per timestamp. The UTC pre-filter is one day wider than the
/// local window start so any real time zone offset (±14h, DST) is covered;
/// the local-date range check does the exact windowing.
pub fn plays_calendar_in<Tz: chrono::TimeZone>(
    store: &Store,
    steam_id: &str,
    days: u32,
    today: chrono::NaiveDate,
    tz: &Tz,
) -> crate::Result<Vec<(chrono::NaiveDate, u32)>> {
    let days = days.max(1);
    let start = today - chrono::Duration::days(days as i64 - 1);
    let utc_floor = start
        .and_hms_opt(0, 0, 0)
        .expect("midnight is always valid")
        .and_utc()
        - chrono::Duration::days(1);
    let mut counts: std::collections::HashMap<chrono::NaiveDate, u32> =
        std::collections::HashMap::new();
    for ts in store.all_play_dates(steam_id)? {
        if ts < utc_floor {
            continue;
        }
        let day = crate::day::local_date(ts, tz);
        if day >= start && day <= today {
            *counts.entry(day).or_insert(0) += 1;
        }
    }
    Ok((0..days)
        .map(|i| {
            let date = start + chrono::Duration::days(i as i64);
            (date, counts.get(&date).copied().unwrap_or(0))
        })
        .collect())
}

/// Drop duplicate consecutive entries after the boundary insert.
fn trim(list: Vec<&crate::store::StoredSnapshot>) -> Vec<&crate::store::StoredSnapshot> {
    let mut out: Vec<&crate::store::StoredSnapshot> = Vec::new();
    let mut last_id: Option<i64> = None;
    for s in list {
        if Some(s.id) != last_id {
            last_id = Some(s.id);
            out.push(s);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    /// streaks helper semantic check via weekly: streak fields flow through.
    #[test]
    fn streak_parity_segment_sets_values() {
        // parity check: streaks_from_days strict semantics
        let days: std::collections::HashSet<chrono::NaiveDate> = [
            chrono::NaiveDate::from_ymd_opt(2026, 9, 13).unwrap(),
            chrono::NaiveDate::from_ymd_opt(2026, 9, 14).unwrap(),
        ]
        .into_iter()
        .collect();
        let today = chrono::NaiveDate::from_ymd_opt(2026, 9, 14).unwrap();
        assert_eq!(crate::streaks::streaks_from_days(&days, today), (2, 2));
    }
}
#[cfg(test)]
mod week_tests {
    use super::*;
    use crate::types::{BenchmarkProgress, CategoryProgress};
    use chrono::TimeZone;

    fn prog(_bid: i64, scenario: &str, score: i64, rank: i64) -> BenchmarkProgress {
        BenchmarkProgress {
            benchmark_progress: score as f64,
            overall_rank: rank as u32,
            categories: vec![(
                "Clicking".to_string(),
                CategoryProgress {
                    benchmark_progress: 0.0,
                    category_rank: 0,
                    rank_maxes: Vec::new(),
                    scenarios: vec![(
                        scenario.to_string(),
                        crate::types::ScenarioEntry {
                            score: score as f64,
                            leaderboard_rank: 0,
                            scenario_rank: 0,
                            rank_maxes: vec![100.0, 200.0, 300.0],
                            leaderboard_id: 0,
                        },
                    )],
                },
            )],
        }
    }

    #[test]
    fn plays_calendar_pads_missing_days_and_ends_today() {
        let dir = std::env::temp_dir().join(format!(
            "calendar-pad-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_file(&dir);
        let store = crate::store::Store::open(&dir).unwrap();
        let sid = "76561190000000001";
        let today = chrono::NaiveDate::from_ymd_opt(2026, 9, 14).unwrap();
        let rec = |at: chrono::DateTime<chrono::Utc>| crate::types::PlayRecord {
            scenario: "s".into(),
            played_at: at,
            score: 100.0,
            hit_count: 10,
            avg_fps: 240.0,
            source: crate::types::PlaySource::Csv,
        };
        let at = |day: u32, hour: u32| {
            chrono::TimeZone::with_ymd_and_hms(&chrono::Utc, 2026, 9, day, hour, 0, 0)
                .single()
                .expect("valid date")
        };
        // Window is Sep 8..Sep 14. Plays on Sep 10 (twice) and Sep 13; the
        // rest must still reach the caller as explicit zeroes.
        for (day, hour, csv) in [(10, 1, "c10a"), (10, 2, "c10b"), (13, 9, "c13")] {
            assert!(store.record_play(sid, &rec(at(day, hour)), csv).unwrap());
        }

        let days = plays_calendar_in(
            &store,
            sid,
            7,
            today,
            &chrono::FixedOffset::east_opt(0).unwrap(),
        )
        .unwrap();
        let dates: Vec<chrono::NaiveDate> = days.iter().map(|(d, _)| *d).collect();
        assert_eq!(
            dates,
            (8..=14)
                .map(|d| chrono::NaiveDate::from_ymd_opt(2026, 9, d).unwrap())
                .collect::<Vec<_>>(),
            "seven dense days, oldest first, today last"
        );
        assert_eq!(
            days.iter().map(|(_, n)| *n).collect::<Vec<_>>(),
            vec![0, 0, 2, 0, 0, 1, 0],
            "gap days are zero-filled"
        );
        let _ = std::fs::remove_file(&dir);
    }

    fn temp_week_store(tag: &str) -> (crate::store::Store, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "weekly-{tag}-{}-{}",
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

    fn utc(y: i32, m: u32, day: u32, h: u32, min: u32) -> chrono::DateTime<chrono::Utc> {
        chrono::Utc
            .with_ymd_and_hms(y, m, day, h, min, 0)
            .single()
            .expect("valid utc")
    }

    fn play_at(
        store: &crate::store::Store,
        sid: &str,
        ts: chrono::DateTime<chrono::Utc>,
        score: f64,
    ) {
        let rec = crate::types::PlayRecord {
            scenario: "s".into(),
            played_at: ts,
            score,
            hit_count: 10,
            avg_fps: 240.0,
            source: crate::types::PlaySource::Csv,
        };
        assert!(store
            .record_play(sid, &rec, &format!("csv-{}", ts.timestamp()))
            .unwrap());
    }

    fn offset(hours: i32) -> chrono::FixedOffset {
        chrono::FixedOffset::east_opt(hours * 3600).expect("valid offset")
    }

    fn date(y: i32, m: u32, d: u32) -> chrono::NaiveDate {
        chrono::NaiveDate::from_ymd_opt(y, m, d).unwrap()
    }

    #[test]
    fn plays_calendar_buckets_play_at_23_30_utc_on_next_local_day() {
        let (store, dir) = temp_week_store("calendar-local");
        let sid = "76561190000000001";
        // 23:30 UTC on Sep 10 → 01:30 Sep 11 at +02:00.
        play_at(&store, sid, utc(2026, 9, 10, 23, 30), 100.0);
        let today = date(2026, 9, 14); // window Sep 8..=14

        let plus_two: Vec<u32> = plays_calendar_in(&store, sid, 7, today, &offset(2))
            .unwrap()
            .into_iter()
            .map(|(_, n)| n)
            .collect();
        assert_eq!(
            plus_two,
            vec![0, 0, 0, 1, 0, 0, 0],
            "+02:00 moves the play onto Sep 11"
        );

        let zero: Vec<u32> = plays_calendar_in(&store, sid, 7, today, &offset(0))
            .unwrap()
            .into_iter()
            .map(|(_, n)| n)
            .collect();
        assert_eq!(
            zero,
            vec![0, 0, 1, 0, 0, 0, 0],
            "UTC offset 0 keeps the play on Sep 10"
        );

        let minus_five: Vec<u32> = plays_calendar_in(&store, sid, 7, today, &offset(-5))
            .unwrap()
            .into_iter()
            .map(|(_, n)| n)
            .collect();
        assert_eq!(
            minus_five,
            vec![0, 0, 1, 0, 0, 0, 0],
            "-05:00 keeps 23:30 UTC on Sep 10 local"
        );

        // The window is local-day based: a window ending Sep 10 includes the
        // UTC day but excludes the +02:00 local day Sep 11.
        let short: Vec<u32> = plays_calendar_in(&store, sid, 7, date(2026, 9, 10), &offset(2))
            .unwrap()
            .into_iter()
            .map(|(_, n)| n)
            .collect();
        assert_eq!(short, vec![0; 7], "Sep 11 local is outside the window");
        let _ = std::fs::remove_file(&dir);
    }

    #[test]
    fn weekly_report_at_buckets_days_played_and_per_day_locally() {
        let (store, dir) = temp_week_store("weekly-local");
        let sid = "76561190000000003";
        // Same UTC day (Sep 10): 21:00Z and 23:30Z. At +02:00 the second play
        // is already Sep 11 local; at 0 and -05:00 both stay on Sep 10.
        play_at(&store, sid, utc(2026, 9, 10, 21, 0), 100.0);
        play_at(&store, sid, utc(2026, 9, 10, 23, 30), 100.0);
        let now = utc(2026, 9, 14, 12, 0); // since = Sep 7 12:00Z

        let plus_two = weekly_report_at(&store, sid, now, &offset(2)).unwrap();
        assert_eq!(plus_two.plays, 2);
        assert_eq!(
            plus_two.days_played, 2,
            "Sep 10 23:00 and Sep 11 01:30 local are two days"
        );
        assert_eq!(
            plus_two.plays_per_day,
            [0, 0, 0, 1, 1, 0, 0],
            "slots anchor on local Sep 7: Sep 10 → 3, Sep 11 → 4"
        );

        let zero = weekly_report_at(&store, sid, now, &offset(0)).unwrap();
        assert_eq!(zero.plays, 2);
        assert_eq!(zero.days_played, 1);
        assert_eq!(
            zero.plays_per_day,
            [0, 0, 0, 2, 0, 0, 0],
            "UTC offset 0 reproduces the prior all-on-Sep-10 buckets"
        );

        let minus_five = weekly_report_at(&store, sid, now, &offset(-5)).unwrap();
        assert_eq!(minus_five.days_played, 1);
        assert_eq!(minus_five.plays_per_day, [0, 0, 0, 2, 0, 0, 0]);
        let _ = std::fs::remove_file(&dir);
    }

    #[test]
    fn weekly_plays_per_day_index_is_clamped_at_window_edges() {
        let (store, dir) = temp_week_store("weekly-edges");
        let sid = "76561190000000004";
        // now = Sep 14 00:30Z, since = Sep 7 00:30Z. Plays exactly at the
        // window start and at `now`, plus one just before the window.
        play_at(&store, sid, utc(2026, 9, 7, 0, 29), 100.0); // excluded
        play_at(&store, sid, utc(2026, 9, 7, 0, 30), 100.0); // boundary in
        play_at(&store, sid, utc(2026, 9, 14, 0, 30), 100.0); // `now` in
        let now = utc(2026, 9, 14, 0, 30);

        for hours in [14, 0, -12] {
            let rep = weekly_report_at(&store, sid, now, &offset(hours)).unwrap();
            assert_eq!(
                rep.plays, 2,
                "offset {hours}: instant filter excludes the early play"
            );
            let total: u32 = rep.plays_per_day.iter().sum();
            assert_eq!(
                total, 2,
                "offset {hours}: every in-window play lands in a slot"
            );
            assert!(
                rep.plays_per_day[0] >= 1 && rep.plays_per_day[6] >= 1,
                "offset {hours}: boundary plays clamp into slots 0 and 6: {:?}",
                rep.plays_per_day
            );
        }
        let _ = std::fs::remove_file(&dir);
    }

    #[test]
    fn dst_adjacent_pair_buckets_with_each_instant_offset() {
        let a = utc(2026, 3, 28, 23, 30); // +01:00 → Mar 29 00:30
        let b = utc(2026, 3, 29, 22, 30); // +02:00 → Mar 30 00:30
        assert_eq!(crate::day::local_date(a, &offset(1)), date(2026, 3, 29));
        assert_eq!(crate::day::local_date(b, &offset(2)), date(2026, 3, 30));
        // Same pair through the calendar: each timestamp converts with its
        // own DST offset, so both land on the day after their UTC date.
        let (store, dir) = temp_week_store("weekly-dst");
        let sid_a = "76561190000000005";
        let sid_b = "76561190000000006";
        play_at(&store, sid_a, a, 100.0);
        play_at(&store, sid_b, b, 100.0);
        let days_a: Vec<u32> = plays_calendar_in(&store, sid_a, 3, date(2026, 3, 29), &offset(1))
            .unwrap()
            .into_iter()
            .map(|(_, n)| n)
            .collect();
        assert_eq!(days_a, vec![0, 0, 1], "a lands on Mar 29 with +01:00");
        let days_b: Vec<u32> = plays_calendar_in(&store, sid_b, 3, date(2026, 3, 30), &offset(2))
            .unwrap()
            .into_iter()
            .map(|(_, n)| n)
            .collect();
        assert_eq!(days_b, vec![0, 0, 1], "b lands on Mar 30 with +02:00");
        let _ = std::fs::remove_file(&dir);
    }

    /// Weekly rank changes come from the engine, not the stored column.
    #[test]
    fn weekly_report_counts_plays_ranks() {
        let dir = std::env::temp_dir().join(format!("weekly-{}", std::process::id()));
        let _ = std::fs::remove_file(&dir);
        let store = crate::store::Store::open(&dir).unwrap();
        let now = chrono::Utc::now();
        // 644 (`mh`, Easy ladder [100,200,300,400]): score 100 → engine rank
        // 1 (Copper), 250 → engine rank 2 (Bronze). Stored columns 2 → 3 lie;
        // mapping the stored indices would name Bronze → Iron.
        store
            .record_snapshot(
                "76561190000000001",
                644,
                &prog(0, "s", 100, 2),
                now - chrono::Duration::days(3),
            )
            .unwrap();
        store
            .record_snapshot("76561190000000001", 644, &prog(0, "s", 250, 3), now)
            .unwrap();
        // local plays this week
        let rec = crate::types::PlayRecord {
            scenario: "s".into(),
            played_at: now - chrono::Duration::days(1),
            score: 210.0,
            hit_count: 10,
            avg_fps: 240.0,
            source: crate::types::PlaySource::Csv,
        };
        store
            .record_play("76561190000000001", &rec, "csv-test")
            .unwrap();
        let rep = weekly_report(&store, "76561190000000001", now).unwrap();
        assert!(rep.plays >= 1, "plays {}", rep.plays);
        assert!(rep.days_played >= 1);
        assert!(rep.pb_events >= 1, "PB event from 200->210 within week");
        let change = rep
            .rank_changes
            .iter()
            .find(|(bid, ..)| *bid == 644)
            .expect("engine rank flip must be reported");
        assert_eq!(change.2, "Copper", "from-name is the engine tier");
        assert_eq!(change.3, "Bronze", "to-name is the engine tier");
        let _ = std::fs::remove_file(&dir);
    }

    /// A change fires on an ENGINE rank flip even when the stored column is
    /// unchanged — the old stored-index diff saw nothing here.
    #[test]
    fn weekly_rank_change_fires_on_engine_flip() {
        let dir = std::env::temp_dir().join(format!("weekly-engine-{}", std::process::id()));
        let _ = std::fs::remove_file(&dir);
        let store = crate::store::Store::open(&dir).unwrap();
        let now = chrono::Utc::now();
        let sid = "76561190000000002";
        // Stored rank stays 2 on both snapshots; the engine goes rank 1 → 2.
        store
            .record_snapshot(
                sid,
                644,
                &prog(0, "s", 100, 2),
                now - chrono::Duration::days(2),
            )
            .unwrap();
        store
            .record_snapshot(sid, 644, &prog(0, "s", 250, 2), now)
            .unwrap();
        let rep = weekly_report(&store, sid, now).unwrap();
        let change = rep
            .rank_changes
            .iter()
            .find(|(bid, ..)| *bid == 644)
            .expect("engine flip must emit with a flat stored column");
        assert_eq!(change.2, "Copper");
        assert_eq!(change.3, "Bronze");
        let _ = std::fs::remove_file(&dir);
    }
}

#[cfg(test)]
mod live_probe_tests {
    #[ignore]
    #[test]
    fn weekly_on_real_db() {
        let dir = std::path::PathBuf::from(std::env::var("LOCALAPPDATA").unwrap())
            .join("kairos")
            .join("store.db");
        let store = crate::store::Store::open(&dir).unwrap();
        let id = "76561198173335263";
        let r = crate::weekly::weekly_report(&store, id, chrono::Utc::now()).unwrap();
        eprintln!(
            "plays={} days={} pbs={} ranks_changed={} imps={} streak={} xp={}",
            r.plays,
            r.days_played,
            r.pb_events,
            r.rank_changes.len(),
            r.improvements.len(),
            r.current_streak,
            r.xp
        );
        for rc in r.rank_changes.iter().take(4) {
            eprintln!("rank {:?}", rc);
        }
        for im in r.improvements.iter().take(4) {
            eprintln!("imp {:?}", im);
        }
    }
}
