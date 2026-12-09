//! Unit tests for the scenario-history builder with local-play fallback:
//! scenarios without a synced (score > 0) entry must still chart from local
//! CSV plays.
use kovaaks_core::metrics::{build_scenario_history, build_scenario_history_from_plays};

use chrono::TimeZone;

fn utc(secs: i64) -> chrono::DateTime<chrono::Utc> {
    chrono::Utc.timestamp_opt(secs, 0).unwrap()
}

/// Minimal StoredScenario/StoredSnapshot stand-ins via the real types.
fn snap(
    captured_at: chrono::DateTime<chrono::Utc>,
    rows: &[(&str, &str, i64)],
) -> kovaaks_core::store::StoredSnapshot {
    use kovaaks_core::store::{StoredScenario, StoredSnapshot};
    StoredSnapshot {
        id: 0,
        steam_id: String::new(),
        benchmark_id: 0,
        captured_at,
        benchmark_progress: 0,
        overall_rank: 0,
        scenarios: rows
            .iter()
            .map(|(scenario, category, score)| StoredScenario {
                scenario: (*scenario).to_string(),
                category: (*category).to_string(),
                score: *score,
                leaderboard_rank: 0,
                scenario_rank: 0,
                category_rank: 0,
                api_order: 0,
                rank_maxes: Vec::new(),
            })
            .collect(),
    }
}

fn plays(rows: &[(&str, i64, f64)]) -> Vec<(String, chrono::DateTime<chrono::Utc>, f64)> {
    rows.iter()
        .map(|(s, t, score)| ((*s).to_string(), utc(*t), *score))
        .collect()
}

#[test]
fn snapshot_series_still_win_over_local_plays() {
    let history = vec![
        snap(utc(100), &[("GridShot", "Clicking", 1000)]),
        snap(utc(200), &[("GridShot", "Clicking", 1200)]),
    ];
    let local = plays(&[("GridShot", 150, 99999.0)]);
    let out = build_scenario_history(&history, &local);
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].source.as_str(), "snapshot");
    // Merged history: snapshot new-highs + the play (a real run at t=150,
    // not an echo — different score) with provenance.
    assert_eq!(out[0].points.len(), 3);
    assert_eq!(out[0].points[0].score, 1000);
    assert!(!out[0].points[0].from_play);
    assert_eq!(out[0].points[1].score, 99999);
    assert!(out[0].points[1].from_play);
    assert_eq!(out[0].points[2].score, 1200);
    assert!(!out[0].points[2].from_play);
}

#[test]
fn zero_score_scenario_falls_back_to_local_plays() {
    // Synced snapshot has the scenario with score 0 (never played around sync),
    // local CSVs contain real plays.
    let history = vec![snap(utc(300), &[("JennClick", "Evasive", 0)])];
    let local = plays(&[
        ("JennClick", 100, 800.0),
        ("JennClick", 200, 805.6),
        ("JennClick", 250, 700.0), // not an improvement — filtered
    ]);
    let out = build_scenario_history(&history, &local);
    assert_eq!(out.len(), 1, "scenario must survive with local points");
    assert_eq!(out[0].source.as_str(), "local");
    assert_eq!(out[0].points.len(), 2, "only new highs kept");
    assert_eq!(out[0].points[0].score, 800);
    assert!(out[0].points[0].from_play);
    // 805.6 rounds (not truncates) to 806 — matching how the sync echoes it.
    assert_eq!(out[0].points[1].score, 806);
    assert!(out[0].points[1].from_play);
    assert_eq!(out[0].category, "Evasive", "category from the snapshot row");
}

#[test]
fn scenario_never_synced_but_played_locally_appears() {
    // Benchmark snapshot exists but lacks the scenario entirely (API omitted);
    // local plays prove it was played.
    let history = vec![snap(utc(100), &[("GridShot", "Clicking", 900)])];
    let local = plays(&[("Spidershot", 50, 500.0), ("Spidershot", 150, 650.0)]);
    let out = build_scenario_history(&history, &local);
    let spiders = out.iter().find(|s| s.scenario == "Spidershot");
    assert!(spiders.is_some(), "local-only scenario must appear");
    let s = spiders.unwrap();
    assert_eq!(s.source.as_str(), "local");
    assert_eq!(s.points.len(), 2);
    assert!(s.points.iter().all(|p| p.from_play));
    assert_eq!(
        s.category, "Local",
        "no snapshot row → placeholder category"
    );
}

#[test]
fn unplayed_scenario_without_plays_is_dropped() {
    let history = vec![snap(utc(100), &[("GridShot", "Clicking", 900)])];
    let out = build_scenario_history(&history, &[]);
    assert_eq!(out.len(), 1, "zero-score scenario without plays: no chart");
}

#[test]
fn order_follows_latest_snapshot_then_locals_appended() {
    // Bounceshot is synced but unplayed (score 0, no local plays) → dropped.
    let history = vec![snap(
        utc(100),
        &[("GridShot", "Clicking", 900), ("Bounceshot", "Clicking", 0)],
    )];
    let local = plays(&[("Spidershot", 50, 500.0)]);
    let out = build_scenario_history(&history, &local);
    let names: Vec<&str> = out.iter().map(|s| s.scenario.as_str()).collect();
    assert_eq!(names, vec!["GridShot", "Spidershot"]);
}

#[test]
fn snapshot_series_drops_points_echoing_a_play_score() {
    // Sync captured 1180 at t=200 (echo of the 1180 play at t=100? No —
    // play 1180 is at t=150, BEFORE the sync): the snapshot point must be
    // dropped and the series stays snapshot-backed via the other point.
    let history = vec![
        snap(utc(200), &[("S", "Cat", 1180)]),
        snap(utc(300), &[("S", "Cat", 1200)]),
    ];
    let local = plays(&[("S", 150, 1180.0)]);
    let out = build_scenario_history(&history, &local);
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].source.as_str(), "snapshot");
    // Merged: the play (1180@150) kept verbatim; the echoing snapshot 1180@200
    // dropped; the real new-high 1200@300 kept.
    let scores: Vec<i64> = out[0].points.iter().map(|p| p.score).collect();
    assert_eq!(
        scores,
        vec![1180, 1200],
        "echoed 1180 snapshot point dropped"
    );
    assert!(out[0].points[0].from_play);
    assert!(!out[0].points[1].from_play);
}

#[test]
fn snapshot_series_falls_back_to_local_when_all_points_echo_plays() {
    // Only snapshot point echoes the play → series becomes local-backed.
    let history = vec![snap(utc(200), &[("S", "Cat", 1180)])];
    let local = plays(&[("S", 150, 1180.0)]);
    let out = build_scenario_history(&history, &local);
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].source.as_str(), "local");
    assert_eq!(out[0].points.len(), 1);
    assert_eq!(out[0].points[0].score, 1180);
    assert!(out[0].points[0].from_play);
}

/// Custom benches have no synced snapshots at all: the scenario list and the
/// category labels come from the bench definition (author's subcategories), in
/// the author's order — never alphabetical, never snapshot order.
#[test]
fn scenario_history_from_plays_uses_definition_order_and_subcategories() {
    let definition: Vec<(String, String)> = vec![
        ("B".to_string(), "Sub2".to_string()),
        ("A".to_string(), "Sub1".to_string()),
        ("Ghost".to_string(), "Sub3".to_string()),
    ];
    let local = plays(&[("A", 100, 500.0), ("B", 200, 700.0)]);
    let out = build_scenario_history_from_plays(&definition, &local);
    let names: Vec<&str> = out.iter().map(|s| s.scenario.as_str()).collect();
    assert_eq!(names, vec!["B", "A"], "definition order, not alphabetical");
    assert_eq!(out[0].category, "Sub2");
    assert_eq!(out[1].category, "Sub1");
    assert!(
        out.iter().all(|s| s.source.as_str() == "local"),
        "every point is a local play: no snapshot source"
    );
    assert!(
        out.iter().all(|s| s.points.iter().all(|p| p.from_play)),
        "all points must be flagged as plays"
    );
    assert!(
        !names.contains(&"Ghost"),
        "a scenario with no plays is omitted"
    );
}

/// The shared merge rule (new-highs only) still applies; this pins that the
/// plays-only door does not bypass `crate::series` filtering.
#[test]
fn scenario_history_from_plays_filters_to_new_highs() {
    let definition = vec![("S".to_string(), "Sub".to_string())];
    let local = plays(&[("S", 100, 100.0), ("S", 200, 90.0), ("S", 300, 120.0)]);
    let out = build_scenario_history_from_plays(&definition, &local);
    assert_eq!(out.len(), 1);
    let scores: Vec<i64> = out[0].points.iter().map(|p| p.score).collect();
    assert_eq!(
        scores,
        vec![100, 120],
        "non-improving replay (90) must be filtered"
    );
    let times: Vec<i64> = out[0].points.iter().map(|p| p.at.timestamp()).collect();
    assert_eq!(times, vec![100, 300], "points stay chronological");
}

#[test]
fn scenario_history_from_plays_is_empty_without_plays() {
    let definition = vec![("S".to_string(), "Sub".to_string())];
    assert!(build_scenario_history_from_plays(&definition, &[]).is_empty());
}
