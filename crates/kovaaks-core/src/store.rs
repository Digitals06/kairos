//! SQLite snapshot store (plan Task 1.5).
//!
//! Single embedded database file at a caller-supplied path. Schema v1 matches
//! the plan block exactly; `captured_at`/`played_at` are stored as RFC3339 UTC
//! TEXT, and numeric score columns declared INTEGER hold rounded values
//! (input scores are f64).
//!
//! `rank_maxes` is serialized per row with serde_json as a JSON array.

use std::path::Path;
use std::sync::{Arc, Mutex};

use chrono::{DateTime, Utc};
use rusqlite::{params, Connection, OptionalExtension};

use crate::error::Result;
use crate::types::{BenchmarkProgress, PlayRecord, PlayerProfile};

/// Schema version this build writes; `PRAGMA user_version` gates migrations.
const SCHEMA_VERSION: i64 = 9;

/// Result of [`Store::record_snapshot`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SnapshotWrite {
    /// A new snapshot row (+ scenario_scores) was inserted.
    Inserted { id: i64 },
    /// The newest snapshot was identical, so only its `captured_at` moved.
    Deduplicated { id: i64 },
}

/// One stored scenario row inside a snapshot.
#[derive(Debug, Clone, PartialEq)]
pub struct StoredScenario {
    pub scenario: String,
    pub category: String,
    /// Score in in-game display units, rounded to the nearest integer for
    /// storage (input is f64; the UI shows decimals from the raw plays table).
    pub score: i64,
    pub leaderboard_rank: i64,
    /// 1-based tier index into the difficulty's `rank_colors` (0 = unplayed).
    pub scenario_rank: i64,
    /// 1-based tier index of the scenario's category in the same ladder
    /// (0 when the payload omitted it) — ranks come from the API's own
    /// per-benchmark rules, not threshold recomputation.
    pub category_rank: i64,
    /// API document order (author/evxl ordering): category index × 10 000 +
    /// scenario index. Ordering for tables/pickers must sort by this.
    pub api_order: i64,
    /// Scenario rank thresholds (JSON array column round-tripped via serde_json).
    pub rank_maxes: Vec<f64>,
}

/// One stored snapshot with its scenario rows.
#[derive(Debug, Clone, PartialEq)]
pub struct StoredSnapshot {
    pub id: i64,
    pub steam_id: String,
    pub benchmark_id: i64,
    pub captured_at: DateTime<Utc>,
    pub benchmark_progress: i64,
    pub overall_rank: i64,
    /// Scenario rows ordered by (category, scenario).
    pub scenarios: Vec<StoredScenario>,
}

/// One scenario row of a user-defined benchmark.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct CustomScenarioRow {
    /// Scenario name, matched verbatim against KovaaK's data.
    pub scenario: String,
    /// Source category the scenario came from (display only).
    pub category: String,
    /// Author-defined subcategory this scenario competes in.
    pub subcategory: String,
    /// Ascending thresholds, exactly `tier_names.len()` of them.
    pub thresholds: Vec<f64>,
}

/// One user-defined benchmark (v0.5.0). Stored rows carry a positive `id`;
/// the app exposes `benchmark_id = -id` so custom benches can never collide
/// with KovaaK's benchmark ids in favorites, detail routing or the grind panel.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct CustomBenchRow {
    /// Store rowid (positive).
    pub id: i64,
    /// Bench name shown on the card.
    pub name: String,
    /// Short tag (2–3 chars, e.g. "D5").
    pub abbreviation: String,
    /// Card accent hex color.
    pub color: String,
    /// Per-tier hex colors, parallel to `tier_names` (v0.6.0). Missing or
    /// empty entries fall back to the bench accent color.
    #[serde(default)]
    pub tier_colors: Vec<String>,
    /// Aggregation rule: `"all"` (every scenario), `"top_n"` (top N per
    /// subcategory) or `"energy"` (harmonic mean of subcategory energies).
    pub rule: String,
    /// How many scenarios count per subcategory in `top_n` mode.
    pub top_n: u32,
    /// Tier names, worst → best. Each scenario carries exactly this many
    /// thresholds.
    pub tier_names: Vec<String>,
    /// Scenario rows in author order.
    pub scenarios: Vec<CustomScenarioRow>,
}

/// One personal scenario target (v0.6.0). Keyed by the scenario name verbatim
/// (custom-bench doctrine: no numeric ids, no inheritance). A deadline, when
/// present, is a plain `YYYY-MM-DD` date — "by December" is a day, not an
/// instant.
#[derive(Debug, Clone, PartialEq)]
pub struct ScenarioGoal {
    pub scenario: String,
    pub target: f64,
    pub deadline: Option<String>,
}

/// Whether a best score meets a target. A score exactly equal to the target
/// counts: that is what a target means (>=, not >). Non-finite inputs never
/// cross.
pub fn goal_crossed(current_best: f64, goal: f64) -> bool {
    current_best.is_finite() && goal.is_finite() && current_best >= goal
}

/// Validate + normalize a goal target; the store is the user-data boundary.
fn validate_goal_target(target: f64) -> Result<f64> {
    if !target.is_finite() || target <= 0.0 {
        return Err(crate::Error::InvalidGoal(
            "goal target must be a positive number".to_string(),
        ));
    }
    Ok(target)
}

/// Validate a `YYYY-MM-DD` deadline; blank/absent both mean "no deadline".
fn normalize_goal_deadline(deadline: Option<&str>) -> Result<Option<String>> {
    let Some(raw) = deadline else {
        return Ok(None);
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    chrono::NaiveDate::parse_from_str(trimmed, "%Y-%m-%d")
        .map_err(|_| crate::Error::InvalidGoal("deadline must be a YYYY-MM-DD date".to_string()))?;
    Ok(Some(trimmed.to_string()))
}

/// The SQLite store. Cheap to clone; every method takes `&self` (the rusqlite
/// connection sits behind a mutex, so a store handle can be shared freely).
fn csv_escape(field: &str) -> String {
    if field.contains(',') || field.contains('"') || field.contains('\n') {
        format!("\"{}\"", field.replace('"', "\"\""))
    } else {
        field.to_string()
    }
}

#[derive(Clone)]
pub struct Store {
    conn: Arc<Mutex<Connection>>,
}

/// Internal (category, scenario, score, leaderboard_rank, scenario_rank,
/// category_rank, rank_maxes-json) tuple used for dedup comparison; sorted so
/// HashMap iteration order never affects equality.
type ScenarioRow = (String, String, i64, i64, i64, i64, i64, String);

fn scenario_rows_from_progress(progress: &BenchmarkProgress) -> Result<Vec<ScenarioRow>> {
    let mut rows: Vec<ScenarioRow> = Vec::new();
    for (cat_idx, (cat_name, cat)) in progress.categories.iter().enumerate() {
        for (scen_idx, (scen_name, scen)) in cat.scenarios.iter().enumerate() {
            rows.push((
                cat_name.clone(),
                scen_name.clone(),
                scen.score.round() as i64,
                scen.leaderboard_rank.min(i64::MAX as u64) as i64,
                scen.scenario_rank as i64,
                cat.category_rank as i64,
                (cat_idx * 10_000 + scen_idx) as i64, // API document order
                serde_json::to_string(&scen.rank_maxes)?,
            ));
        }
    }
    Ok(rows)
}

fn scenario_rows_from_conn(conn: &Connection, snapshot_id: i64) -> Result<Vec<StoredScenario>> {
    let mut stmt = conn.prepare(
        "SELECT scenario, category, score, leaderboard_rank, scenario_rank, category_rank, order_idx, rank_maxes
         FROM scenario_scores WHERE snapshot_id = ?1
         ORDER BY order_idx, scenario",
    )?;
    let rows = stmt
        .query_map(params![snapshot_id], |row| {
            let maxes: String = row.get(7)?;
            Ok(StoredScenario {
                scenario: row.get(0)?,
                category: row.get(1)?,
                score: row.get(2)?,
                leaderboard_rank: row.get(3)?,
                scenario_rank: row.get(4)?,
                category_rank: row.get(5)?,
                api_order: row.get(6)?,
                rank_maxes: serde_json::from_str(&maxes).map_err(|e| {
                    rusqlite::Error::FromSqlConversionFailure(
                        7,
                        rusqlite::types::Type::Text,
                        Box::new(e),
                    )
                })?,
            })
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    Ok(rows)
}

fn scenario_row_tuples(stored: &[StoredScenario]) -> Result<Vec<ScenarioRow>> {
    let mut rows: Vec<ScenarioRow> = Vec::with_capacity(stored.len());
    for s in stored {
        rows.push((
            s.category.clone(),
            s.scenario.clone(),
            s.score,
            s.leaderboard_rank,
            s.scenario_rank,
            s.category_rank,
            s.api_order,
            serde_json::to_string(&s.rank_maxes)?,
        ));
    }
    rows.sort();
    Ok(rows)
}

/// Parse an RFC3339 TEXT column into a UTC timestamp, surfacing failures as
/// rusqlite conversion errors (never panics).
fn parse_rfc3339_column(col: usize, text: &str) -> rusqlite::Result<DateTime<Utc>> {
    chrono::DateTime::parse_from_rfc3339(text)
        .map(|dt| dt.with_timezone(&Utc))
        .map_err(|e| {
            rusqlite::Error::FromSqlConversionFailure(col, rusqlite::types::Type::Text, Box::new(e))
        })
}

impl Store {
    /// Open (creating + migrating as needed) the database at `path`.
    pub fn open(path: &Path) -> Result<Self> {
        let conn = Connection::open(path)?;
        // Contending readers (e.g. the watcher's post-session summary while a
        // sync writes) should wait for the writer instead of failing at once
        // with SQLITE_BUSY; this also softens the two-instance lock panic.
        conn.execute_batch("PRAGMA foreign_keys = ON; PRAGMA busy_timeout = 5000;")?;
        Self::migrate(conn)
    }

    /// Run pending migrations gated on `PRAGMA user_version`.
    fn migrate(conn: Connection) -> Result<Self> {
        let version: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        if version < 1 {
            conn.execute_batch(SCHEMA_V1)?;
        }
        if version < 2 {
            // v2: centi→display unit rescale + API-rank columns. Snapshot data
            // is a re-fetchable cache (dedup keeps only the newest state), so
            // the correct migration is a rebuild; plays + meta are preserved.
            conn.execute_batch(
                "BEGIN;
                 DROP TABLE scenario_scores;
                 DROP TABLE snapshots;
                 CREATE TABLE snapshots (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    steam_id TEXT NOT NULL,
                    benchmark_id INTEGER NOT NULL,
                    captured_at TEXT NOT NULL,
                    benchmark_progress INTEGER NOT NULL,
                    overall_rank INTEGER NOT NULL,
                    UNIQUE (steam_id, benchmark_id, captured_at)
                 );
                 CREATE TABLE scenario_scores (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    snapshot_id INTEGER NOT NULL REFERENCES snapshots(id) ON DELETE CASCADE,
                    scenario TEXT NOT NULL,
                    category TEXT NOT NULL,
                    score INTEGER NOT NULL,
                    leaderboard_rank INTEGER NOT NULL,
                    scenario_rank INTEGER NOT NULL,
                    category_rank INTEGER NOT NULL DEFAULT 0,
                    rank_maxes TEXT NOT NULL,
                    UNIQUE (snapshot_id, scenario, category)
                 );
                 CREATE INDEX idx_snapshots_player ON snapshots(steam_id, benchmark_id, captured_at);
                 CREATE INDEX idx_scenario_scores_snapshot ON scenario_scores(snapshot_id);
                 COMMIT;",
            )?;
            // Snapshots are gone; force the next sync to re-pull everything.
            conn.execute("DELETE FROM benchmarks_playing", [])?;
        }
        if version < 3 {
            // v3: preserve the API's scenario ordering (author/evxl order).
            // Snapshot cache is re-fetchable — same rebuild strategy as v2.
            conn.execute_batch(
                "BEGIN;
                 DROP TABLE scenario_scores;
                 DROP TABLE snapshots;
                 CREATE TABLE snapshots (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    steam_id TEXT NOT NULL,
                    benchmark_id INTEGER NOT NULL,
                    captured_at TEXT NOT NULL,
                    benchmark_progress INTEGER NOT NULL,
                    overall_rank INTEGER NOT NULL,
                    UNIQUE (steam_id, benchmark_id, captured_at)
                 );
                 CREATE TABLE scenario_scores (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    snapshot_id INTEGER NOT NULL REFERENCES snapshots(id) ON DELETE CASCADE,
                    scenario TEXT NOT NULL,
                    category TEXT NOT NULL,
                    score INTEGER NOT NULL,
                    leaderboard_rank INTEGER NOT NULL,
                    scenario_rank INTEGER NOT NULL,
                    category_rank INTEGER NOT NULL DEFAULT 0,
                    order_idx INTEGER NOT NULL DEFAULT 0,
                    rank_maxes TEXT NOT NULL,
                    UNIQUE (snapshot_id, scenario, category)
                 );
                 CREATE INDEX idx_snapshots_player ON snapshots(steam_id, benchmark_id, captured_at);
                 CREATE INDEX idx_scenario_scores_snapshot ON scenario_scores(snapshot_id);
                 COMMIT;",
            )?;
            conn.execute("DELETE FROM benchmarks_playing", [])?;
        }
        if version < 4 {
            // v4: per-player favorite benchmarks (pinned to the top of the
            // card list). User data, NOT a cache — preserved across upgrades.
            conn.execute_batch(
                "CREATE TABLE IF NOT EXISTS favorites (
                    steam_id TEXT NOT NULL,
                    benchmark_id INTEGER NOT NULL,
                    created_at TEXT NOT NULL,
                    PRIMARY KEY (steam_id, benchmark_id)
                 );",
            )?;
        }
        if version < 5 {
            // v5: user-defined benchmarks (v0.5.0). User data, never a cache —
            // thresholds are author-supplied, so nothing here is re-fetchable.
            conn.execute_batch(
                "CREATE TABLE IF NOT EXISTS custom_benchmarks (
                    id            INTEGER PRIMARY KEY AUTOINCREMENT,
                    steam_id      TEXT NOT NULL,
                    name          TEXT NOT NULL,
                    abbreviation  TEXT NOT NULL DEFAULT 'CS',
                    color         TEXT NOT NULL DEFAULT '#b08d57',
                    mode          TEXT NOT NULL DEFAULT 'all',
                    top_n         INTEGER NOT NULL DEFAULT 0,
                    tier_names    TEXT NOT NULL,
                    created_at    TEXT NOT NULL,
                    updated_at    TEXT NOT NULL
                 );
                 CREATE TABLE IF NOT EXISTS custom_bench_scenarios (
                    benchmark_row INTEGER NOT NULL
                        REFERENCES custom_benchmarks(id) ON DELETE CASCADE,
                    position      INTEGER NOT NULL,
                    scenario      TEXT NOT NULL,
                    category      TEXT NOT NULL DEFAULT 'Custom',
                    thresholds    TEXT NOT NULL,
                    PRIMARY KEY (benchmark_row, scenario)
                 );
                 CREATE INDEX IF NOT EXISTS idx_custom_benches_player
                    ON custom_benchmarks(steam_id);",
            )?;
        }
        if version < 6 {
            // v6: subcategories + the three aggregation rules. Rebuild both
            // tables (tiny, user-authored data): `mode` becomes `rule`, and
            // every scenario gains a subcategory (existing rows land in "Main",
            // which keeps their previous behaviour identical).
            conn.execute_batch(
                "BEGIN;
                 CREATE TABLE custom_benchmarks_v6 (
                    id            INTEGER PRIMARY KEY AUTOINCREMENT,
                    steam_id      TEXT NOT NULL,
                    name          TEXT NOT NULL,
                    abbreviation  TEXT NOT NULL DEFAULT 'CS',
                    color         TEXT NOT NULL DEFAULT '#b08d57',
                    rule          TEXT NOT NULL DEFAULT 'all',
                    top_n         INTEGER NOT NULL DEFAULT 0,
                    tier_names    TEXT NOT NULL,
                    created_at    TEXT NOT NULL,
                    updated_at    TEXT NOT NULL
                 );
                 INSERT INTO custom_benchmarks_v6
                    (id, steam_id, name, abbreviation, color, rule, top_n, tier_names, created_at, updated_at)
                    SELECT id, steam_id, name, abbreviation, color, mode, top_n, tier_names, created_at, updated_at
                    FROM custom_benchmarks;
                 CREATE TABLE custom_bench_scenarios_v6 (
                    benchmark_row INTEGER NOT NULL
                        REFERENCES custom_benchmarks_v6(id) ON DELETE CASCADE,
                    position      INTEGER NOT NULL,
                    scenario      TEXT NOT NULL,
                    category      TEXT NOT NULL DEFAULT 'Custom',
                    subcategory   TEXT NOT NULL DEFAULT 'Main',
                    thresholds    TEXT NOT NULL,
                    PRIMARY KEY (benchmark_row, scenario)
                 );
                 INSERT INTO custom_bench_scenarios_v6
                    (benchmark_row, position, scenario, category, subcategory, thresholds)
                    SELECT benchmark_row, position, scenario, category, 'Main', thresholds
                    FROM custom_bench_scenarios;
                 DROP TABLE custom_bench_scenarios;
                 DROP TABLE custom_benchmarks;
                 ALTER TABLE custom_benchmarks_v6 RENAME TO custom_benchmarks;
                 ALTER TABLE custom_bench_scenarios_v6 RENAME TO custom_bench_scenarios;
                 CREATE INDEX IF NOT EXISTS idx_custom_benches_player
                    ON custom_benchmarks(steam_id);
                 COMMIT;",
            )?;
        }
        if version < 7 {
            // v7: cached global board sizes per scenario (v0.5.0 leaderboards).
            // A cache, not user data: safe to drop and refetch at any time.
            conn.execute_batch(
                "CREATE TABLE IF NOT EXISTS scenario_global (
                    scenario   TEXT PRIMARY KEY,
                    total      INTEGER NOT NULL,
                    fetched_at TEXT NOT NULL
                 );",
            )?;
        }
        if version < 8 {
            // v8: per-tier colors (v0.6.0). Additive column: existing benches
            // keep rendering the pre-v8 palette by seeding their colors from
            // TIER_PALETTE; new benches may leave entries empty to inherit
            // the bench accent color.
            //
            // Transactional + column-gated on purpose: an interrupted run can
            // leave the column added while `user_version` is still 7. The gate
            // makes such a store recover (no "duplicate column name"), and the
            // single transaction means the schema change and the seed land
            // together or not at all. Do not "simplify" this back.
            let has_tier_colors = {
                let mut stmt = conn.prepare("PRAGMA table_info(custom_benchmarks)")?;
                let columns = stmt
                    .query_map([], |r| r.get::<_, String>(1))?
                    .collect::<std::result::Result<Vec<_>, _>>()?;
                columns.iter().any(|name| name == "tier_colors")
            };
            conn.execute_batch("BEGIN;")?;
            if !has_tier_colors {
                conn.execute(
                    "ALTER TABLE custom_benchmarks ADD COLUMN tier_colors TEXT NOT NULL DEFAULT '[]'",
                    [],
                )?;
            }
            let rows = {
                let mut stmt = conn.prepare("SELECT id, tier_names FROM custom_benchmarks")?;
                let rows = stmt
                    .query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?
                    .collect::<std::result::Result<Vec<_>, _>>()?;
                rows
            };
            for (id, tier_names) in rows {
                let count = serde_json::from_str::<Vec<String>>(&tier_names)
                    .map(|names| names.len())
                    .unwrap_or(0);
                let colors: Vec<&str> = crate::custom::TIER_PALETTE
                    .iter()
                    .take(count.min(crate::custom::MAX_TIERS))
                    .copied()
                    .collect();
                conn.execute(
                    "UPDATE custom_benchmarks SET tier_colors = ?1 WHERE id = ?2",
                    params![serde_json::to_string(&colors)?, id],
                )?;
            }
            conn.execute_batch("COMMIT;")?;
        }
        if version < 9 {
            // v9: personal per-scenario targets (v0.6.0). User data, keyed by
            // the scenario name verbatim (custom-bench doctrine). Purely
            // additive: no existing table changes.
            conn.execute_batch(
                "CREATE TABLE IF NOT EXISTS scenario_goals (
                    steam_id TEXT NOT NULL,
                    scenario TEXT NOT NULL,
                    target   REAL NOT NULL,
                    deadline TEXT NULL,
                    PRIMARY KEY (steam_id, scenario)
                 );",
            )?;
        }
        conn.pragma_update(None, "user_version", SCHEMA_VERSION)?;
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
        })
    }

    /// Lock the connection (poisoning only happens if a callback panicked).
    fn lock(&self) -> std::sync::MutexGuard<'_, Connection> {
        self.conn.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Record one benchmark snapshot. Dedup: when the newest snapshot for
    /// `(steam_id, benchmark_id)` has an identical `benchmark_progress` AND an
    /// identical set of scenario scores, its `captured_at` is updated instead
    /// of inserting a duplicate row.
    pub fn record_snapshot(
        &self,
        steam_id: &str,
        benchmark_id: i64,
        progress: &BenchmarkProgress,
        captured_at: DateTime<Utc>,
    ) -> Result<SnapshotWrite> {
        let conn = self.lock();
        let new_rows = scenario_rows_from_progress(progress)?;

        let tx = conn.unchecked_transaction()?;
        let newest: Option<i64> = conn
            .query_row(
                "SELECT id FROM snapshots
                 WHERE steam_id = ?1 AND benchmark_id = ?2
                 ORDER BY captured_at DESC, id DESC LIMIT 1",
                params![steam_id, benchmark_id],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(newest_id) = newest {
            let stored_progress: i64 = conn.query_row(
                "SELECT benchmark_progress FROM snapshots WHERE id = ?1",
                params![newest_id],
                |r| r.get(0),
            )?;
            let stored = scenario_rows_from_conn(&conn, newest_id)?;
            let stored_rows = scenario_row_tuples(&stored)?;
            let mut new_sorted = new_rows.clone();
            new_sorted.sort();
            if stored_progress == progress.benchmark_progress.round() as i64
                && stored_rows == new_sorted
            {
                conn.execute(
                    "UPDATE snapshots SET captured_at = ?1 WHERE id = ?2",
                    params![captured_at.to_rfc3339(), newest_id],
                )?;
                tx.commit()?;
                return Ok(SnapshotWrite::Deduplicated { id: newest_id });
            }
        }

        conn.execute(
            "INSERT INTO snapshots
             (steam_id, benchmark_id, captured_at, benchmark_progress, overall_rank)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                steam_id,
                benchmark_id,
                captured_at.to_rfc3339(),
                progress.benchmark_progress.round() as i64,
                progress.overall_rank as i64,
            ],
        )?;
        let snapshot_id = conn.last_insert_rowid();
        for (category, scenario, score, lrank, srank, crank, oidx, maxes) in &new_rows {
            conn.execute(
                "INSERT INTO scenario_scores
                 (snapshot_id, scenario, category, score, leaderboard_rank, scenario_rank, category_rank, order_idx, rank_maxes)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                params![snapshot_id, scenario, category, score, lrank, srank, crank, oidx, maxes],
            )?;
        }
        tx.commit()?;
        Ok(SnapshotWrite::Inserted { id: snapshot_id })
    }

    /// All snapshots for (steam_id, benchmark_id), ascending captured_at.
    pub fn history(&self, steam_id: &str, benchmark_id: i64) -> Result<Vec<StoredSnapshot>> {
        let conn = self.lock();
        history_inner(&conn, steam_id, benchmark_id)
    }

    /// Newest snapshot for (steam_id, benchmark_id) if any.
    /// All play timestamps for a player, ascending (for streak analytics).
    pub fn all_play_dates(&self, steam_id: &str) -> Result<Vec<chrono::DateTime<chrono::Utc>>> {
        let conn = self.lock();
        let mut stmt =
            conn.prepare("SELECT played_at FROM plays WHERE steam_id = ?1 ORDER BY played_at")?;
        let rows = stmt
            .query_map(params![steam_id], |r| r.get::<_, String>(0))?
            .collect::<std::result::Result<Vec<String>, _>>()?;
        rows.iter()
            .map(|s| {
                chrono::DateTime::parse_from_rfc3339(s)
                    .map(|dt| dt.with_timezone(&chrono::Utc))
                    .map_err(|e| crate::error::Error::Decode(format!("bad played_at {s}: {e}")))
            })
            .collect()
    }

    /// Plays per UTC calendar day since `since_date` (inclusive), ascending.
    ///
    /// One `GROUP BY date(played_at)` pass over the local plays table — the
    /// calendar heatmap's bulk query. Days with no plays are omitted; callers
    /// densify their own window (see `weekly::plays_calendar_at`).
    ///
    /// `played_at` is stored as RFC3339 UTC, so SQLite's `date()` yields the
    /// same day `date_naive()` would after parsing.
    pub fn plays_per_day(
        &self,
        steam_id: &str,
        since_date: chrono::NaiveDate,
    ) -> Result<Vec<(chrono::NaiveDate, u32)>> {
        let conn = self.lock();
        let since = since_date.format("%Y-%m-%d").to_string();
        let mut stmt = conn.prepare(
            "SELECT date(played_at) AS day, COUNT(*)
             FROM plays WHERE steam_id = ?1 AND played_at >= ?2
             GROUP BY day ORDER BY day",
        )?;
        let rows = stmt
            .query_map(params![steam_id, since], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
            })?
            .collect::<std::result::Result<Vec<(String, i64)>, _>>()?;
        rows.into_iter()
            .map(|(day, count)| {
                chrono::NaiveDate::parse_from_str(&day, "%Y-%m-%d")
                    .map(|date| (date, count.max(0) as u32))
                    .map_err(|e| crate::error::Error::Decode(format!("bad play day {day}: {e}")))
            })
            .collect()
    }

    /// Whether ANY snapshot exists for this (player, benchmark). The sync
    /// gate treats "no snapshot" as always-stale — freshly discovered
    /// benchmarks must be fully pulled the next sync, not sit as bare cards
    /// until the freshness window (2h) expires.
    /// Estimated alive-time ("scored time") across the player's local plays
    /// since `since`: sum of hit_count / avg_fps per run, in seconds. Runs
    /// with avg_fps <= 0 contribute 0 (never guess). The time-window filter
    /// happens in Rust over parsed timestamps to avoid SQLite's timestamp
    /// format drift.
    pub fn scored_seconds_since(
        &self,
        steam_id: &str,
        since: chrono::DateTime<chrono::Utc>,
    ) -> Result<f64> {
        let conn = self.lock();
        let mut stmt =
            conn.prepare("SELECT hit_count, avg_fps, played_at FROM plays WHERE steam_id = ?1")?;
        let rows = stmt
            .query_map(params![steam_id], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, f64>(1)?,
                    r.get::<_, String>(2)?,
                ))
            })?
            .collect::<std::result::Result<Vec<(i64, f64, String)>, _>>()?;
        let total = rows
            .into_iter()
            .filter_map(|(hits, fps, ts)| {
                if fps <= 0.0 || hits <= 0 {
                    return None;
                }
                chrono::DateTime::parse_from_rfc3339(&ts)
                    .map(|dt| dt.with_timezone(&chrono::Utc))
                    .ok()
                    .filter(|dt| *dt >= since)
                    .map(|_| hits as f64 / fps)
            })
            .sum();
        Ok(total)
    }

    /// Every play for a player, ascending played_at (bulk weekly-report load:
    /// replaces per-scenario plays_history round trips).
    pub fn all_plays(&self, steam_id: &str) -> Result<Vec<PlayRecord>> {
        let conn = self.lock();
        let mut stmt = conn.prepare(
            "SELECT scenario, played_at, score, hit_count, avg_fps
             FROM plays WHERE steam_id = ?1
             ORDER BY played_at, id",
        )?;
        let rows = stmt
            .query_map(params![steam_id], |row| {
                let played: String = row.get(1)?;
                let played_at = parse_rfc3339_column(1, &played)?;
                Ok(PlayRecord {
                    scenario: row.get(0)?,
                    played_at,
                    score: row.get(2)?,
                    hit_count: row.get::<_, i64>(3)? as u64,
                    avg_fps: row.get(4)?,
                    source: crate::types::PlaySource::Csv,
                })
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Distinct scenarios this player has any local play for.
    pub fn plays_scenarios(&self, steam_id: &str) -> Result<Vec<String>> {
        let conn = self.lock();
        let mut stmt = conn
            .prepare("SELECT DISTINCT scenario FROM plays WHERE steam_id = ?1 ORDER BY scenario")?;
        let rows = stmt
            .query_map(params![steam_id], |r| r.get::<_, String>(0))?
            .collect::<std::result::Result<Vec<String>, _>>()?;
        Ok(rows)
    }

    /// Distinct benchmark ids with a snapshot since `since` (weekly report
    /// robustness: rows are counted even without a playing flag).
    pub fn snapshot_benchmark_ids(
        &self,
        steam_id: &str,
        since: chrono::DateTime<chrono::Utc>,
    ) -> Result<Vec<i64>> {
        let conn = self.lock();
        let mut stmt = conn.prepare(
            "SELECT DISTINCT benchmark_id, captured_at FROM snapshots WHERE steam_id = ?1",
        )?;
        let rows = stmt
            .query_map(params![steam_id], |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
            })?
            .collect::<std::result::Result<Vec<(i64, String)>, _>>()?;
        let mut ids: Vec<i64> = rows
            .iter()
            .filter_map(|(bid, ts)| {
                chrono::DateTime::parse_from_rfc3339(ts)
                    .ok()
                    .filter(|dt| dt.with_timezone(&chrono::Utc) >= since)
                    .map(|_| *bid)
            })
            .collect();
        ids.sort_unstable();
        ids.dedup();
        Ok(ids)
    }

    pub fn has_snapshot(&self, steam_id: &str, benchmark_id: i64) -> Result<bool> {
        let conn = self.lock();
        let n: i64 = conn.query_row(
            "SELECT COUNT(*) FROM snapshots WHERE steam_id = ?1 AND benchmark_id = ?2",
            params![steam_id, benchmark_id],
            |r| r.get(0),
        )?;
        Ok(n > 0)
    }

    pub fn latest(&self, steam_id: &str, benchmark_id: i64) -> Result<Option<StoredSnapshot>> {
        let conn = self.lock();
        Ok(history_inner(&conn, steam_id, benchmark_id)?.pop())
    }

    /// Insert one CSV play; idempotent on `csv_path` (INSERT OR IGNORE
    /// semantics with an explicit no-op signal). Returns `true` when a new row
    /// was written, `false` when the file had already been ingested.
    pub fn record_play(&self, steam_id: &str, record: &PlayRecord, csv_path: &str) -> Result<bool> {
        let conn = self.lock();
        let n = conn.execute(
            "INSERT OR IGNORE INTO plays
             (steam_id, scenario, played_at, score, hit_count, avg_fps, csv_path)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                steam_id,
                record.scenario,
                record.played_at.to_rfc3339(),
                record.score,
                record.hit_count as i64,
                record.avg_fps,
                csv_path,
            ],
        )?;
        Ok(n == 1)
    }

    /// Most recent plays for a player, newest first, across scenarios.
    pub fn latest_plays(&self, steam_id: &str, limit: usize) -> Result<Vec<PlayRecord>> {
        let conn = self.lock();
        let mut stmt = conn.prepare(
            "SELECT scenario, played_at, score, hit_count, avg_fps
             FROM plays WHERE steam_id = ?1
             ORDER BY played_at DESC, id DESC LIMIT ?2",
        )?;
        let rows = stmt
            .query_map(params![steam_id, limit as i64], |row| {
                let played: String = row.get(1)?;
                let played_at = parse_rfc3339_column(1, &played)?;
                Ok(PlayRecord {
                    scenario: row.get(0)?,
                    played_at,
                    score: row.get(2)?,
                    hit_count: row.get::<_, i64>(3)? as u64,
                    avg_fps: row.get(4)?,
                    source: crate::types::PlaySource::Csv,
                })
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Plays strictly newer than `after`, newest first (same ordering as
    /// [`Store::latest_plays`]). Used by the watcher to define an ingest batch
    /// by store content, whoever wrote it.
    pub fn plays_since(&self, steam_id: &str, after: DateTime<Utc>) -> Result<Vec<PlayRecord>> {
        let conn = self.lock();
        let mut stmt = conn.prepare(
            "SELECT scenario, played_at, score, hit_count, avg_fps
             FROM plays WHERE steam_id = ?1 AND played_at > ?2
             ORDER BY played_at DESC, id DESC",
        )?;
        let rows = stmt
            .query_map(params![steam_id, after.to_rfc3339()], |row| {
                let played: String = row.get(1)?;
                let played_at = parse_rfc3339_column(1, &played)?;
                Ok(PlayRecord {
                    scenario: row.get(0)?,
                    played_at,
                    score: row.get(2)?,
                    hit_count: row.get::<_, i64>(3)? as u64,
                    avg_fps: row.get(4)?,
                    source: crate::types::PlaySource::Csv,
                })
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Newest `played_at` for a player as a unix timestamp, `None` when the
    /// player has no plays. Seeds the watcher's high-water mark on a first run.
    pub fn newest_play_ts(&self, steam_id: &str) -> Result<Option<i64>> {
        let conn = self.lock();
        let newest: Option<String> = conn
            .query_row(
                "SELECT MAX(played_at) FROM plays WHERE steam_id = ?1",
                params![steam_id],
                |row| row.get(0),
            )
            .optional()?
            .flatten();
        match newest {
            Some(text) => Ok(Some(parse_rfc3339_column(0, &text)?.timestamp())),
            None => Ok(None),
        }
    }

    /// All plays of one scenario for a player, ascending played_at.
    pub fn plays_history(&self, steam_id: &str, scenario: &str) -> Result<Vec<PlayRecord>> {
        let conn = self.lock();
        let mut stmt = conn.prepare(
            "SELECT scenario, played_at, score, hit_count, avg_fps
             FROM plays WHERE steam_id = ?1 AND scenario = ?2
             ORDER BY played_at, id",
        )?;
        let rows = stmt
            .query_map(params![steam_id, scenario], |row| {
                let played: String = row.get(1)?;
                let played_at = parse_rfc3339_column(1, &played)?;
                Ok(PlayRecord {
                    scenario: row.get(0)?,
                    played_at,
                    score: row.get(2)?,
                    hit_count: row.get::<_, i64>(3)? as u64,
                    avg_fps: row.get(4)?,
                    source: crate::types::PlaySource::Csv,
                })
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Insert or update a meta key/value pair.
    pub fn set_meta(&self, key: &str, value: &str) -> Result<()> {
        let conn = self.lock();
        conn.execute(
            "INSERT INTO meta (key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![key, value],
        )?;
        Ok(())
    }

    /// Read a meta key (None when absent).
    pub fn get_meta(&self, key: &str) -> Result<Option<String>> {
        let conn = self.lock();
        let v: Option<String> = conn
            .query_row("SELECT value FROM meta WHERE key = ?1", params![key], |r| {
                r.get(0)
            })
            .optional()?;
        Ok(v)
    }

    /// Pin a benchmark to the top of this player's card list.
    pub fn add_favorite(&self, steam_id: &str, benchmark_id: i64) -> Result<bool> {
        let conn = self.lock();
        let n = conn.execute(
            "INSERT INTO favorites (steam_id, benchmark_id, created_at)
             VALUES (?1, ?2, ?3)
             ON CONFLICT(steam_id, benchmark_id) DO NOTHING",
            params![steam_id, benchmark_id, Utc::now().to_rfc3339()],
        )?;
        Ok(n > 0)
    }

    /// Unpin a benchmark. Returns whether a row was removed.
    pub fn remove_favorite(&self, steam_id: &str, benchmark_id: i64) -> Result<bool> {
        let conn = self.lock();
        let n = conn.execute(
            "DELETE FROM favorites WHERE steam_id = ?1 AND benchmark_id = ?2",
            params![steam_id, benchmark_id],
        )?;
        Ok(n > 0)
    }

    // ----- custom benchmarks (v0.5.0) -------------------------------------

    /// Every custom benchmark of one player, oldest first, with their
    /// scenarios in author order.
    pub fn custom_benches(&self, steam_id: &str) -> Result<Vec<CustomBenchRow>> {
        let conn = self.lock();
        let mut stmt = conn.prepare(
            "SELECT id, name, abbreviation, color, tier_colors, rule, top_n, tier_names
             FROM custom_benchmarks WHERE steam_id = ?1 ORDER BY id",
        )?;
        let heads = stmt
            .query_map(params![steam_id], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, String>(4)?,
                    row.get::<_, String>(5)?,
                    row.get::<_, i64>(6)? as u32,
                    row.get::<_, String>(7)?,
                ))
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        let mut out = Vec::with_capacity(heads.len());
        for (id, name, abbreviation, color, tier_colors, rule, top_n, tier_names) in heads {
            out.push(CustomBenchRow {
                id,
                name,
                abbreviation,
                color,
                tier_colors: serde_json::from_str(&tier_colors).unwrap_or_default(),
                rule,
                top_n,
                tier_names: serde_json::from_str(&tier_names)?,
                scenarios: self.custom_bench_scenarios(&conn, id)?,
            });
        }
        Ok(out)
    }

    /// Scenarios of one custom bench, author order.
    fn custom_bench_scenarios(
        &self,
        conn: &Connection,
        benchmark_row: i64,
    ) -> Result<Vec<CustomScenarioRow>> {
        let mut stmt = conn.prepare(
            "SELECT scenario, category, subcategory, thresholds FROM custom_bench_scenarios
             WHERE benchmark_row = ?1 ORDER BY position",
        )?;
        let rows = stmt
            .query_map(params![benchmark_row], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                ))
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        rows.into_iter()
            .map(|(scenario, category, subcategory, thresholds)| {
                let parsed: Vec<f64> = serde_json::from_str(&thresholds)?;
                Ok(CustomScenarioRow {
                    scenario,
                    category,
                    subcategory,
                    thresholds: parsed,
                })
            })
            .collect()
    }

    /// Create a custom benchmark and return its rowid. Validation lives in
    /// `custom::validate`; this only persists what it is handed.
    pub fn create_custom_bench(&self, steam_id: &str, bench: &CustomBenchRow) -> Result<i64> {
        let conn = self.lock();
        let now = Utc::now().to_rfc3339();
        let tx = conn.unchecked_transaction()?;
        tx.execute(
            "INSERT INTO custom_benchmarks
                (steam_id, name, abbreviation, color, tier_colors, rule, top_n, tier_names, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?9)",
            params![
                steam_id,
                bench.name,
                bench.abbreviation,
                bench.color,
                serde_json::to_string(&bench.tier_colors)?,
                bench.rule,
                bench.top_n as i64,
                serde_json::to_string(&bench.tier_names)?,
                now
            ],
        )?;
        let rowid = tx.last_insert_rowid();
        self.write_custom_scenarios(&tx, rowid, bench)?;
        tx.commit()?;
        Ok(rowid)
    }

    /// Replace a custom benchmark's fields and scenario list. Returns whether
    /// the row belongs to this player (unknown ids are a no-op).
    pub fn update_custom_bench(&self, steam_id: &str, bench: &CustomBenchRow) -> Result<bool> {
        let conn = self.lock();
        let tx = conn.unchecked_transaction()?;
        let n = tx.execute(
            "UPDATE custom_benchmarks SET
                name = ?3, abbreviation = ?4, color = ?5, tier_colors = ?6, rule = ?7,
                top_n = ?8, tier_names = ?9, updated_at = ?10
             WHERE id = ?1 AND steam_id = ?2",
            params![
                bench.id,
                steam_id,
                bench.name,
                bench.abbreviation,
                bench.color,
                serde_json::to_string(&bench.tier_colors)?,
                bench.rule,
                bench.top_n as i64,
                serde_json::to_string(&bench.tier_names)?,
                Utc::now().to_rfc3339()
            ],
        )?;
        if n == 1 {
            tx.execute(
                "DELETE FROM custom_bench_scenarios WHERE benchmark_row = ?1",
                params![bench.id],
            )?;
            self.write_custom_scenarios(&tx, bench.id, bench)?;
        }
        tx.commit()?;
        Ok(n == 1)
    }

    /// Delete a custom benchmark plus every row that keyed on its app-facing
    /// id (`-rowid`): favorites and the played-benchmark marker. Returns
    /// whether the bench existed.
    pub fn delete_custom_bench(&self, steam_id: &str, benchmark_row: i64) -> Result<bool> {
        let conn = self.lock();
        let tx = conn.unchecked_transaction()?;
        let n = tx.execute(
            "DELETE FROM custom_benchmarks WHERE id = ?1 AND steam_id = ?2",
            params![benchmark_row, steam_id],
        )?;
        let app_id = -benchmark_row;
        tx.execute(
            "DELETE FROM favorites WHERE steam_id = ?1 AND benchmark_id = ?2",
            params![steam_id, app_id],
        )?;
        tx.execute(
            "DELETE FROM benchmarks_playing WHERE steam_id = ?1 AND benchmark_id = ?2",
            params![steam_id, app_id],
        )?;
        tx.commit()?;
        Ok(n == 1)
    }

    fn write_custom_scenarios(
        &self,
        tx: &rusqlite::Transaction<'_>,
        benchmark_row: i64,
        bench: &CustomBenchRow,
    ) -> Result<()> {
        for (position, row) in bench.scenarios.iter().enumerate() {
            tx.execute(
                "INSERT INTO custom_bench_scenarios
                    (benchmark_row, position, scenario, category, subcategory, thresholds)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![
                    benchmark_row,
                    position as i64,
                    row.scenario,
                    row.category,
                    row.subcategory,
                    serde_json::to_string(&row.thresholds)?
                ],
            )?;
        }
        Ok(())
    }

    /// Best score per requested scenario: server snapshots and local CSV plays
    /// merged with `max`. Scenarios with no data are absent from the map.
    pub fn scenario_scores_by_name(
        &self,
        steam_id: &str,
        names: &[String],
    ) -> Result<std::collections::HashMap<String, f64>> {
        let conn = self.lock();
        let mut out: std::collections::HashMap<String, f64> = Default::default();
        let mut stmt = conn.prepare(
            "SELECT ss.scenario, MAX(ss.score)
             FROM scenario_scores ss
             JOIN snapshots s ON s.id = ss.snapshot_id
             WHERE s.steam_id = ?1
             GROUP BY ss.scenario",
        )?;
        let rows = stmt
            .query_map(params![steam_id], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, f64>(1)?))
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        for (scenario, score) in rows {
            if names.iter().any(|n| n == &scenario) {
                out.insert(scenario, score);
            }
        }
        let mut stmt = conn.prepare(
            "SELECT scenario, MAX(score) FROM plays WHERE steam_id = ?1 GROUP BY scenario",
        )?;
        let rows = stmt
            .query_map(params![steam_id], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, f64>(1)?))
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        for (scenario, score) in rows {
            if !names.iter().any(|n| n == &scenario) {
                continue;
            }
            let entry = out.entry(scenario).or_insert(score);
            if score > *entry {
                *entry = score;
            }
        }
        Ok(out)
    }

    // ----- personal scenario goals (v0.6.0) -------------------------------

    /// Set (or overwrite) one scenario's personal target. The scenario name is
    /// stored verbatim — real KovaaK's names carry leading/trailing spaces and
    /// every join compares exactly. `deadline` is a `YYYY-MM-DD` date or
    /// `None`; blank is treated as `None`. The store is the user-data
    /// boundary, so target/deadline are validated here.
    pub fn set_scenario_goal(
        &self,
        steam_id: &str,
        scenario: &str,
        target: f64,
        deadline: Option<&str>,
    ) -> Result<()> {
        if scenario.trim().is_empty() {
            return Err(crate::Error::InvalidGoal(
                "scenario name must not be empty".to_string(),
            ));
        }
        let target = validate_goal_target(target)?;
        let deadline = normalize_goal_deadline(deadline)?;
        let conn = self.lock();
        conn.execute(
            "INSERT INTO scenario_goals (steam_id, scenario, target, deadline)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(steam_id, scenario)
             DO UPDATE SET target = excluded.target, deadline = excluded.deadline",
            params![steam_id, scenario, target, deadline],
        )?;
        Ok(())
    }

    /// Remove one scenario's target, matching the name verbatim. Returns
    /// whether a row was removed.
    pub fn clear_scenario_goal(&self, steam_id: &str, scenario: &str) -> Result<bool> {
        let conn = self.lock();
        let n = conn.execute(
            "DELETE FROM scenario_goals WHERE steam_id = ?1 AND scenario = ?2",
            params![steam_id, scenario],
        )?;
        Ok(n > 0)
    }

    /// Every target of one player, ordered by scenario name.
    pub fn scenario_goals(&self, steam_id: &str) -> Result<Vec<ScenarioGoal>> {
        let conn = self.lock();
        let mut stmt = conn.prepare(
            "SELECT scenario, target, deadline FROM scenario_goals
             WHERE steam_id = ?1 ORDER BY scenario",
        )?;
        let rows = stmt
            .query_map(params![steam_id], |row| {
                Ok(ScenarioGoal {
                    scenario: row.get(0)?,
                    target: row.get(1)?,
                    deadline: row.get(2)?,
                })
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Best score known for one scenario strictly before `before`: the higher
    /// of the all-time snapshot high (snapshots are high-water marks, so they
    /// always count as prior knowledge) and the best play before that instant.
    /// Used to tell a fresh goal crossing from an already-reached goal.
    pub fn scenario_best_before(
        &self,
        steam_id: &str,
        scenario: &str,
        before: DateTime<Utc>,
    ) -> Result<f64> {
        let conn = self.lock();
        let snapshot_best: f64 = conn.query_row(
            "SELECT COALESCE(MAX(ss.score), 0)
             FROM scenario_scores ss
             JOIN snapshots s ON s.id = ss.snapshot_id
             WHERE s.steam_id = ?1 AND ss.scenario = ?2",
            params![steam_id, scenario],
            |row| row.get(0),
        )?;
        let play_best: f64 = conn.query_row(
            "SELECT COALESCE(MAX(score), 0)
             FROM plays
             WHERE steam_id = ?1 AND scenario = ?2 AND played_at < ?3",
            params![steam_id, scenario, before.to_rfc3339()],
            |row| row.get(0),
        )?;
        Ok(snapshot_best.max(play_best))
    }

    /// Every scenario the player can build a custom bench from: distinct names
    /// from snapshots and local plays. Snapshot names carry the category the
    /// benchmark author used; play-only names get an empty category.
    pub fn known_scenarios(&self, steam_id: &str) -> Result<Vec<(String, String)>> {
        let conn = self.lock();
        let mut seen: std::collections::BTreeMap<String, String> = Default::default();
        let mut stmt = conn.prepare(
            "SELECT ss.scenario, ss.category
             FROM scenario_scores ss
             JOIN snapshots s ON s.id = ss.snapshot_id
             WHERE s.steam_id = ?1
             GROUP BY ss.scenario
             ORDER BY MAX(s.captured_at) DESC",
        )?;
        let rows = stmt
            .query_map(params![steam_id], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        for (scenario, category) in rows {
            seen.entry(scenario).or_insert(category);
        }
        let mut stmt = conn
            .prepare("SELECT DISTINCT scenario FROM plays WHERE steam_id = ?1 ORDER BY scenario")?;
        let rows = stmt
            .query_map(params![steam_id], |row| row.get::<_, String>(0))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        for scenario in rows {
            seen.entry(scenario).or_default();
        }
        Ok(seen.into_iter().collect())
    }

    // ----- scenario global boards (v0.5.0) --------------------------------

    /// The player's stored leaderboard position for one scenario, from the
    /// newest snapshot that contains it (0 when never seen).
    pub fn scenario_leaderboard_rank(&self, steam_id: &str, scenario: &str) -> Result<i64> {
        let conn = self.lock();
        let rank: Option<i64> = conn
            .query_row(
                "SELECT ss.leaderboard_rank
                 FROM scenario_scores ss
                 JOIN snapshots s ON s.id = ss.snapshot_id
                 WHERE s.steam_id = ?1 AND ss.scenario = ?2
                 ORDER BY s.captured_at DESC, ss.id DESC
                 LIMIT 1",
                params![steam_id, scenario],
                |row| row.get(0),
            )
            .optional()?;
        Ok(rank.unwrap_or(0))
    }

    /// Cached board size and the instant it was fetched.
    pub fn global_total(&self, scenario: &str) -> Result<Option<(u64, DateTime<Utc>)>> {
        let conn = self.lock();
        let row: Option<(i64, String)> = conn
            .query_row(
                "SELECT total, fetched_at FROM scenario_global WHERE scenario = ?1",
                params![scenario],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        row.map(|(total, fetched_at)| {
            let parsed = parse_rfc3339_column(1, &fetched_at)?;
            Ok((total as u64, parsed))
        })
        .transpose()
    }

    /// Remember a scenario's board size (callers decide when it is stale).
    pub fn put_global_total(&self, scenario: &str, total: u64) -> Result<()> {
        let conn = self.lock();
        conn.execute(
            "INSERT INTO scenario_global (scenario, total, fetched_at)
             VALUES (?1, ?2, ?3)
             ON CONFLICT(scenario) DO UPDATE SET total = ?2, fetched_at = ?3",
            params![scenario, total as i64, Utc::now().to_rfc3339()],
        )?;
        Ok(())
    }

    /// Full-backup export: every table as generic JSON rows (column names
    /// round-trip verbatim, so the dump documents the schema too).
    pub fn export_all(&self) -> Result<serde_json::Value> {
        let conn = self.lock();
        let tables = [
            "players",
            "snapshots",
            "scenario_scores",
            "plays",
            "favorites",
            "benchmarks_playing",
            "custom_benchmarks",
            "custom_bench_scenarios",
            "scenario_goals",
            "meta",
        ];
        let mut out = serde_json::Map::new();
        for table in tables {
            let mut stmt = conn.prepare(&format!("SELECT * FROM {table}"))?;
            let cols: Vec<String> = stmt.column_names().iter().map(|s| s.to_string()).collect();
            let mut rows_iter = stmt.query([])?;
            let mut rows: Vec<serde_json::Value> = Vec::new();
            while let Some(row) = rows_iter.next()? {
                let mut obj = serde_json::Map::new();
                for (i, col) in cols.iter().enumerate() {
                    let v = match row.get_ref(i)? {
                        rusqlite::types::ValueRef::Null => serde_json::Value::Null,
                        rusqlite::types::ValueRef::Integer(x) => serde_json::json!(x),
                        rusqlite::types::ValueRef::Real(x) => serde_json::json!(x),
                        rusqlite::types::ValueRef::Text(tx) => {
                            serde_json::json!(String::from_utf8_lossy(tx).to_string())
                        }
                        rusqlite::types::ValueRef::Blob(b) => {
                            serde_json::json!(String::from_utf8_lossy(b).to_string())
                        }
                    };
                    obj.insert(col.clone(), v);
                }
                rows.push(serde_json::Value::Object(obj));
            }
            out.insert(table.to_string(), serde_json::Value::Array(rows));
        }
        Ok(serde_json::Value::Object(out))
    }

    /// CSV export of the merged score series: one row per point with
    /// benchmark_id, scenario, category, captured_at, score, source.
    pub fn export_series_csv(&self, steam_id: &str) -> Result<String> {
        let mut lines: Vec<String> =
            vec!["benchmark_id,scenario,category,captured_at,score,source".to_string()];
        let bids: Vec<i64> = self
            .benchmarks_playing_rows(steam_id)?
            .into_iter()
            .map(|(bid, _, _)| bid)
            .collect();
        for bid in bids {
            let history = self.history(steam_id, bid)?;
            let Some(latest) = history.last() else {
                continue;
            };
            let mut seen: std::collections::HashSet<(String, String)> = Default::default();
            for row in &latest.scenarios {
                if !seen.insert((row.category.clone(), row.scenario.clone())) {
                    continue;
                }
                let series = crate::series::scenario_series(self, steam_id, bid, &row.scenario)?;
                for (at, score) in series {
                    lines.push(format!(
                        "{},{},{},{},{:.4},play",
                        bid,
                        csv_escape(&row.scenario),
                        csv_escape(&row.category),
                        at.to_rfc3339(),
                        score
                    ));
                }
            }
        }
        Ok(lines.join("\n"))
    }

    /// The player's favorited benchmark ids, pinned order (oldest first).
    pub fn favorites(&self, steam_id: &str) -> Result<Vec<i64>> {
        let conn = self.lock();
        let mut stmt = conn.prepare(
            "SELECT benchmark_id FROM favorites WHERE steam_id = ?1 ORDER BY created_at, benchmark_id",
        )?;
        let ids = stmt
            .query_map(params![steam_id], |r| r.get(0))?
            .collect::<std::result::Result<Vec<i64>, _>>()?;
        Ok(ids)
    }

    /// Insert or update a `benchmarks_playing` row (idempotent).
    pub fn upsert_played(
        &self,
        steam_id: &str,
        benchmark_id: i64,
        played: bool,
        last_checked: DateTime<Utc>,
    ) -> Result<()> {
        let conn = self.lock();
        conn.execute(
            "INSERT INTO benchmarks_playing (steam_id, benchmark_id, played, last_checked)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(steam_id, benchmark_id)
             DO UPDATE SET played = excluded.played, last_checked = excluded.last_checked",
            params![
                steam_id,
                benchmark_id,
                played as i64,
                last_checked.to_rfc3339()
            ],
        )?;
        Ok(())
    }

    /// Every benchmark id flagged played for a player, ascending.
    pub fn played_benchmarks(&self, steam_id: &str) -> Result<Vec<i64>> {
        let conn = self.lock();
        let mut stmt = conn.prepare(
            "SELECT benchmark_id FROM benchmarks_playing
             WHERE steam_id = ?1 AND played = 1 ORDER BY benchmark_id",
        )?;
        let ids = stmt
            .query_map(params![steam_id], |r| r.get(0))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(ids)
    }

    /// `benchmarks_playing` rows for a player ordered by last_checked (used by
    /// the sync engine's stale sweep).
    pub fn benchmarks_playing_rows(
        &self,
        steam_id: &str,
    ) -> Result<Vec<(i64, bool, DateTime<Utc>)>> {
        let conn = self.lock();
        let mut stmt = conn.prepare(
            "SELECT benchmark_id, played, last_checked FROM benchmarks_playing
             WHERE steam_id = ?1 ORDER BY benchmark_id",
        )?;
        let rows = stmt
            .query_map(params![steam_id], |row| {
                let checked: String = row.get(2)?;
                let last_checked = parse_rfc3339_column(2, &checked)?;
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, i64>(1)? != 0,
                    last_checked,
                ))
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Insert or update the player profile; `first_seen` is set on first
    /// insert and left untouched by updates.
    pub fn upsert_player(&self, profile: &PlayerProfile) -> Result<()> {
        let conn = self.lock();
        conn.execute(
            "INSERT INTO players (steam_id, persona, avatar_url, country, first_seen)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(steam_id) DO UPDATE SET
                persona = excluded.persona,
                avatar_url = excluded.avatar_url,
                country = excluded.country",
            params![
                profile.steam_id,
                profile.persona,
                profile.avatar_url,
                profile.country,
                Utc::now().to_rfc3339(),
            ],
        )?;
        Ok(())
    }

    /// Stored player profile if known.
    pub fn player(&self, steam_id: &str) -> Result<Option<PlayerProfile>> {
        let conn = self.lock();
        let result = conn
            .query_row(
                "SELECT steam_id, persona, avatar_url, country FROM players WHERE steam_id = ?1",
                params![steam_id],
                |r| {
                    Ok(PlayerProfile {
                        steam_id: r.get(0)?,
                        persona: r.get(1)?,
                        avatar_url: r.get(2)?,
                        country: r.get(3)?,
                    })
                },
            )
            .optional()?;
        Ok(result)
    }
}

fn history_inner(
    conn: &Connection,
    steam_id: &str,
    benchmark_id: i64,
) -> Result<Vec<StoredSnapshot>> {
    let mut stmt = conn.prepare(
        "SELECT id, captured_at, benchmark_progress, overall_rank
         FROM snapshots WHERE steam_id = ?1 AND benchmark_id = ?2
         ORDER BY captured_at, id",
    )?;
    let mut snaps = stmt
        .query_map(params![steam_id, benchmark_id], |row| {
            let captured: String = row.get(1)?;
            let captured_at = parse_rfc3339_column(1, &captured)?;
            Ok((
                row.get::<_, i64>(0)?,
                captured_at,
                row.get::<_, i64>(2)?,
                row.get::<_, i64>(3)?,
            ))
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    let mut out = Vec::with_capacity(snaps.len());
    for (id, captured_at, benchmark_progress, overall_rank) in snaps.drain(..) {
        out.push(StoredSnapshot {
            id,
            steam_id: steam_id.to_string(),
            benchmark_id,
            captured_at,
            benchmark_progress,
            overall_rank,
            scenarios: scenario_rows_from_conn(conn, id)?,
        });
    }
    Ok(out)
}

const SCHEMA_V1: &str = r#"BEGIN;
CREATE TABLE players (
    steam_id TEXT PRIMARY KEY,
    persona TEXT NOT NULL,
    avatar_url TEXT NOT NULL,
    country TEXT NOT NULL,
    first_seen TEXT NOT NULL
);
CREATE TABLE benchmarks_playing (
    steam_id TEXT NOT NULL,
    benchmark_id INTEGER NOT NULL,
    played INTEGER NOT NULL,
    last_checked TEXT NOT NULL,
    PRIMARY KEY (steam_id, benchmark_id)
);
CREATE TABLE snapshots (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    steam_id TEXT NOT NULL,
    benchmark_id INTEGER NOT NULL,
    captured_at TEXT NOT NULL /* RFC3339 */,
    benchmark_progress INTEGER NOT NULL,
    overall_rank INTEGER NOT NULL,
    UNIQUE (steam_id, benchmark_id, captured_at)
);
CREATE TABLE scenario_scores (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    snapshot_id INTEGER NOT NULL REFERENCES snapshots(id) ON DELETE CASCADE,
    scenario TEXT NOT NULL,
    category TEXT NOT NULL,
    score INTEGER NOT NULL,
    leaderboard_rank INTEGER NOT NULL,
    scenario_rank INTEGER NOT NULL,
    rank_maxes TEXT NOT NULL /* JSON array */,
    UNIQUE (snapshot_id, scenario, category)
);
CREATE TABLE plays (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    steam_id TEXT NOT NULL,
    scenario TEXT NOT NULL,
    played_at TEXT NOT NULL,
    score REAL NOT NULL,
    hit_count INTEGER NOT NULL,
    avg_fps REAL NOT NULL,
    csv_path TEXT NOT NULL UNIQUE,
    UNIQUE (steam_id, csv_path)
);
CREATE TABLE meta (
    key TEXT PRIMARY KEY,
    value TEXT NOT NULL
);
CREATE INDEX idx_snapshots_player ON snapshots(steam_id, benchmark_id, captured_at);
CREATE INDEX idx_scenario_scores_snapshot ON scenario_scores(snapshot_id);
CREATE INDEX idx_plays_player_scenario ON plays(steam_id, scenario);
COMMIT;"#;
