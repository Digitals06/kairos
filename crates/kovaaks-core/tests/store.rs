//! Integration tests for the SQLite snapshot store (plan Task 1.5).
//!
//! Fully offline: every test opens its own throwaway SQLite database in the
//! OS temp dir (unique file name per call — std only, no new dependencies).

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use chrono::{DateTime, TimeZone, Utc};
use kovaaks_core::{
    store::{CustomBenchRow, CustomScenarioRow},
    BenchmarkProgress, CategoryProgress, PlayRecord, PlayerProfile, ScenarioEntry, SnapshotWrite,
    Store,
};
use rusqlite::params;

// ---------- temp-dir helpers (std only) ----------

static TEMP_SEQ: AtomicU32 = AtomicU32::new(0);

/// Unique temp DB path per call (temp_dir + tag + pid + nanos + counter).
fn temp_db(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock after epoch")
        .subsec_nanos();
    let seq = TEMP_SEQ.fetch_add(1, Ordering::SeqCst);
    std::env::temp_dir().join(format!(
        "kovaaks-store-{tag}-{}-{nanos}-{seq}.db",
        std::process::id()
    ))
}

/// Best-effort cleanup of the DB file plus its WAL sidecars.
fn cleanup_db(path: &Path) {
    let base = path.to_string_lossy().into_owned();
    for suffix in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{base}{suffix}"));
    }
}

// ---------- fixture builders ----------

const SID: &str = "76561190000000001";

fn ts(secs: i64) -> DateTime<Utc> {
    Utc.timestamp_opt(secs, 0)
        .single()
        .expect("valid timestamp")
}

fn scenario(score: f64, leaderboard_rank: u64, scenario_rank: u32) -> ScenarioEntry {
    ScenarioEntry {
        score,
        leaderboard_rank,
        scenario_rank,
        rank_maxes: vec![40000.0, 80000.0, 120000.0, 160000.0],
        leaderboard_id: 98059,
    }
}

fn category(progress: f64, rank: u32, scenarios: Vec<(&str, ScenarioEntry)>) -> CategoryProgress {
    CategoryProgress {
        benchmark_progress: progress,
        category_rank: rank,
        rank_maxes: vec![40000.0, 80000.0, 120000.0, 160000.0],
        scenarios: scenarios
            .into_iter()
            .map(|(name, entry)| (name.to_string(), entry))
            .collect(),
    }
}

fn progress(
    overall: f64,
    rank: u32,
    categories: Vec<(&str, CategoryProgress)>,
) -> BenchmarkProgress {
    BenchmarkProgress {
        benchmark_progress: overall,
        overall_rank: rank,
        categories: categories
            .into_iter()
            .map(|(name, cat)| (name.to_string(), cat))
            .collect(),
    }
}

fn play(scenario_name: &str, at: DateTime<Utc>, score: f64, hits: u64, fps: f64) -> PlayRecord {
    PlayRecord {
        scenario: scenario_name.to_string(),
        played_at: at,
        score,
        hit_count: hits,
        avg_fps: fps,
        source: kovaaks_core::types::PlaySource::Csv,
    }
}

fn profile(persona: &str, country: &str) -> PlayerProfile {
    PlayerProfile {
        steam_id: SID.to_string(),
        persona: persona.to_string(),
        avatar_url: "https://example.com/avatar.png".to_string(),
        country: country.to_string(),
    }
}

// ---------- schema ----------

#[test]
fn open_creates_schema_v1_and_reopen_preserves_data() {
    let path = temp_db("schema");
    {
        let store = Store::open(&path).expect("open must create + migrate");
        store.set_meta("profile", SID).expect("set_meta");
    }
    // Fresh raw connection inspects the persisted schema.
    let conn = rusqlite::Connection::open(&path).unwrap();
    let version: i64 = conn
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap();
    assert_eq!(
        version, 9,
        "migration must set user_version to current schema"
    );
    for table in [
        "players",
        "benchmarks_playing",
        "snapshots",
        "scenario_scores",
        "plays",
        "meta",
        "scenario_goals",
    ] {
        let n: i64 = conn
            .query_row(
                "SELECT count(*) FROM sqlite_master WHERE type='table' AND name=?1",
                params![table],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(n, 1, "table {table} must exist");
    }
    // Reopen through Store: migration is a no-op and data survives.
    let store = Store::open(&path).unwrap();
    assert_eq!(store.get_meta("profile").unwrap().as_deref(), Some(SID));
    cleanup_db(&path);
}

#[test]
fn schema_v1_matches_plan_constraints() {
    let path = temp_db("ddl");
    {
        Store::open(&path).unwrap();
    }
    let conn = rusqlite::Connection::open(&path).unwrap();
    let ddl = |name: &str| -> String {
        conn.query_row(
            "SELECT sql FROM sqlite_master WHERE type='table' AND name=?1",
            params![name],
            |r| r.get(0),
        )
        .unwrap()
    };
    let plays = ddl("plays");
    assert!(
        plays.contains("csv_path TEXT NOT NULL UNIQUE"),
        "plays.csv_path must be UNIQUE: {plays}"
    );
    assert!(
        plays.contains("UNIQUE (steam_id, csv_path)"),
        "plays must carry UNIQUE(steam_id, csv_path): {plays}"
    );
    let scores = ddl("scenario_scores");
    assert!(
        scores.contains("REFERENCES snapshots(id) ON DELETE CASCADE"),
        "scenario_scores.snapshot_id must cascade: {scores}"
    );
    let snapshots = ddl("snapshots");
    assert!(
        snapshots.contains("UNIQUE (steam_id, benchmark_id, captured_at)"),
        "snapshots must carry the plan's UNIQUE triple: {snapshots}"
    );
    let playing = ddl("benchmarks_playing");
    assert!(
        playing.contains("PRIMARY KEY (steam_id, benchmark_id)"),
        "benchmarks_playing must carry the composite PK: {playing}"
    );
    cleanup_db(&path);
}

// ---------- snapshots ----------

#[test]
fn record_snapshot_roundtrips_through_latest_and_history() {
    let path = temp_db("roundtrip");
    let store = Store::open(&path).unwrap();
    let p = progress(
        180000.0,
        4,
        vec![
            (
                "Tracking",
                category(
                    180000.0,
                    4,
                    vec![("VT Pasu Novice S5", scenario(128161.0, 102, 4))],
                ),
            ),
            (
                "Clicking",
                category(
                    60000.0,
                    3,
                    vec![("VT Noviceaj Gridshot S5", scenario(60000.0, 77, 3))],
                ),
            ),
        ],
    );
    let out = store
        .record_snapshot(SID, 459, &p, ts(1_700_000_000))
        .expect("record_snapshot");
    let id = match out {
        SnapshotWrite::Inserted { id } => id,
        other => panic!("expected Inserted, got {other:?}"),
    };
    let snap = store
        .latest(SID, 459)
        .unwrap()
        .expect("snapshot must exist after insert");
    assert_eq!(snap.id, id);
    assert_eq!(snap.captured_at, ts(1_700_000_000));
    assert_eq!(snap.benchmark_progress, 180000);
    assert_eq!(snap.overall_rank, 4);
    assert_eq!(snap.scenarios.len(), 2);
    let pasu = snap
        .scenarios
        .iter()
        .find(|s| s.scenario == "VT Pasu Novice S5")
        .expect("pasu row");
    assert_eq!(pasu.category, "Tracking");
    assert_eq!(pasu.score, 128161);
    assert_eq!(pasu.leaderboard_rank, 102);
    assert_eq!(pasu.scenario_rank, 4);
    assert_eq!(pasu.rank_maxes, vec![40000.0, 80000.0, 120000.0, 160000.0]);
    let history = store.history(SID, 459).unwrap();
    assert_eq!(history.len(), 1);
    assert_eq!(history[0].id, id);
    // Absent benchmark -> None.
    assert!(store.latest(SID, 123).unwrap().is_none());
    cleanup_db(&path);
}

#[test]
fn record_snapshot_dedups_identical_progress_by_updating_captured_at() {
    let path = temp_db("dedup");
    let store = Store::open(&path).unwrap();
    let p = progress(
        180000.0,
        4,
        vec![(
            "Tracking",
            category(
                180000.0,
                4,
                vec![("VT Pasu Novice S5", scenario(128161.0, 102, 4))],
            ),
        )],
    );
    let first = store
        .record_snapshot(SID, 459, &p, ts(1_700_000_000))
        .unwrap();
    let second = store
        .record_snapshot(SID, 459, &p, ts(1_700_010_000))
        .unwrap();
    match (&first, &second) {
        (SnapshotWrite::Inserted { id }, SnapshotWrite::Deduplicated { id: id2 }) => {
            assert_eq!(id, id2, "dedup must keep the original snapshot row");
        }
        other => panic!("expected Inserted then Deduplicated, got {other:?}"),
    }
    let history = store.history(SID, 459).unwrap();
    assert_eq!(history.len(), 1, "dedup must not insert a second snapshot");
    assert_eq!(
        history[0].captured_at,
        ts(1_700_010_000),
        "captured_at must be bumped on dedup"
    );
    cleanup_db(&path);
}

#[test]
fn dedup_is_insensitive_to_scenario_map_iteration_order() {
    let path = temp_db("dedup-order");
    let store = Store::open(&path).unwrap();
    let make = |reverse: bool| {
        let pasu = ("VT Pasu Novice S5", scenario(128161.0, 102, 4));
        let psalm = ("VT psalmTS Novice S5", scenario(90000.0, 51, 3));
        let mut scen: Vec<(&str, ScenarioEntry)> = vec![pasu, psalm];
        if reverse {
            scen.reverse();
        }
        progress(180000.0, 4, vec![("Tracking", category(180000.0, 4, scen))])
    };
    let first = store
        .record_snapshot(SID, 459, &make(false), ts(1_700_000_000))
        .unwrap();
    let second = store
        .record_snapshot(SID, 459, &make(true), ts(1_700_000_500))
        .unwrap();
    assert!(matches!(first, SnapshotWrite::Inserted { .. }));
    // v3: scenario order is meaningful (API document order is preserved), so
    // a reordered payload is a genuinely different snapshot, not a duplicate.
    assert!(
        matches!(second, SnapshotWrite::Inserted { .. }),
        "reordered scenarios are a different payload (order is preserved now)"
    );
    assert_eq!(store.history(SID, 459).unwrap().len(), 2);

    // Identical to the FIRST payload, but dedup only compares the NEWEST
    // snapshot (the reversed one) — so this inserts too.
    let third = store
        .record_snapshot(SID, 459, &make(false), ts(1_700_001_000))
        .unwrap();
    assert!(
        matches!(third, SnapshotWrite::Inserted { .. }),
        "dedup compares only the newest snapshot, which differs in order"
    );
    assert_eq!(store.history(SID, 459).unwrap().len(), 3);

    // An exact repeat of the newest payload still dedups.
    let fourth = store
        .record_snapshot(SID, 459, &make(false), ts(1_700_001_500))
        .unwrap();
    assert!(
        matches!(fourth, SnapshotWrite::Deduplicated { .. }),
        "identical payloads must dedup"
    );
    assert_eq!(store.history(SID, 459).unwrap().len(), 3);
    cleanup_db(&path);
}

#[test]
fn changed_scores_create_a_new_snapshot() {
    let path = temp_db("dedup-changed");
    let store = Store::open(&path).unwrap();
    let old = progress(
        180000.0,
        4,
        vec![(
            "Tracking",
            category(
                180000.0,
                4,
                vec![("VT Pasu Novice S5", scenario(128161.0, 102, 4))],
            ),
        )],
    );
    let new = progress(
        180000.0,
        4,
        vec![(
            "Tracking",
            category(
                180000.0,
                4,
                vec![("VT Pasu Novice S5", scenario(130000.0, 101, 4))],
            ),
        )],
    );
    assert!(matches!(
        store
            .record_snapshot(SID, 459, &old, ts(1_700_000_000))
            .unwrap(),
        SnapshotWrite::Inserted { .. }
    ));
    assert!(matches!(
        store
            .record_snapshot(SID, 459, &new, ts(1_700_010_000))
            .unwrap(),
        SnapshotWrite::Inserted { .. }
    ));
    let history = store.history(SID, 459).unwrap();
    assert_eq!(history.len(), 2);
    assert_eq!(history[0].captured_at, ts(1_700_000_000));
    assert_eq!(history[1].captured_at, ts(1_700_010_000));
    let latest = store.latest(SID, 459).unwrap().unwrap();
    assert_eq!(latest.scenarios[0].score, 130000);
    cleanup_db(&path);
}

#[test]
fn history_is_ordered_by_captured_at_regardless_of_insert_order() {
    let path = temp_db("history-order");
    let store = Store::open(&path).unwrap();
    let mk = |overall: f64| {
        progress(
            overall,
            1,
            vec![(
                "Tracking",
                category(
                    overall,
                    1,
                    vec![("VT Pasu Novice S5", scenario(overall, 1, 1))],
                ),
            )],
        )
    };
    // Insert out of chronological order on purpose.
    store
        .record_snapshot(SID, 459, &mk(300.0), ts(1_700_000_300))
        .unwrap();
    store
        .record_snapshot(SID, 459, &mk(100.0), ts(1_700_000_100))
        .unwrap();
    store
        .record_snapshot(SID, 459, &mk(200.0), ts(1_700_000_200))
        .unwrap();
    let history = store.history(SID, 459).unwrap();
    let times: Vec<DateTime<Utc>> = history.iter().map(|s| s.captured_at).collect();
    assert_eq!(
        times,
        vec![ts(1_700_000_100), ts(1_700_000_200), ts(1_700_000_300)],
        "history must ascend by captured_at"
    );
    let latest = store.latest(SID, 459).unwrap().unwrap();
    assert_eq!(latest.captured_at, ts(1_700_000_300));
    assert_eq!(latest.benchmark_progress, 300);
    cleanup_db(&path);
}

// ---------- plays ----------

#[test]
fn record_play_roundtrips_and_filters_by_scenario() {
    let path = temp_db("plays");
    let store = Store::open(&path).unwrap();
    let pasu = play(
        "VT Pasu Novice S5",
        ts(1_700_000_000),
        959.120239,
        145,
        239.5,
    );
    assert!(store
        .record_play(
            SID,
            &pasu,
            r"C:\stats\VT Pasu Novice S5 - Challenge - 2023.11.14-19.20.00 Stats.csv"
        )
        .unwrap());
    let grid = play(
        "VT Noviceaj Gridshot S5",
        ts(1_700_000_100),
        1200.0,
        200,
        240.0,
    );
    assert!(store
        .record_play(SID, &grid, r"C:\stats\gridshot.csv")
        .unwrap());
    let rows = store.plays_history(SID, "VT Pasu Novice S5").unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0], pasu, "stored play must round-trip exactly");
    assert!(store.plays_history(SID, "Nope").unwrap().is_empty());
    cleanup_db(&path);
}

#[test]
fn record_play_is_idempotent_by_csv_path() {
    let path = temp_db("plays-idem");
    let store = Store::open(&path).unwrap();
    let csv = r"C:\stats\VT Pasu Novice S5 - Challenge - 2023.11.14-19.20.00 Stats.csv";
    let first = play(
        "VT Pasu Novice S5",
        ts(1_700_000_000),
        959.120239,
        145,
        239.5,
    );
    assert!(store.record_play(SID, &first, csv).unwrap(), "first insert");
    // Same file re-ingested with mutated values: ignored, original preserved.
    let mutated = play("VT Pasu Novice S5", ts(1_700_000_000), 111.0, 1, 1.0);
    assert!(
        !store.record_play(SID, &mutated, csv).unwrap(),
        "duplicate csv_path must be a detected no-op"
    );
    let rows = store.plays_history(SID, "VT Pasu Novice S5").unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].score, 959.120239, "original row must survive");
    // A different file for the same player+scenario is a distinct row.
    assert!(store
        .record_play(SID, &first, r"C:\stats\copy.csv")
        .unwrap());
    assert_eq!(
        store.plays_history(SID, "VT Pasu Novice S5").unwrap().len(),
        2
    );
    cleanup_db(&path);
}

#[test]
fn plays_history_is_ordered_by_played_at() {
    let path = temp_db("plays-order");
    let store = Store::open(&path).unwrap();
    let late = play("VT Pasu Novice S5", ts(1_700_000_500), 900.0, 140, 240.0);
    let early = play("VT Pasu Novice S5", ts(1_700_000_100), 800.0, 130, 239.0);
    assert!(store.record_play(SID, &late, r"C:\stats\late.csv").unwrap());
    assert!(store
        .record_play(SID, &early, r"C:\stats\early.csv")
        .unwrap());
    let rows = store.plays_history(SID, "VT Pasu Novice S5").unwrap();
    let times: Vec<DateTime<Utc>> = rows.iter().map(|p| p.played_at).collect();
    assert_eq!(times, vec![ts(1_700_000_100), ts(1_700_000_500)]);
    cleanup_db(&path);
}

#[test]
fn plays_since_returns_strictly_newer_plays_newest_first() {
    let path = temp_db("plays-since");
    let store = Store::open(&path).unwrap();
    for (secs, file) in [
        (1_700_000_100, r"C:\stats\a.csv"),
        (1_700_000_200, r"C:\stats\b.csv"),
        (1_700_000_300, r"C:\stats\c.csv"),
    ] {
        let record = play("VT Pasu Novice S5", ts(secs), 900.0, 140, 240.0);
        assert!(store.record_play(SID, &record, file).unwrap());
    }
    // Another player's plays never leak into the batch.
    assert!(store
        .record_play(
            "76561190000000002",
            &play("VT Pasu Novice S5", ts(1_700_000_400), 1.0, 1, 1.0),
            r"C:\stats\other.csv"
        )
        .unwrap());

    let batch = store.plays_since(SID, ts(1_700_000_150)).unwrap();
    let times: Vec<DateTime<Utc>> = batch.iter().map(|p| p.played_at).collect();
    assert_eq!(
        times,
        vec![ts(1_700_000_300), ts(1_700_000_200)],
        "newest first, strictly newer than the mark"
    );
    // The mark itself is excluded: `after` is strict.
    assert_eq!(store.plays_since(SID, ts(1_700_000_200)).unwrap().len(), 1);
    assert!(store
        .plays_since(SID, ts(1_700_000_300))
        .unwrap()
        .is_empty());
    cleanup_db(&path);
}

#[test]
fn newest_play_ts_is_none_without_plays_then_tracks_the_latest() {
    let path = temp_db("plays-newest");
    let store = Store::open(&path).unwrap();
    assert_eq!(store.newest_play_ts(SID).unwrap(), None, "no plays yet");
    let early = play("VT Pasu Novice S5", ts(1_700_000_100), 800.0, 130, 239.0);
    assert!(store
        .record_play(SID, &early, r"C:\stats\early.csv")
        .unwrap());
    assert_eq!(store.newest_play_ts(SID).unwrap(), Some(1_700_000_100));
    let late = play(
        "VT Noviceaj Gridshot S5",
        ts(1_700_000_500),
        1200.0,
        200,
        240.0,
    );
    assert!(store.record_play(SID, &late, r"C:\stats\late.csv").unwrap());
    assert_eq!(
        store.newest_play_ts(SID).unwrap(),
        Some(1_700_000_500),
        "the newest play wins, not the most recently inserted"
    );
    // Another player with no plays still reports None.
    assert_eq!(store.newest_play_ts("76561190000000002").unwrap(), None);
    cleanup_db(&path);
}

#[test]
fn plays_per_day_groups_by_utc_date_since_boundary() {
    let path = temp_db("plays-per-day");
    let store = Store::open(&path).unwrap();
    let at = |day: u32, hour: u32| {
        Utc.with_ymd_and_hms(2026, 9, day, hour, 0, 0)
            .single()
            .expect("valid date")
    };
    // Sep 9 falls before the window; Sep 10 has two plays; Sep 11 has none;
    // Sep 12 has one. Two different scenarios to prove all rows count.
    for (day, hour, scenario, file) in [
        (9, 23, "VT Pasu Novice S5", r"C:\stats\p09.csv"),
        (10, 1, "VT Pasu Novice S5", r"C:\stats\p10a.csv"),
        (10, 23, "VT Noviceaj Gridshot S5", r"C:\stats\p10b.csv"),
        (12, 12, "VT Noviceaj Gridshot S5", r"C:\stats\p12.csv"),
    ] {
        let record = play(scenario, at(day, hour), 900.0, 140, 240.0);
        assert!(store.record_play(SID, &record, file).unwrap());
    }

    let since = chrono::NaiveDate::from_ymd_opt(2026, 9, 10).expect("valid date");
    let rows = store.plays_per_day(SID, since).unwrap();
    assert_eq!(
        rows,
        vec![
            (chrono::NaiveDate::from_ymd_opt(2026, 9, 10).unwrap(), 2),
            (chrono::NaiveDate::from_ymd_opt(2026, 9, 12).unwrap(), 1),
        ],
        "one row per played day, Sep 11 omitted (no plays), Sep 9 before the window"
    );
    // Another player's plays never leak into this player's calendar.
    assert!(store
        .plays_per_day("76561190000000002", since)
        .unwrap()
        .is_empty());
    cleanup_db(&path);
}

// ---------- benchmarks_playing ----------

#[test]
fn upsert_played_updates_flags_and_played_benchmarks_filters() {
    let path = temp_db("played");
    let store = Store::open(&path).unwrap();
    store
        .upsert_played(SID, 459, false, ts(1_700_000_000))
        .unwrap();
    assert!(store.played_benchmarks(SID).unwrap().is_empty());
    store
        .upsert_played(SID, 459, true, ts(1_700_001_000))
        .unwrap();
    store
        .upsert_played(SID, 458, true, ts(1_700_001_000))
        .unwrap();
    assert_eq!(store.played_benchmarks(SID).unwrap(), vec![458, 459]);
    // Flag update removes it from the played set.
    store
        .upsert_played(SID, 459, false, ts(1_700_002_000))
        .unwrap();
    assert_eq!(store.played_benchmarks(SID).unwrap(), vec![458]);
    // Other steam ids are isolated by the composite PK.
    store
        .upsert_played("76561190000000000", 459, true, ts(1_700_000_000))
        .unwrap();
    assert_eq!(store.played_benchmarks(SID).unwrap(), vec![458]);
    cleanup_db(&path);
}

// ---------- meta + players ----------

#[test]
fn meta_set_get_and_overwrite() {
    let path = temp_db("meta");
    let store = Store::open(&path).unwrap();
    assert_eq!(store.get_meta("first_run_csv_cutoff").unwrap(), None);
    store
        .set_meta("first_run_csv_cutoff", "2026-09-02T00:00:00Z")
        .unwrap();
    assert_eq!(
        store.get_meta("first_run_csv_cutoff").unwrap().as_deref(),
        Some("2026-09-02T00:00:00Z")
    );
    store
        .set_meta("first_run_csv_cutoff", "2026-09-03T00:00:00Z")
        .unwrap();
    assert_eq!(
        store.get_meta("first_run_csv_cutoff").unwrap().as_deref(),
        Some("2026-09-03T00:00:00Z"),
        "set_meta must overwrite"
    );
    assert_eq!(store.get_meta("missing").unwrap(), None);
    cleanup_db(&path);
}

#[test]
fn upsert_player_inserts_and_updates_preserving_first_seen() {
    let path = temp_db("players");
    let store = Store::open(&path).unwrap();
    store.upsert_player(&profile("TestPersona", "FR")).unwrap();
    let p = store.player(SID).unwrap().expect("player row");
    assert_eq!(p.persona, "TestPersona");
    assert_eq!(p.country, "FR");
    let first_seen = |path: &Path| -> String {
        let conn = rusqlite::Connection::open(path).unwrap();
        conn.query_row(
            "SELECT first_seen FROM players WHERE steam_id=?1",
            params![SID],
            |r| r.get(0),
        )
        .unwrap()
    };
    let before = first_seen(&path);
    store
        .upsert_player(&profile("TestPersona 2", "FR"))
        .unwrap();
    assert_eq!(first_seen(&path), before, "first_seen must be stable");
    assert_eq!(store.player(SID).unwrap().unwrap().persona, "TestPersona 2");
    assert!(store.player("76561190000000000").unwrap().is_none());
    cleanup_db(&path);
}

#[test]
fn scenario_global_cache_roundtrips_and_ranks_come_from_the_newest_snapshot() {
    let path = temp_db("global-board");
    let store = Store::open(&path).expect("open store");
    store
        .record_snapshot(
            SID,
            84,
            &progress(
                600.0,
                3,
                vec![(
                    "Clicking",
                    category(600.0, 3, vec![("VT Pasu", scenario(1281.0, 4321, 3))]),
                )],
            ),
            ts(1_700_000_000),
        )
        .expect("snapshot");

    assert_eq!(
        store
            .scenario_leaderboard_rank(SID, "VT Pasu")
            .expect("rank"),
        4321
    );
    assert_eq!(
        store
            .scenario_leaderboard_rank(SID, "Never Played")
            .expect("rank"),
        0
    );

    assert!(store.global_total("VT Pasu").expect("cached").is_none());
    store.put_global_total("VT Pasu", 100_000).expect("put");
    let (total, at) = store
        .global_total("VT Pasu")
        .expect("cached")
        .expect("present");
    assert_eq!(total, 100_000);
    assert!((chrono::Utc::now() - at).num_seconds().abs() < 5);

    // Upsert, not duplicate.
    store.put_global_total("VT Pasu", 120_000).expect("re-put");
    assert_eq!(
        store.global_total("VT Pasu").expect("cached").unwrap().0,
        120_000
    );
    cleanup_db(&path);
}

// ---------- scenario goals (v0.6.0) ----------

#[test]
fn scenario_goals_upsert_overwrite_list_and_clear() {
    let path = temp_db("goals");
    let store = Store::open(&path).expect("open store");
    store
        .set_scenario_goal(SID, "VT Pasu Novice S5", 720.0, Some("2026-12-01"))
        .expect("set pasu goal");
    store
        .set_scenario_goal(SID, "VT Noviceaj Gridshot S5", 1200.0, None)
        .expect("set gridshot goal");
    let goals = store.scenario_goals(SID).expect("list goals");
    assert_eq!(goals.len(), 2);
    let pasu = goals
        .iter()
        .find(|g| g.scenario == "VT Pasu Novice S5")
        .expect("pasu goal");
    assert_eq!(pasu.target, 720.0);
    assert_eq!(pasu.deadline.as_deref(), Some("2026-12-01"));

    // Upsert, not duplicate: the latest target/deadline wins.
    store
        .set_scenario_goal(SID, "VT Pasu Novice S5", 750.0, Some("2026-12-15"))
        .expect("overwrite pasu goal");
    let goals = store.scenario_goals(SID).expect("relist goals");
    assert_eq!(goals.len(), 2, "same scenario must stay one row");
    let pasu = goals
        .iter()
        .find(|g| g.scenario == "VT Pasu Novice S5")
        .expect("pasu goal");
    assert_eq!(pasu.target, 750.0, "latest target must win");
    assert_eq!(pasu.deadline.as_deref(), Some("2026-12-15"));

    // Clearing is scoped to one scenario and reports whether a row existed.
    assert!(store
        .clear_scenario_goal(SID, "VT Pasu Novice S5")
        .expect("clear"));
    assert!(!store
        .clear_scenario_goal(SID, "VT Pasu Novice S5")
        .expect("second clear"));
    assert_eq!(store.scenario_goals(SID).expect("after clear").len(), 1);

    // Goals are per player, keyed by name with no inheritance.
    assert!(store
        .scenario_goals("76561190000000000")
        .expect("other player")
        .is_empty());
    cleanup_db(&path);
}

#[test]
fn scenario_goal_rejects_invalid_targets_and_deadlines() {
    let path = temp_db("goals-validate");
    let store = Store::open(&path).expect("open store");
    for bad in [0.0, -1.0, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
        assert!(
            store.set_scenario_goal(SID, "VT Pasu", bad, None).is_err(),
            "target {bad} must be rejected"
        );
    }
    assert!(
        store.set_scenario_goal(SID, "   ", 700.0, None).is_err(),
        "blank scenario must be rejected"
    );
    assert!(
        store
            .set_scenario_goal(SID, "VT Pasu", 700.0, Some("December"))
            .is_err(),
        "a non-date deadline must be rejected"
    );
    assert!(
        store.scenario_goals(SID).expect("list").is_empty(),
        "rejected goals must not be stored"
    );

    store
        .set_scenario_goal(SID, "VT Pasu", 700.0, Some("2026-12-01"))
        .expect("valid goal");
    // An empty deadline string means "no deadline", not an invalid date.
    store
        .set_scenario_goal(SID, "VT Pasu", 700.0, Some("  "))
        .expect("blank deadline is none");
    let goals = store.scenario_goals(SID).expect("list");
    assert_eq!(goals.len(), 1);
    assert_eq!(goals[0].deadline, None);
    cleanup_db(&path);
}

#[test]
fn scenario_goals_store_names_verbatim() {
    let path = temp_db("goals-verbatim");
    let store = Store::open(&path).expect("open store");
    // Real KovaaK's names can carry padding; goals must keep it exactly.
    let padded = "  Padded Name ";
    store
        .set_scenario_goal(SID, padded, 500.0, None)
        .expect("set padded goal");
    let goals = store.scenario_goals(SID).expect("list goals");
    assert_eq!(goals.len(), 1);
    assert_eq!(
        goals[0].scenario, padded,
        "goal name must be stored verbatim, not trimmed"
    );
    assert!(
        store.clear_scenario_goal(SID, padded).expect("clear"),
        "verbatim name must match the stored row"
    );
    assert!(store.scenario_goals(SID).expect("after clear").is_empty());
    // An all-whitespace name is still rejected.
    assert!(store.set_scenario_goal(SID, "   ", 500.0, None).is_err());
    cleanup_db(&path);
}

#[test]
fn migration_from_v8_adds_scenario_goals_table() {
    let path = temp_db("goals-migrate");
    {
        let store = Store::open(&path).expect("open store");
        store.set_meta("profile", SID).expect("set meta");
    }
    // Simulate a v8 install: no goals table, user_version 8.
    {
        let conn = rusqlite::Connection::open(&path).expect("raw open");
        conn.execute_batch("DROP TABLE scenario_goals; PRAGMA user_version = 8;")
            .expect("rewind to v8");
        let n: i64 = conn
            .query_row(
                "SELECT count(*) FROM sqlite_master WHERE type='table' AND name='scenario_goals'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(n, 0, "v8 fixture must not have the goals table");
    }
    let store = Store::open(&path).expect("migrate v8 -> v9");
    assert_eq!(
        store.get_meta("profile").expect("meta").as_deref(),
        Some(SID),
        "migration must preserve existing user data"
    );
    {
        let conn = rusqlite::Connection::open(&path).expect("raw open");
        let version: i64 = conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(version, 9, "migration must stamp v9");
        let n: i64 = conn
            .query_row(
                "SELECT count(*) FROM sqlite_master WHERE type='table' AND name='scenario_goals'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(n, 1, "v9 must create scenario_goals");
    }
    // The migrated table is usable straight away.
    store
        .set_scenario_goal(SID, "VT Pasu", 720.0, None)
        .expect("set after migration");
    assert_eq!(store.scenario_goals(SID).expect("list").len(), 1);
    cleanup_db(&path);
}

/// Minimal valid custom bench row for migration fixtures.
fn custom_bench_fixture() -> CustomBenchRow {
    CustomBenchRow {
        id: 0,
        name: "Migration Bench".to_string(),
        abbreviation: "MB".to_string(),
        color: "#b08d57".to_string(),
        tier_colors: Vec::new(),
        rule: "all".to_string(),
        top_n: 0,
        tier_names: vec!["Bronze".to_string(), "Gold".to_string()],
        scenarios: vec![CustomScenarioRow {
            scenario: "VT Pasu Novice S5".to_string(),
            category: "Flicking".to_string(),
            subcategory: "Main".to_string(),
            thresholds: vec![40000.0, 80000.0],
        }],
    }
}

/// A run interrupted between the v8 ALTER and the `user_version` stamp leaves
/// the column present at version 7; the next open must recover instead of
/// failing on `duplicate column name`. A fresh v7 (no column) must still seed.
#[test]
fn migration_recovers_from_interrupted_v8() {
    // --- interrupted: column present, user_version still 7 ---
    let path = temp_db("v8-interrupted");
    {
        let store = Store::open(&path).expect("open store");
        store
            .create_custom_bench(SID, &custom_bench_fixture())
            .expect("create bench");
    }
    {
        let conn = rusqlite::Connection::open(&path).expect("raw open");
        conn.execute_batch("PRAGMA user_version = 7;")
            .expect("rewind to v7, keeping tier_colors");
    }
    let store = Store::open(&path).expect("interrupted v8 must recover");
    let benches = store.custom_benches(SID).expect("list benches");
    assert_eq!(benches.len(), 1, "bench must survive the recovery");
    assert_eq!(benches[0].tier_names.len(), 2);
    assert!(
        !benches[0].tier_colors.is_empty(),
        "recovered store must seed tier colors"
    );
    drop(store);
    {
        let conn = rusqlite::Connection::open(&path).expect("raw open");
        let version: i64 = conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(version, 9, "recovery must stamp the current schema");
    }
    cleanup_db(&path);

    // --- fresh v7: no column yet, migration still adds + seeds it ---
    let path = temp_db("v8-fresh");
    {
        let store = Store::open(&path).expect("open store");
        store
            .create_custom_bench(SID, &custom_bench_fixture())
            .expect("create bench");
    }
    {
        let conn = rusqlite::Connection::open(&path).expect("raw open");
        conn.execute_batch(
            "ALTER TABLE custom_benchmarks DROP COLUMN tier_colors;
             PRAGMA user_version = 7;",
        )
        .expect("rewind to a column-less v7");
    }
    let store = Store::open(&path).expect("fresh v7 must migrate");
    let benches = store.custom_benches(SID).expect("list benches");
    assert_eq!(benches.len(), 1);
    assert_eq!(
        benches[0].tier_colors.len(),
        2,
        "fresh migration must seed one color per tier"
    );
    cleanup_db(&path);
}

#[test]
fn goal_crossed_treats_an_exact_target_as_reached() {
    use kovaaks_core::store::goal_crossed;
    assert!(!goal_crossed(719.9, 720.0), "below target is not reached");
    assert!(goal_crossed(720.0, 720.0), "equal to target is reached");
    assert!(goal_crossed(720.1, 720.0), "above target is reached");
    assert!(!goal_crossed(f64::NAN, 720.0), "NaN never crosses");
    assert!(!goal_crossed(720.0, f64::NAN), "NaN target never crosses");
}

#[test]
fn scenario_best_before_merges_snapshots_and_older_plays() {
    let path = temp_db("goals-best-before");
    let store = Store::open(&path).expect("open store");
    store
        .record_snapshot(
            SID,
            459,
            &progress(
                700.0,
                3,
                vec![(
                    "Tracking",
                    category(700.0, 3, vec![("VT Pasu", scenario(700.0, 10, 3))]),
                )],
            ),
            ts(1_700_000_000),
        )
        .expect("snapshot");
    store
        .record_play(
            SID,
            &play("VT Pasu", ts(1_700_000_100), 710.0, 100, 240.0),
            r"C:\stats\pasu-710.csv",
        )
        .expect("play 710");
    store
        .record_play(
            SID,
            &play("VT Pasu", ts(1_700_000_200), 730.0, 100, 240.0),
            r"C:\stats\pasu-730.csv",
        )
        .expect("play 730");

    // Before the batch: the older play's best, which still beats the snapshot.
    assert_eq!(
        store
            .scenario_best_before(SID, "VT Pasu", ts(1_700_000_150))
            .expect("best before"),
        710.0
    );
    // After both plays: the newest high.
    assert_eq!(
        store
            .scenario_best_before(SID, "VT Pasu", ts(1_700_000_300))
            .expect("best after"),
        730.0
    );
    // Snapshots are historical high-water marks and always count as prior.
    assert_eq!(
        store
            .scenario_best_before(SID, "VT Pasu", ts(1_600_000_000))
            .expect("snapshot prior"),
        700.0
    );
    assert_eq!(
        store
            .scenario_best_before(SID, "Never Played", ts(1_700_000_300))
            .expect("unknown"),
        0.0
    );
    cleanup_db(&path);
}
