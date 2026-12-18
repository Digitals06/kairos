//! Kairos — KovaaK's Companion: Tauri v2 app shell + commands bridge.
//!
//! Every UI-facing operation is a `#[tauri::command]` backed by
//! `kovaaks-core`; the frontend never talks to the network or SQLite
//! directly. Offline-first: reads come from the local store; network
//! happens only in `resolve_profile` / `sync_now`.

use std::{collections::BTreeMap, path::PathBuf, time::Instant};

use serde::{Deserialize, Serialize};
use tauri::State;
use ts_rs::TS;

use kovaaks_core::{
    csv_ingest, metrics_for_benchmark, metrics_for_scenario_combined,
    rankdiff::RankChange,
    store::{CustomBenchRow, CustomScenarioRow, StoredSnapshot},
    types::{Difficulty, RankTier},
    EvxlClient, KovaaksClient, Registry, Store, SyncEngine, SyncReport,
};

use tauri::Manager;

mod instance;
mod jumplist;
mod stats_detect;
mod update_check;
mod watcher;

/// Meta key: JSON blob of app settings (stats dir override, sync interval).
const SETTINGS_KEY: &str = "settings";
/// Settings schema marker; see `AppState::load_settings`.
const SETTINGS_SCHEMA_KEY: &str = "settings_schema";
/// Meta key: stats `csv_seen` counter from the last ingest scan.
const INGEST_SEEN_KEY: &str = "ingest_stats_csv_seen";
/// Meta key: stats `csv_inserted` counter from the last ingest scan.
const INGEST_INSERTED_KEY: &str = "ingest_stats_csv_inserted";
/// Meta key: RFC3339 timestamp of the last successful `sync_now`.
const LAST_SYNCED_KEY: &str = "last_synced_at";
/// Sync staleness threshold (hours): rows older than this get re-probed on
/// every `sync_now` (and `force=true` re-probes everything regardless).
const SYNC_MAX_AGE_HOURS: u64 = 2;
/// Streak calendar window: six full weeks, so the heatmap lays out cleanly.
const CALENDAR_DAYS: u32 = 42;

// ---------------------------------------------------------------------------
// UI-facing DTOs (serde snake_case mirrors of the TypeScript interfaces in
// ui/src/lib/api.ts — the whole frontend reads snake_case fields; camelCase
// here once crashed every card render with `undefined.toLocaleString`).
// REGRESSION: dto_wire_format_is_snake_case guards this.
// ---------------------------------------------------------------------------
#[derive(TS)]
#[ts(export)]
/// One benchmark row on the overview grid.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct BenchmarkCard {
    pub benchmark_id: i64,
    pub benchmark_name: String,
    pub abbreviation: String,
    pub difficulty_name: String,
    pub rank: Option<RankTier>,
    pub benchmark_progress: i64,
    pub next_rank_name: Option<String>,
    pub next_rank_delta: Option<i64>,
    pub avg_score: f64,
    pub high_score: f64,
    pub avg_improvement_pct: Option<f64>,
    pub high_improvement_pct: Option<f64>,
    pub samples: usize,
    pub last_synced: Option<String>,
    /// Whether this benchmark is pinned to the top of the player's list.
    pub is_favorite: bool,
    /// Full snapshot history so the UI can draw sparklines without an N+1 of
    /// per-card detail calls (those starve the main thread on 70-card grids).
    pub snapshot_history: Vec<SnapshotPoint>,
    /// evxl-style benchmark types (Clicking, Tracking, …) from the registry's
    /// categories/subcategories — powers the overview type filter.
    pub benchmark_types: Vec<String>,
    /// The benchmark's single style (Static, Dynamic, Micro, …) when it is
    /// purely that style — style filter tabs only match pure benchmarks.
    /// None for multi-style benchmarks (they only match family tabs).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pure_type: Option<String>,
    /// Overview family fold: how many played difficulties this card aggregates
    /// (1 = single difficulty; >1 = the rank shown is the family's best).
    pub difficulty_count: u32,
    /// All played difficulties of the family, best-first; the UI unrolls
    /// these inside the card. Populated when difficulty_count > 1.
    pub variants: Vec<BenchmarkVariant>,
}

#[derive(TS)]
#[ts(export)]
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
/// One scenario row of a user-defined benchmark, with its author-supplied
/// thresholds and the player's resolved state.
pub struct CustomScenarioDto {
    pub scenario: String,
    pub category: String,
    /// The subcategory this scenario competes in.
    pub subcategory: String,
    /// Ascending thresholds, exactly `tier_names.len()` of them.
    pub thresholds: Vec<f64>,
    /// Best known score (snapshot or local play); 0 when never played.
    #[serde(default)]
    pub score: f64,
    /// 0 = below the first threshold, `n` = tier `n` reached.
    #[serde(default)]
    pub tier: u32,
    #[serde(default)]
    pub tier_name: Option<String>,
    #[serde(default)]
    pub next_threshold: Option<f64>,
    #[serde(default)]
    pub delta: Option<f64>,
}

#[derive(TS)]
#[ts(export)]
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
/// How one subcategory scored under the bench's rule.
pub struct CustomSubcategoryDto {
    pub subcategory: String,
    /// Scenarios that counted toward the rank in this subcategory.
    #[serde(default)]
    pub counted: Vec<String>,
    #[serde(default)]
    pub tier: u32,
    #[serde(default)]
    pub tier_name: Option<String>,
    /// Subcategory energy (0 when the rule does not use it).
    #[serde(default)]
    pub energy: f64,
}

#[derive(TS)]
#[ts(export)]
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
/// A user-defined benchmark: the wire shape both the builder and the read
/// commands use. `benchmark_id` is 0 for a new bench and negative for saved
/// ones (custom ids live in the negative space, away from KovaaK's ids).
pub struct CustomBenchDto {
    pub benchmark_id: i64,
    pub name: String,
    pub abbreviation: String,
    pub color: String,
    /// Per-tier hex colors, parallel to `tier_names`. Missing/empty entries
    /// fall back to `color`.
    #[serde(default)]
    pub tier_colors: Vec<String>,
    /// `"all"` (every scenario), `"top_n"` (top N per subcategory) or
    /// `"energy"` (harmonic mean of subcategory energies).
    pub rule: String,
    #[serde(default)]
    pub top_n: u32,
    /// Tier names, worst → best (1–12).
    pub tier_names: Vec<String>,
    pub scenarios: Vec<CustomScenarioDto>,
    /// Read-only, filled on read: bench rank index (0 = unranked).
    #[serde(default)]
    pub rank_index: u32,
    #[serde(default)]
    pub complete: bool,
    /// Read-only bench energy (harmonic mean under the energy rule).
    #[serde(default)]
    pub energy: f64,
    /// Read-only tier reached, for the card badge.
    #[serde(default)]
    pub rank: Option<RankTier>,
    /// Read-only name of the next tier, when one exists.
    #[serde(default)]
    pub next_rank_name: Option<String>,
    /// Read-only per-subcategory breakdown.
    #[serde(default)]
    pub subcategories: Vec<CustomSubcategoryDto>,
}

#[derive(TS)]
#[ts(export)]
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
/// Builder preview over the real rank rule (`kovaaks_core::custom::rank_custom`),
/// so the chip in the custom-bench form can never drift from what a save will
/// actually produce. `rank` 0 = unranked — also the fallback shape while the
/// draft is invalid (mid-edit), in which case `subcategories` still counts the
/// distinct non-empty subcategories entered so far.
pub struct CustomBenchPreviewDto {
    /// Bench rank index into `tier_names` (0 = unranked).
    pub rank: u32,
    /// Bench energy (harmonic mean under the energy rule; 0 otherwise).
    pub energy: f64,
    /// Distinct subcategories the draft spans.
    pub subcategories: u32,
}

#[derive(TS)]
#[ts(export)]
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "snake_case")]
/// A scenario's position on its public global board.
pub struct ScenarioGlobalDto {
    /// 1-based leaderboard position (0 = never on the board).
    pub rank: i64,
    /// Entries on the board (the percentile denominator).
    pub total: u64,
    /// `100 * rank / total` — smaller is better.
    pub percentile: f64,
}

#[derive(TS)]
#[ts(export)]
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "snake_case")]
/// One personal scenario target (v0.6.0) with its computed state.
pub struct ScenarioGoalDto {
    /// Scenario name, verbatim (goals never inherit across difficulties).
    pub scenario: String,
    /// Target score in display units.
    pub target: f64,
    /// The player's best known score (snapshots + local plays) in display
    /// units — the same source as `done`.
    pub best: f64,
    /// `YYYY-MM-DD` deadline, or null when the goal has none.
    pub deadline: Option<String>,
    /// The player's best known score (snapshots + local plays) meets the target.
    pub done: bool,
    /// Whole days from today to the deadline (negative = overdue); null when
    /// no deadline is set.
    pub days_left: Option<i64>,
}

#[derive(TS)]
#[ts(export)]
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "snake_case")]
/// Result of exporting a custom bench: the shareable JSON plus the file the
/// backend dropped in Documents.
pub struct ExportBenchDto {
    pub path: String,
    pub json: String,
}

#[derive(TS)]
#[ts(export)]
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "snake_case")]
/// Result of importing a custom bench: the saved bench plus any scenario that
/// had to be dropped (unknown to this player, or missing thresholds).
pub struct ImportBenchDto {
    pub bench: CustomBenchDto,
    pub warnings: Vec<String>,
}

#[derive(TS)]
#[ts(export)]
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "snake_case")]
/// One row of the scenario picker.
pub struct ScenarioChoiceDto {
    pub scenario: String,
    /// Author category from the newest snapshot ("" for play-only scenarios).
    pub category: String,
    /// Best known score, `None` when never played.
    pub score: Option<f64>,
}

#[derive(TS)]
#[ts(export)]
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
/// One scenario row prefilled by the "start from a registry benchmark" preset.
pub struct PresetScenarioDto {
    pub scenario: String,
    /// Author category from the benchmark's newest local snapshot.
    pub category: String,
    /// Grouping used as the custom bench subcategory (the author category;
    /// the registry asset does not map scenarios to subcategory names).
    pub subcategory: String,
    /// The scenario's registry ladder, verbatim.
    pub thresholds: Vec<f64>,
    /// Best known score at preset time (display only).
    pub score: f64,
}

#[derive(TS)]
#[ts(export)]
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
/// Editable starting point for a custom bench, built from a registry
/// benchmark's newest local snapshot + its official tier metadata.
pub struct BenchPresetDto {
    pub benchmark_id: i64,
    pub name: String,
    pub abbreviation: String,
    pub color: String,
    pub tier_names: Vec<String>,
    pub tier_colors: Vec<String>,
    pub scenarios: Vec<PresetScenarioDto>,
    /// Scenarios dropped because their local ladder did not match the tier
    /// count (never guessed).
    #[serde(default)]
    pub warnings: Vec<String>,
}

#[derive(TS)]
#[ts(export)]
/// One difficulty of a folded family card.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct BenchmarkVariant {
    pub benchmark_id: i64,
    pub difficulty_name: String,
    pub rank: Option<RankTier>,
    /// difficulty's tier ladder for rung bars in the overview unroll.
    pub tier_names: Vec<String>,
    /// achieved tier index (0-based, -1 unranked).
    pub current_rank: i64,
    /// Grind summary for this difficulty: cheapest single-scenario flips to
    /// the next tier, or plan steps when no single run flips it. 0 when
    /// the tier is complete or the difficulty is unranked.
    pub runs_to_next: u32,
    /// True when the difficulty's grind engine reports a plateaued state.
    pub plateaued: bool,
}
#[derive(TS)]
#[ts(export)]
/// Phase-2 grind chip payload: the slow grind-engine summary for one
/// difficulty, computed after the overview grid has painted (see
/// `grind_overview`).
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "snake_case")]
pub struct GrindChipDto {
    pub benchmark_id: i64,
    pub runs_to_next: u32,
    pub plateaued: bool,
}
#[derive(TS)]
#[ts(export)]
/// One scenario row in the benchmark detail view.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct ScenarioRank {
    pub scenario: String,
    pub score: i64,
    pub leaderboard_rank: i64,
    pub tier: Option<RankTier>,
    /// 1-based achieved tier index from the API (0 = unplayed).
    pub scenario_rank: i64,
    /// This scenario's tier thresholds (display units), ascending.
    pub rank_maxes: Vec<f64>,
}
#[derive(TS)]
#[ts(export)]
/// Wire DTO for the grind-next panel.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GrindTargetDto {
    pub scenario: String,
    pub current_score: i64,
    pub target_score: i64,
    pub delta: i64,
    /// Ladder rungs between current and target (1 = a single-tier step).
    pub rungs_crossed: u32,
    /// Consistency (CV σ/μ over the recent merged series; None without data).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cv: Option<f64>,
    /// No new personal best for ≥ PLATEAU_DAYS with enough samples.
    #[serde(default)]
    pub plateaued: bool,
}
#[derive(Debug, Clone, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct GrindNextDto {
    pub current_rank: String,
    pub next_rank: String,
    /// True when the benchmark already sits at the top of its ladder.
    pub complete: bool,
    pub targets: Vec<GrindTargetDto>,
    /// Step-by-step plan when no single scenario can flip the rank; together
    /// the steps reach the next rank. Empty when `targets` is non-empty.
    pub plan: Vec<GrindTargetDto>,
}

/// Where a chart series' points came from — wire form of
/// [`kovaaks_core::metrics::ScenarioSeriesSource`]. Serialized lowercase so
/// the frontend contract is unchanged ("snapshot" | "local").
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export)]
#[serde(rename_all = "lowercase")]
pub enum ScenarioHistorySource {
    Snapshot,
    Local,
}
#[derive(TS)]
#[ts(export)]
/// One scenario's score history across snapshots (per-scenario trends).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct ScenarioHistorySeries {
    pub scenario: String,
    pub category: String,
    /// "snapshot" (synced scores) or "local" (CSV plays — no synced score).
    pub source: ScenarioHistorySource,
    pub points: Vec<ScenarioHistoryPoint>,
    /// Running-high progression: one point per PB (chronological).
    pub pb_points: Vec<ScenarioHistoryPoint>,
    /// Plateau/CV summary for the whole series (see kovaaks consistency).
    pub plateau: PlateauInfo,
}
#[derive(TS)]
#[ts(export)]
/// Plateau state for a scenario series.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct PlateauInfo {
    pub days_since_pb: f64,
    pub plateaued: bool,
    /// Coefficient of variation over the recent window (0..~1).
    pub cv: f64,
    pub best: f64,
}
#[derive(TS)]
#[ts(export)]
/// One (time, score) point of a scenario's history.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct ScenarioHistoryPoint {
    pub captured_at: String,
    pub score: i64,
    /// True when this run came from a local CSV play (magenta dot on the
    /// chart); false for a synced snapshot entry.
    pub from_play: bool,
}
#[derive(TS)]
#[ts(export)]
/// One category row in the benchmark detail view.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct CategoryCard {
    pub name: String,
    pub progress: i64,
    pub rank_tier: Option<RankTier>,
}
#[derive(TS)]
#[ts(export)]
/// One snapshot-history point.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct SnapshotPoint {
    pub captured_at: String,
    pub benchmark_progress: i64,
}
#[derive(TS)]
#[ts(export)]
/// One CSV play point.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct PlayPoint {
    /// Scenario this play belongs to (scoped chart underlay).
    pub scenario: String,
    pub played_at: String,
    pub score: f64,
}
#[derive(TS)]
#[ts(export)]
/// Full detail for one benchmark: card + snapshot history + CSV plays +
/// scenario tiers + per-category progress from the newest snapshot.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct BenchmarkDetail {
    pub card: BenchmarkCard,
    pub snapshot_history: Vec<SnapshotPoint>,
    pub plays: Vec<PlayPoint>,
    pub scenario_ranks: Vec<ScenarioRank>,
    pub categories: Vec<CategoryCard>,
    /// Per-scenario score history across snapshots (scenario-scoped trends).
    pub scenario_history: Vec<ScenarioHistorySeries>,
    /// The difficulty's rank ladder (name + color, worst → best) for the
    /// evxl-style per-tier threshold matrix.
    pub rank_tiers: Vec<RankTier>,
    /// Per-scenario improvement metrics (avg/high/improvement from CSV plays),
    /// keyed by scenario name — powers the stat cards when a scenario is
    /// selected in the chart picker.
    pub scenario_metrics: std::collections::BTreeMap<String, kovaaks_core::Metrics>,
}
#[derive(TS)]
#[ts(export)]
/// Counters from the last CSV ingest scan + last sync time.
///
/// `last_synced_at` is an additive extension of the planned shape; the
/// overview top bar uses it for the last-synced display and the 12h stale
/// badge without a dedicated extra command.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "snake_case")]
pub struct IngestStatus {
    pub csv_seen: u64,
    pub csv_inserted: u64,
    pub last_synced_at: Option<String>,
}
#[derive(TS)]
#[ts(export)]
/// Wire mirror of `kovaaks_core::SyncReport` (core types stay serde-free
/// of UI concerns; core's struct does not derive Serialize).
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "snake_case")]
pub struct SyncReportDto {
    pub ok: usize,
    pub failed: usize,
    pub errors: Vec<String>,
}

impl From<SyncReport> for SyncReportDto {
    fn from(r: SyncReport) -> Self {
        Self {
            ok: r.ok,
            failed: r.failed,
            errors: r.errors,
        }
    }
}
#[derive(TS)]
#[ts(export)]
/// Wire mirror of `kovaaks_core::weekly::WeeklyReport`.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "snake_case")]
pub struct WeeklyReportDto {
    pub since: String,
    pub days_played: u32,
    pub plays: u32,
    pub scenarios_played: u32,
    pub pb_events: u32,
    pub scored_seconds: f64,
    pub current_streak: u32,
    pub xp: u64,
    pub level_name: String,
    pub level: u32,
    pub level_progress_pct: u32,
    pub level_steps: Vec<LevelStepDto>,
    pub plays_per_day: [u32; 7],
    pub improvements: Vec<ImprovementRowDto>,
    pub rank_changes: Vec<RankChangeDto>,
}
/// One day of the streak calendar heatmap (dense window, zero-filled).
#[derive(TS)]
#[ts(export)]
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "snake_case")]
pub struct PlayDayDto {
    /// UTC calendar day, `YYYY-MM-DD`.
    pub date: String,
    /// Plays ingested that day (0 for a rest day).
    pub plays: u32,
}
#[derive(TS)]
#[ts(export)]
/// Six-week play calendar for the streak heatmap. `days` is oldest-first and
/// always ends today, with missing days already zero-filled.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "snake_case")]
pub struct PlaysCalendarDto {
    pub days: Vec<PlayDayDto>,
}

#[derive(TS)]
#[ts(export)]
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "snake_case")]
pub struct ImprovementRowDto {
    pub scenario: String,
    pub benchmark_id: i64,
    pub delta: f64,
    pub trend: i8,
    pub pb_this_week: bool,
}
#[derive(TS)]
#[ts(export)]
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "snake_case")]
pub struct RankChangeDto {
    pub benchmark_id: i64,
    pub benchmark: String,
    pub from: String,
    pub to: String,
}
#[derive(TS)]
#[ts(export)]
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "snake_case")]
pub struct LevelStepDto {
    pub name: String,
    pub threshold: u64,
}

impl From<kovaaks_core::weekly::WeeklyReport> for WeeklyReportDto {
    fn from(r: kovaaks_core::weekly::WeeklyReport) -> Self {
        Self {
            since: r.since.to_rfc3339(),
            days_played: r.days_played,
            plays: r.plays,
            scenarios_played: r.scenarios_played,
            pb_events: r.pb_events,
            scored_seconds: r.scored_seconds,
            current_streak: r.current_streak,
            xp: r.xp,
            level_name: r.level_name,
            level: r.level,
            level_progress_pct: r.level_progress_pct,
            level_steps: r
                .level_steps
                .into_iter()
                .map(|(name, threshold)| LevelStepDto { name, threshold })
                .collect(),
            plays_per_day: r.plays_per_day,
            improvements: r
                .improvements
                .into_iter()
                .map(|i| ImprovementRowDto {
                    scenario: i.scenario,
                    benchmark_id: i.benchmark_id,
                    delta: i.delta,
                    trend: i.trend,
                    pb_this_week: i.pb_this_week,
                })
                .collect(),
            rank_changes: r
                .rank_changes
                .into_iter()
                .map(|(bid, name, from, to)| RankChangeDto {
                    benchmark_id: bid,
                    benchmark: name,
                    from,
                    to,
                })
                .collect(),
        }
    }
}
#[derive(TS)]
#[ts(export)]
/// Wire mirror of `kovaaks_core::dashboard::FamilyRow` rollup.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "snake_case")]
pub struct DashboardFamiliesDto {
    pub families: Vec<FamilyRowDto>,
}
#[derive(TS)]
#[ts(export)]
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "snake_case")]
pub struct FamilyRowDto {
    pub benchmark_name: String,
    pub color: String,
    pub categories: Vec<String>,
    pub difficulties: Vec<FamilyDiffDto>,
}
#[derive(TS)]
#[ts(export)]
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "snake_case")]
pub struct FamilyDiffDto {
    pub difficulty_name: String,
    pub kovaaks_id: i64,
    pub current_rank: i64,
    pub current_tier: String,
    pub tier_names: Vec<String>,
    pub series: Vec<(String, String)>,
    pub benchmark_progress: i64,
}
#[derive(TS)]
#[ts(export)]
/// App settings (persisted as a JSON blob in the store's meta table).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case", default)]
pub struct AppSettings {
    /// Stats dir override; empty string = auto-detect (default Steam path).
    pub stats_dir: String,
    /// Background sync interval in hours (0 = only manual sync).
    pub sync_interval_hours: u64,
    /// Closing the window keeps Kairos in the tray (session-workflow mode).
    pub close_to_tray: bool,
    /// The tray offers a one-click KovaaK's launch (deep-link, no param).
    pub launch_with_kovaaks: bool,
    /// Look up each scenario's global board position. Off by default: this is
    /// the only feature that talks to KovaaK's beyond your own scores.
    #[serde(default)]
    pub show_global_percentiles: bool,
    /// Ask GitHub once a day (and on the manual Check now) whether a newer
    /// release exists. On by default; opt out stops all automatic checks.
    #[serde(default = "default_true")]
    pub update_check_enabled: bool,
}

fn default_true() -> bool {
    true
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            stats_dir: String::new(),
            sync_interval_hours: 6,
            close_to_tray: false,
            launch_with_kovaaks: true,
            show_global_percentiles: false,
            update_check_enabled: true,
        }
    }
}

// ---------------------------------------------------------------------------
// Ladder / rank estimation helpers
// ---------------------------------------------------------------------------

/// Ascending, deduplicated i64 view of a snapshot row's stored `rank_maxes`.
fn ladder_from_rows(rank_maxes: &[f64]) -> Vec<i64> {
    let mut maxes: Vec<i64> = rank_maxes.iter().map(|m| *m as i64).collect();
    maxes.sort_unstable();
    maxes.dedup();
    maxes
}

/// Overall rank ladder estimated from the latest snapshot.
///
/// The webapp-backend only publishes per-category ladders (`rank_maxes`);
/// the overall aggregation lives server-side. Because category progress is
/// additive, the elementwise sum of the per-category ladders is a faithful
/// overall estimate whenever every category publishes the same tier count;
/// otherwise fall back to the longest single ladder. Deltas computed on
/// this ladder are estimates, refined in Task 3.x with live rank payloads.
fn overall_ladder(snapshot: Option<&StoredSnapshot>) -> Vec<i64> {
    let Some(snap) = snapshot else {
        return Vec::new();
    };
    let mut per_category: BTreeMap<&str, Vec<i64>> = BTreeMap::new();
    for row in &snap.scenarios {
        per_category
            .entry(row.category.as_str())
            .or_insert_with(|| ladder_from_rows(&row.rank_maxes));
    }
    let ladders: Vec<Vec<i64>> = per_category.into_values().collect();
    if ladders.is_empty() {
        return Vec::new();
    }
    let first_len = ladders[0].len();
    if first_len > 0 && ladders.iter().all(|l| l.len() == first_len) {
        (0..first_len)
            .map(|i| ladders.iter().map(|l| l[i]).sum())
            .collect()
    } else {
        ladders
            .iter()
            .max_by_key(|l| l.len())
            .map(|l| (*l).clone())
            .unwrap_or_default()
    }
}

/// Next tier + remaining delta: the minimum ladder threshold strictly above
/// `progress`; the tier name comes from the difficulty ladder at that index.
/// No threshold above progress (top tier) or no data → `(None, None)`.
fn next_rank_from_ladder(
    progress: i64,
    ladder: &[i64],
    difficulty: &Difficulty,
) -> (Option<String>, Option<i64>) {
    match ladder.iter().enumerate().find(|&(_, &t)| t > progress) {
        Some((idx, &threshold)) => {
            let name = difficulty.rank_colors.get(idx).map(|t| t.name.clone());
            (name, Some(threshold - progress))
        }
        None => (None, None),
    }
}

// ---------------------------------------------------------------------------
// App state
// ---------------------------------------------------------------------------

/// Shared app state handed to every command. The async runtime is Tauri's
/// global `tauri::async_runtime` (tokio multi-thread), so no handle field
/// is needed; `Store` is `Clone` (connection behind a mutex) and `Send + Sync`.
#[derive(Clone)]
pub struct AppState {
    pub store: Store,
    pub registry: &'static Registry,
    pub evxl: EvxlClient,
    /// Weekly-report cache: (generated-at instant, payload). The command
    /// rebuilds after 10 minutes; navigating in/out of benchmarks reuses it.
    pub weekly_cache: std::sync::Arc<
        std::sync::Mutex<Option<(std::time::Instant, kovaaks_core::weekly::WeeklyReport)>>,
    >,
    /// Benchmark the shell was asked to open from a launch flag or the jump
    /// list. The overview consumes it once it has loaded (a second-instance
    /// event may arrive before the webview registers its listener).
    pub pending_open_benchmark: std::sync::Arc<std::sync::Mutex<Option<i64>>>,
}

impl AppState {
    /// Current player profile, if connected.
    fn profile(&self) -> kovaaks_core::Result<Option<kovaaks_core::types::PlayerProfile>> {
        match self.store.get_meta("steam_id")? {
            Some(id) if !id.is_empty() => self.store.player(&id),
            _ => Ok(None),
        }
    }

    /// Settings JSON blob from meta (defaults when absent or corrupt).
    ///
    /// Schema 2: close-to-tray became opt-in. Installs from v0.4.0/v0.5.0
    /// stored `close_to_tray: true` without ever asking, so closing the window
    /// looked like "the app won't quit". One migration turns that off; the
    /// setting stays available and whatever the user picks afterwards sticks.
    fn load_settings(&self) -> AppSettings {
        let mut settings: AppSettings = self
            .store
            .get_meta(SETTINGS_KEY)
            .ok()
            .flatten()
            .and_then(|raw| serde_json::from_str(&raw).ok())
            .unwrap_or_default();
        if self.settings_schema() < 2 {
            settings.close_to_tray = false;
            let _ = self.save_settings(&settings);
            let _ = self.store.set_meta(SETTINGS_SCHEMA_KEY, "2");
        }
        settings
    }

    /// Settings schema version (0 when this install predates the marker).
    fn settings_schema(&self) -> u32 {
        self.store
            .get_meta(SETTINGS_SCHEMA_KEY)
            .ok()
            .flatten()
            .and_then(|v| v.parse().ok())
            .unwrap_or(0)
    }

    /// Persist settings and stamp the current schema.
    fn save_settings(&self, settings: &AppSettings) -> Result<(), String> {
        let json = serde_json::to_string(settings).map_err(|e| e.to_string())?;
        self.store
            .set_meta(SETTINGS_KEY, &json)
            .map_err(|e| e.to_string())?;
        self.store
            .set_meta(SETTINGS_SCHEMA_KEY, "2")
            .map_err(|e| e.to_string())
    }

    /// Resolve the active stats dir: settings override -> auto-detection ->
    /// default path (see `stats_detect::resolve_stats_dir`). The same
    /// resolver backs `run_csv_scan`, so scan and watcher never diverge.
    pub(crate) fn stats_dir(&self) -> PathBuf {
        let settings = self.load_settings();
        crate::stats_detect::resolve_stats_dir(Some(settings.stats_dir.as_str()))
    }
}

/// Rebuild the Windows taskbar jump list from the player's favorites.
/// Log-and-ignore: a shell failure never interrupts startup or a favorite
/// toggle.
fn refresh_jump_list(state: &AppState) {
    let Ok(Some(profile)) = state.profile() else {
        return;
    };
    let Ok(favorites) = state.store.favorites(&profile.steam_id) else {
        return;
    };
    let custom = if favorites.iter().any(|id| *id < 0) {
        state
            .store
            .custom_benches(&profile.steam_id)
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    let mut labeled: Vec<(i64, String)> = Vec::new();
    for id in favorites {
        let title = if id < 0 {
            custom
                .iter()
                .find(|row| -row.id == id)
                .map(|row| row.name.clone())
        } else {
            state
                .registry
                .by_id(id as u64)
                .map(|(bench, difficulty)| format!("{} - {}", bench.name, difficulty.name))
        };
        if let Some(title) = title {
            labeled.push((id, title));
        }
    }
    let items = jumplist::favorite_jump_items(&labeled);
    let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("kairos.exe"));
    jumplist::refresh(&exe, &items);
}

/// Bring the main window to the foreground (second-instance launch).
pub(crate) fn focus_main_window(app: &tauri::AppHandle) {
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.show();
        let _ = window.unminimize();
        let _ = window.set_focus();
    }
}

/// Execute a launch flag (`--launch-kovaaks` / `--open-benchmark <id>`).
pub(crate) fn perform_launch(app: &tauri::AppHandle, action: instance::LaunchAction) {
    match instance::route_launch(&action) {
        instance::LaunchRoute::OpenKovaaks => open_url(&kovaaks_open_uri()),
        instance::LaunchRoute::ShowBenchmark(id) => {
            focus_main_window(app);
            if let Ok(mut pending) = app.state::<AppState>().pending_open_benchmark.lock() {
                *pending = Some(id);
            }
            use tauri::Emitter;
            let _ = app.emit("open-benchmark", id);
        }
    }
}

/// A later launch (`kairos.exe <flags>`) handed its arguments to us: show
/// the window first, then perform the requested action.
pub(crate) fn dispatch_instance_action(
    app: &tauri::AppHandle,
    action: Option<instance::LaunchAction>,
) {
    focus_main_window(app);
    if let Some(action) = action {
        perform_launch(app, action);
    }
}

/// SQLite DB path: `%LOCALAPPDATA%\kairos\store.db` (dir created).
/// First launch after the rename carries the legacy
/// `%LOCALAPPDATA%\kovaaks-companion\store.db` forward (history + favorites),
/// so the rename never orphans player data. A failed move falls back to a
/// fresh DB rather than refusing to start.
fn db_path() -> PathBuf {
    let base = std::env::var("LOCALAPPDATA").map_or_else(
        |_| {
            std::env::var("USERPROFILE")
                .map(|h| PathBuf::from(h).join("AppData").join("Local"))
                .unwrap_or_else(|_| PathBuf::from("."))
        },
        PathBuf::from,
    );
    let dir = base.join("kairos");
    let _ = std::fs::create_dir_all(&dir);
    let db = dir.join("store.db");
    if !db.exists() {
        let legacy = base.join("kovaaks-companion").join("store.db");
        if legacy.exists() {
            let _ = std::fs::rename(&legacy, &db);
        }
    }
    db
}

/// CSV ingest scan (forward-only from the stored first-run cutoff). Tolerates
/// a missing KovaaK's install — scan errors land on stderr and the counters
/// stay at their previous values. Runs without a profile as a no-op; called
/// again from `resolve_profile` once a player is connected. Resolves the dir
/// through `stats_detect::resolve_stats_dir` (settings override -> detection
/// -> default), the same contract the watcher uses.
pub(crate) fn run_csv_scan(store: &Store) -> Option<(usize, usize)> {
    let steam_id = match store.get_meta("steam_id") {
        Ok(Some(id)) if !id.is_empty() => id,
        _ => return None,
    };
    let settings: Option<AppSettings> = store
        .get_meta(SETTINGS_KEY)
        .ok()
        .flatten()
        .and_then(|raw| serde_json::from_str(&raw).ok());
    let dir =
        crate::stats_detect::resolve_stats_dir(settings.as_ref().map(|s| s.stats_dir.as_str()));
    let cutoff = match csv_ingest::ensure_cutoff(store) {
        Ok(c) => c,
        Err(_) => return None,
    };
    let report = csv_ingest::scan_dir(&dir, cutoff, store, &steam_id);
    let _ = store.set_meta(INGEST_SEEN_KEY, &report.seen.to_string());
    let _ = store.set_meta(INGEST_INSERTED_KEY, &report.inserted.to_string());
    for e in report.errors.iter().take(5) {
        eprintln!("csv ingest: {e}");
    }
    Some((report.seen, report.inserted))
}

/// Ingest counters for the DTO, read back from the stored meta.
fn ingest_status_from(store: &Store) -> IngestStatus {
    let meta_num = |key: &str| -> u64 {
        store
            .get_meta(key)
            .ok()
            .flatten()
            .and_then(|v| v.parse().ok())
            .unwrap_or(0)
    };
    IngestStatus {
        csv_seen: meta_num(INGEST_SEEN_KEY),
        csv_inserted: meta_num(INGEST_INSERTED_KEY),
        last_synced_at: store.get_meta(LAST_SYNCED_KEY).ok().flatten(),
    }
}

/// Steam runs KovaaK's via the deep-link scheme documented in KovaaK's 3.0.0
/// (jump-to-scenario, spaces percent-encoded).
fn kovaaks_scenario_uri(scenario: &str) -> String {
    format!(
        "steam://run/824270/?action=jump-to-scenario;name={}",
        scenario.replace(' ', "%20")
    )
}

/// Playlists deep-link the same way (KovaaK's 3.0.0 patch notes).
fn kovaaks_playlist_uri(sharecode: &str) -> String {
    format!("steam://run/824270/?action=jump-to-playlist;sharecode={sharecode}")
}

/// Plain "run the game" link for the tray's Launch KovaaK's item (no
/// action parameter: KovaaK's lands on its main screen).
fn kovaaks_open_uri() -> String {
    "steam://run/824270/".to_string()
}

/// Tray menu item ids.
///
/// These MUST be set explicitly: `MenuItemBuilder::new(text)` leaves the id to
/// muda, which assigns a counter ("0", "1", …) — so a handler matching on the
/// label silently never fires and every tray item becomes a no-op (the v0.5.0
/// "Quit does nothing" bug).
#[doc(hidden)]
pub const TRAY_SHOW: &str = "tray-show";
#[doc(hidden)]
pub const TRAY_LAUNCH: &str = "tray-launch";
#[doc(hidden)]
pub const TRAY_QUIT: &str = "tray-quit";

/// What one tray menu event should do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TrayAction {
    Show,
    Launch,
    Quit,
    Ignore,
}

/// Route a menu id to its action. Kept pure so the id wiring is testable
/// without a native menu.
fn tray_action(id: &str) -> TrayAction {
    match id {
        TRAY_SHOW => TrayAction::Show,
        TRAY_LAUNCH => TrayAction::Launch,
        TRAY_QUIT => TrayAction::Quit,
        _ => TrayAction::Ignore,
    }
}

/// Build the tray menu. Extracted from `run()` so a test can assert the item
/// ids: muda hands out numeric ids when a builder has none, and that silently
/// kills every menu item (see [`TRAY_QUIT`]).
#[doc(hidden)]
pub fn build_tray_menu<R: tauri::Runtime, M: tauri::Manager<R>>(
    manager: &M,
    include_launch: bool,
) -> tauri::Result<tauri::menu::Menu<R>> {
    use tauri::menu::{MenuBuilder, MenuItemBuilder};
    let show = MenuItemBuilder::with_id(TRAY_SHOW, "Show Kairos").build(manager)?;
    let mut menu = MenuBuilder::new(manager).item(&show);
    if include_launch {
        let launch = MenuItemBuilder::with_id(TRAY_LAUNCH, "Launch KovaaK's").build(manager)?;
        menu = menu.item(&launch);
    }
    let quit = MenuItemBuilder::with_id(TRAY_QUIT, "Quit").build(manager)?;
    menu.separator().item(&quit).build()
}

/// Open a URL through the OS shell (Windows: hidden cmd relay).
fn open_url(url: &str) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let _ = std::process::Command::new("cmd")
            .args(["/C", "start", "", url])
            .creation_flags(0x08000000) // CREATE_NO_WINDOW
            .spawn();
    }
    #[cfg(not(windows))]
    {
        let _ = std::process::Command::new("xdg-open").arg(url).spawn();
    }
}

/// Smart sync shared by the `sync_now` command and the watcher's quiet
/// post-session path: scan local CSVs first, then discover played benchmarks
/// and probe only rows older than the max-age window (`deep` forces the full
/// sweep; new local plays also force it). Stamps `last_synced_at` on success.
/// `label` prefixes the stderr timing line so the two call sites stay
/// distinguishable in logs.
pub(crate) async fn run_smart_sync(
    store: Store,
    registry: &'static Registry,
    steam_id: String,
    stats_dir: PathBuf,
    deep: bool,
    label: &str,
) -> Result<SyncReportDto, String> {
    let started = Instant::now();
    let source = KovaaksClient::new().map_err(|e| e.to_string())?;
    let engine = SyncEngine::new(store.clone(), source, registry);
    // Smart sync: scan local CSVs FIRST. New plays mean any benchmark
    // might have changed → full sweep. No new plays → only rows not
    // checked within the max-age window are re-probed (saves ~200
    // probes per routine sync; the 2h max-age still catches remote-only
    // rank changes).
    let scan = match csv_ingest::ensure_cutoff(&store) {
        Ok(cutoff) => Some(csv_ingest::scan_dir(&stats_dir, cutoff, &store, &steam_id)),
        Err(_) => None,
    };
    if let Some(scan) = &scan {
        let _ = store.set_meta(INGEST_SEEN_KEY, &scan.seen.to_string());
        let _ = store.set_meta(INGEST_INSERTED_KEY, &scan.inserted.to_string());
    }
    let new_plays = scan.as_ref().map(|s| s.inserted).unwrap_or(0);
    // Launch sync (deep off): probe only benchmarks the player already has
    // rows for — the old full major-family registry sweep (hundreds of
    // probes at 4/s) was the app's launch-time cost. Deep runs keep the
    // full sweep (that's how new families are discovered).
    let discovery = if deep {
        engine
            .discover(&steam_id, true)
            .await
            .map_err(|e| e.to_string())?
    } else {
        engine
            .discover_played(&steam_id)
            .await
            .map_err(|e| e.to_string())?
    };
    let stale = engine
        .sync_stale(&steam_id, SYNC_MAX_AGE_HOURS, deep || new_plays > 0)
        .await
        .map_err(|e| e.to_string())?;
    let report = SyncReportDto {
        ok: discovery.ok + stale.ok,
        failed: discovery.failed + stale.failed,
        errors: discovery.errors.into_iter().chain(stale.errors).collect(),
    };

    let _ = store.set_meta(LAST_SYNCED_KEY, &chrono::Utc::now().to_rfc3339());
    eprintln!(
        "{label}: ok={} failed={} in {:?}",
        report.ok,
        report.failed,
        started.elapsed()
    );
    Ok(report)
}

pub mod commands {
    use super::*;

    /// The one profile gate: profile result in, SteamID or the canonical
    /// error out. Pure (no `AppState`) so the error contract is unit-testable.
    /// Error strings are UI-visible and must not drift: store errors propagate
    /// via `to_string()`, a missing profile is exactly "no profile connected".
    pub(crate) fn require_steam_id(
        profile: kovaaks_core::Result<Option<kovaaks_core::types::PlayerProfile>>,
    ) -> Result<String, String> {
        profile
            .map_err(|e| e.to_string())?
            .map(|p| p.steam_id)
            .ok_or_else(|| "no profile connected".to_string())
    }

    /// Every profile-gated command resolves its SteamID through here.
    fn steam_id_of(state: &AppState) -> Result<String, String> {
        require_steam_id(state.profile())
    }

    /// Join a `spawn_blocking` future, naming it in the join-error string.
    /// The `{name} join error: ...` contract is UI-visible; callers pass the
    /// same names they always used ("grind_overview", "weekly", ...).
    async fn run_blocking<F, T>(name: &'static str, fut: F) -> Result<T, String>
    where
        F: FnOnce() -> T + Send + 'static,
        T: Send + 'static,
    {
        tauri::async_runtime::spawn_blocking(fut)
            .await
            .map_err(|e| format!("{name} join error: {e}"))
    }

    /// Quit the app for real (the tray's Quit goes through the same call).
    /// Exposed to the UI so a visible "Quit" is always reachable.
    #[tauri::command]
    pub fn quit_app(app: tauri::AppHandle) {
        app.exit(0);
    }

    // ---------------------------------------------------------------------------
    // Commands
    // ---------------------------------------------------------------------------

    /// Resolve a SteamID64 / vanity URL / profile URL via evxl and persist it
    /// (players table + `steam_id` meta), then kick the CSV scan for this player.
    #[tauri::command]
    pub async fn resolve_profile(
        state: State<'_, AppState>,
        identifier: String,
    ) -> Result<kovaaks_core::types::PlayerProfile, String> {
        let profile = state
            .evxl
            .resolve(identifier.trim())
            .await
            .map_err(|e| e.to_string())?;
        state
            .store
            .upsert_player(&profile)
            .map_err(|e| e.to_string())?;
        state
            .store
            .set_meta("steam_id", &profile.steam_id)
            .map_err(|e| e.to_string())?;
        let store = state.store.clone();
        tauri::async_runtime::spawn_blocking(move || run_csv_scan(&store));
        Ok(profile)
    }

    /// The connected player profile, if any.
    #[tauri::command]
    pub fn get_profile(
        state: State<'_, AppState>,
    ) -> Result<Option<kovaaks_core::types::PlayerProfile>, String> {
        state.profile().map_err(|e| e.to_string())
    }

    /// Sync played benchmarks + discovery over the major families (or the whole
    /// registry with `deep`), then refresh the CSV scan. Discovery writes played
    /// flags; the forced stale pass records snapshots for every known row
    /// (including ones discovery just found), so one call leaves the store fully
    /// populated. Combined report; RFC3339 timestamp lands in meta on success.
    #[tauri::command]
    pub async fn sync_now(state: State<'_, AppState>, deep: bool) -> Result<SyncReportDto, String> {
        let steam_id = steam_id_of(&state)?;
        run_smart_sync(
            state.store.clone(),
            state.registry,
            steam_id,
            state.stats_dir(),
            deep,
            "sync_now",
        )
        .await
    }

    /// Build one overview card from store + registry + metrics.
    ///
    /// Rank comes from the API's own `overall_rank` index (authoritative —
    /// each benchmark ranks by its own `rankCalculation` server-side);
    /// progress/deltas are display-unit values (client already normalized).
    /// Next-rank delta uses the category ladder sum (same additive model the
    /// API's `benchmark_progress` uses) — now in the same units, so deltas
    /// are meaningful.
    fn build_card(
        state: &AppState,
        steam_id: &str,
        benchmark_id: i64,
        favorite_ids: &std::collections::HashSet<i64>,
    ) -> kovaaks_core::Result<Option<BenchmarkCard>> {
        let Some((bench, difficulty)) = state.registry.by_id(benchmark_id as u64) else {
            return Ok(None); // snapshot for a difficulty no longer in the registry
        };
        let history = state.store.history(steam_id, benchmark_id)?;
        let latest = history.last();
        let metrics = metrics_for_benchmark(&state.store, steam_id, benchmark_id)?;
        let progress = latest.map(|s| s.benchmark_progress).unwrap_or(0);
        // v0.2 rank engine: recompute the rank the way evxl does. Stored
        // snapshots and the engine both work in display units — no rescaling.
        // A snapshot with zero scored scenarios must NOT produce a tier.
        let scored_any = latest
            .map(|s| s.scenarios.iter().any(|row| row.score > 0))
            .unwrap_or(false);
        let rank_tier = if scored_any {
            latest.and_then(|snap| {
                let api_progress = kovaaks_core::stored_to_progress(snap);
                // Engine-first only: the stored server rank is stale-prone
                // (it ranks 1-of-32-scored snapshots "Serenity"), so it is no
                // longer a fallback tier. The engine's coverage gate decides.
                kovaaks_core::rankcalc::compute_rank(&api_progress, bench, &difficulty)
                    .tier(&difficulty)
            })
        } else {
            None
        };
        let ladder = overall_ladder(latest);
        let (next_name, next_delta) = next_rank_from_ladder(progress, &ladder, &difficulty);
        Ok(Some(BenchmarkCard {
            benchmark_id,
            benchmark_name: bench.name.clone(),
            abbreviation: bench.abbreviation.clone(),
            difficulty_name: difficulty.name.clone(),
            rank: rank_tier,
            benchmark_progress: progress,
            next_rank_name: next_name,
            next_rank_delta: next_delta,
            avg_score: metrics.avg_score,
            high_score: metrics.high_score,
            avg_improvement_pct: metrics.avg_improvement_pct,
            high_improvement_pct: metrics.high_improvement_pct,
            samples: metrics.samples,
            last_synced: latest.map(|s| s.captured_at.to_rfc3339()),
            benchmark_types: kovaaks_core::bench_type::benchmark_types_for_def(bench)
                .into_iter()
                .map(String::from)
                .collect(),
            pure_type: kovaaks_core::bench_type::pure_style(bench).map(String::from),
            difficulty_count: 1,
            variants: Vec::new(),
            is_favorite: favorite_ids.contains(&benchmark_id),
            snapshot_history: history
                .iter()
                .map(|s| SnapshotPoint {
                    captured_at: s.captured_at.to_rfc3339(),
                    benchmark_progress: s.benchmark_progress,
                })
                .collect(),
        }))
    }

    /// Engine-computed rank diffs between the two newest snapshots of every
    /// benchmark, for post-sync toast surfacing. Read-only.
    #[tauri::command]
    pub fn rank_changes(state: State<'_, AppState>) -> Result<Vec<RankChange>, String> {
        let steam_id = steam_id_of(&state)?;
        let state = state.inner();
        kovaaks_core::rankdiff::compute_rank_changes(&state.store, state.registry, &steam_id)
            .map_err(|e| e.to_string())
    }

    /// "What to grind next" for one benchmark: per-scenario minimal scores
    /// that flip the overall rank to the next tier. Engine-computed, read-only.
    #[tauri::command]
    pub fn grind_next(
        state: State<'_, AppState>,
        benchmark_id: i64,
    ) -> Result<Option<GrindNextDto>, String> {
        let steam_id = steam_id_of(&state)?;
        let state = state.inner();
        let Some((bench, difficulty)) = state.registry.by_id(benchmark_id as u64) else {
            return Ok(None);
        };
        let history = state
            .store
            .history(&steam_id, benchmark_id)
            .map_err(|e| e.to_string())?;
        let Some(latest) = history.last() else {
            return Ok(None);
        };
        let base = kovaaks_core::stored_to_progress(latest);
        let result = kovaaks_core::grind::next_targets(&base, bench, &difficulty);
        // Consistency (CV/plateau) per scenario from its merged play/snapshot
        // series (kovaaks-core::consistency).
        let enrich = |scenario: &str| -> (Option<f64>, bool) {
            let series = kovaaks_core::series::scenario_series(
                &state.store,
                &steam_id,
                benchmark_id,
                scenario,
            )
            .unwrap_or_default();
            let c = kovaaks_core::consistency::scenario_consistency(&series);
            (if c.samples >= 4 { Some(c.cv) } else { None }, c.plateaued)
        };
        let to_dto = |g: kovaaks_core::grind::GrindTarget| {
            let g = kovaaks_core::grind::GrindTarget {
                scenario: g.scenario.clone(),
                ..g
            };
            let (cv, plateaued) = enrich(&g.scenario);
            GrindTargetDto {
                scenario: g.scenario,
                current_score: g.current_score,
                target_score: g.target_score,
                delta: g.delta,
                rungs_crossed: g.rungs_crossed,
                cv,
                plateaued,
            }
        };
        Ok(Some(GrindNextDto {
            current_rank: result.current_rank,
            next_rank: result.next_rank,
            complete: result.complete,
            targets: result.targets.into_iter().map(to_dto).collect(),
            plan: result.plan.into_iter().map(to_dto).collect(),
        }))
    }

    /// Overview grid: one card per played benchmark, sorted by benchmark name.
    /// Sync commands run on a thread-pool thread (not the main thread) so a
    /// wide card grid never blocks the webview event loop.
    #[tauri::command]
    pub async fn get_overview(state: State<'_, AppState>) -> Result<Vec<BenchmarkCard>, String> {
        let state = state.inner().clone();
        run_blocking("overview", move || {
            let steam_id = steam_id_of(&state)?;
            let favorite_ids: std::collections::HashSet<i64> = state
                .store
                .favorites(&steam_id)
                .map_err(|e| e.to_string())?
                .into_iter()
                .collect();
            let mut cards = Vec::new();
            for benchmark_id in state
                .store
                .played_benchmarks(&steam_id)
                .map_err(|e| e.to_string())?
            {
                if let Some(card) = build_card(&state, &steam_id, benchmark_id, &favorite_ids)
                    .map_err(|e| e.to_string())?
                {
                    cards.push(card);
                }
            }
            // Family fold (v0.2): one card per family. The FOLD RULE (hardest
            // ranked difficulty wins, tier depth breaks ties, unranked never
            // beats ranked) lives in kovaaks-core::overview — this block only
            // derives per-row registry metadata and copies the folded output
            // back onto the DTO.
            let fold_rows: Vec<kovaaks_core::overview::FoldRow> = cards
                .iter()
                .map(|c| kovaaks_core::overview::FoldRow {
                    benchmark_id: c.benchmark_id,
                    family_name: c.benchmark_name.clone(),
                    difficulty_name: c.difficulty_name.clone(),
                    rank_name: c.rank.as_ref().map(|t| t.name.clone()),
                    is_favorite: c.is_favorite,
                })
                .collect();
            let fold_meta: Vec<kovaaks_core::overview::FamilyMeta> = cards
                .iter()
                .map(|c| {
                    let Some((def, diff)) = state.registry.by_id(c.benchmark_id as u64) else {
                        return kovaaks_core::overview::FamilyMeta::default();
                    };
                    let order = def
                        .difficulties
                        .iter()
                        .position(|d| d.kovaaks_benchmark_id == c.benchmark_id as u64)
                        .unwrap_or(0) as isize;
                    let depth = c
                        .rank
                        .as_ref()
                        .and_then(|t| {
                            diff.rank_colors
                                .iter()
                                .position(|col| col.name.eq_ignore_ascii_case(&t.name))
                        })
                        .map(|idx| {
                            if diff.rank_colors.is_empty() {
                                0.0
                            } else {
                                idx as f64 / diff.rank_colors.len() as f64
                            }
                        })
                        .unwrap_or(0.0);
                    let tier_names: Vec<String> = diff
                        .rank_colors
                        .iter()
                        .map(|r| r.name.to_string())
                        .collect();
                    kovaaks_core::overview::FamilyMeta {
                        order,
                        tier_depth: depth,
                        tier_names,
                    }
                })
                .collect();
            let folded_fams = kovaaks_core::overview::fold_families(fold_rows, fold_meta);
            let mut by_id: std::collections::HashMap<i64, BenchmarkCard> = Default::default();
            for c in cards {
                by_id.insert(c.benchmark_id, c);
            }
            // Family "best rank": the HARDEST difficulty (registry difficulty
            // order) the player has a rank in; ladder depth fraction breaks
            // ties (rule owned by core::overview).
            let mut folded: Vec<BenchmarkCard> = Vec::new();
            for fam in folded_fams {
                let Some(best) = by_id.get(&fam.kept_benchmark_id) else {
                    continue;
                };
                let mut best = best.clone();
                best.difficulty_count = fam.difficulty_count;
                best.variants = fam
                    .variants
                    .iter()
                    .map(|v| {
                        let (tier_names, current_rank) = state
                            .registry
                            .by_id(v.benchmark_id as u64)
                            .map(|(_, diff)| {
                                let names: Vec<String> = diff
                                    .rank_colors
                                    .iter()
                                    .map(|r| r.name.to_string())
                                    .collect();
                                let idx = by_id
                                    .get(&v.benchmark_id)
                                    .and_then(|c| c.rank.as_ref())
                                    .and_then(|t| names.iter().position(|n| n == &t.name))
                                    .map(|i| i as i64)
                                    .unwrap_or(-1);
                                (names, idx)
                            })
                            .unwrap_or_default();
                        // Grind chip data: filled in phase 2 (grind_overview) after
                        // first paint — see series module notes.
                        BenchmarkVariant {
                            benchmark_id: v.benchmark_id,
                            difficulty_name: v.difficulty_name.clone(),
                            rank: by_id.get(&v.benchmark_id).and_then(|c| c.rank.clone()),
                            tier_names,
                            current_rank,
                            runs_to_next: 0,
                            plateaued: false,
                        }
                    })
                    .collect();
                folded.push(best);
            }
            // Custom benchmarks (v0.5.0) live outside the registry fold: each is
            // its own family with one card, scored from the player's own data.
            for row in state
                .store
                .custom_benches(&steam_id)
                .map_err(|e| e.to_string())?
            {
                folded.push(build_custom_card(&state, &steam_id, &row, &favorite_ids)?);
            }
            // Favorites pinned on top (pin order), then alphabetical.
            folded.sort_by(|a, b| {
                b.is_favorite
                    .cmp(&a.is_favorite)
                    .then_with(|| a.benchmark_name.cmp(&b.benchmark_name))
            });
            Ok(folded)
        })
        .await?
    }

    /// Map the core per-scenario series into the wire DTOs shared by the
    /// registry detail path and the custom-bench detail path: PB progression,
    /// plateau/CV summary (delayed-PB view, same semantics as the consistency
    /// module), source label, and the single-point neutral rule.
    fn scenario_history_dtos(
        series: Vec<kovaaks_core::metrics::ScenarioSeries>,
    ) -> Vec<ScenarioHistorySeries> {
        series
            .into_iter()
            .map(|s| {
                // PB progression + plateau analytics straight from the
                // point stream (delayed PB view shared with the
                // consistency module's semantics).
                let mut running = 0.0_f64;
                let mut pb_points: Vec<ScenarioHistoryPoint> = Vec::new();
                for p in &s.points {
                    if (p.score as f64) > running {
                        running = p.score as f64;
                        pb_points.push(ScenarioHistoryPoint {
                            captured_at: p.at.to_rfc3339(),
                            score: p.score,
                            from_play: p.from_play,
                        });
                    }
                }
                let raw: Vec<(chrono::DateTime<chrono::Utc>, f64)> =
                    s.points.iter().map(|p| (p.at, p.score as f64)).collect();
                let cs = kovaaks_core::consistency::scenario_consistency(&raw);
                let first = s.points.first().map(|p| p.score as f64);
                // A single point is never a PB "progression" nor a
                // plateau: surface both as neutral.
                let pb_points = if s.points.len() <= 1 {
                    Vec::new()
                } else {
                    pb_points
                };
                ScenarioHistorySeries {
                    scenario: s.scenario,
                    category: s.category,
                    source: match s.source {
                        kovaaks_core::metrics::ScenarioSeriesSource::Snapshot => {
                            ScenarioHistorySource::Snapshot
                        }
                        kovaaks_core::metrics::ScenarioSeriesSource::Local => {
                            ScenarioHistorySource::Local
                        }
                    },
                    points: s
                        .points
                        .into_iter()
                        .map(|p| ScenarioHistoryPoint {
                            captured_at: p.at.to_rfc3339(),
                            score: p.score,
                            from_play: p.from_play,
                        })
                        .collect(),
                    pb_points,
                    plateau: PlateauInfo {
                        days_since_pb: cs.plateau_days,
                        plateaued: cs.plateaued,
                        cv: cs.cv,
                        best: cs.best.max(first.unwrap_or(0.0)),
                    },
                }
            })
            .collect()
    }

    /// Detail for a user-defined benchmark. No snapshot history exists, so the
    /// chart is built from local plays; tiers/thresholds come from the author's
    /// ladder (via `custom::rank_custom`).
    fn custom_detail(
        state: &AppState,
        steam_id: &str,
        benchmark_row: i64,
    ) -> Result<BenchmarkDetail, String> {
        let rows = state
            .store
            .custom_benches(steam_id)
            .map_err(|e| e.to_string())?;
        let row = rows
            .into_iter()
            .find(|r| r.id == benchmark_row)
            .ok_or_else(|| format!("unknown custom benchmark {benchmark_row}"))?;
        let dto = custom_dto(state, steam_id, &row)?;
        let card = build_custom_card(
            state,
            steam_id,
            &row,
            &state
                .store
                .favorites(steam_id)
                .map_err(|e| e.to_string())?
                .into_iter()
                .collect(),
        )?;

        let rank_tiers: Vec<RankTier> = dto
            .tier_names
            .iter()
            .enumerate()
            .map(|(i, name)| RankTier {
                name: name.clone(),
                color: kovaaks_core::custom::tier_color(&row, i).to_string(),
            })
            .collect();

        let mut plays: Vec<PlayPoint> = Vec::new();
        // Typed mirror of `plays` (same rows, same query) for the chart-series
        // builder; `PlayPoint` only exists for the wire string timestamps.
        let mut typed_plays: Vec<(String, chrono::DateTime<chrono::Utc>, f64)> = Vec::new();
        // Scenario list + category labels for the chart come from the bench
        // definition (author's subcategories), in the author's order.
        let definition: Vec<(String, String)> = dto
            .scenarios
            .iter()
            .map(|s| (s.scenario.clone(), s.subcategory.clone()))
            .collect();
        let mut metrics: BTreeMap<String, kovaaks_core::Metrics> = BTreeMap::new();
        for scenario_dto in &dto.scenarios {
            let history = state
                .store
                .plays_history(steam_id, &scenario_dto.scenario)
                .map_err(|e| e.to_string())?;
            for rec in &history {
                plays.push(PlayPoint {
                    scenario: rec.scenario.clone(),
                    played_at: rec.played_at.to_rfc3339(),
                    score: rec.score,
                });
                typed_plays.push((rec.scenario.clone(), rec.played_at, rec.score));
            }
            if !history.is_empty() {
                let m = kovaaks_core::metrics_for_scenario_plays(
                    &state.store,
                    steam_id,
                    &scenario_dto.scenario,
                )
                .map_err(|e| e.to_string())?;
                metrics.insert(scenario_dto.scenario.clone(), m);
            }
        }
        plays.sort_by(|a, b| a.played_at.cmp(&b.played_at));
        typed_plays.sort_by_key(|p| p.1);

        let scenario_ranks: Vec<ScenarioRank> = dto
            .scenarios
            .iter()
            .map(|s| ScenarioRank {
                scenario: s.scenario.clone(),
                score: s.score.round() as i64,
                leaderboard_rank: 0,
                tier: s.tier_name.as_ref().map(|name| RankTier {
                    name: name.clone(),
                    color: kovaaks_core::custom::tier_color(&row, s.tier as usize - 1).to_string(),
                }),
                scenario_rank: s.tier as i64,
                rank_maxes: s.thresholds.clone(),
            })
            .collect();

        Ok(BenchmarkDetail {
            card,
            snapshot_history: Vec::new(),
            plays,
            scenario_ranks,
            categories: vec![CategoryCard {
                name: "Custom".to_string(),
                progress: 0,
                rank_tier: dto.rank.clone(),
            }],
            scenario_history: scenario_history_dtos(
                kovaaks_core::metrics::build_scenario_history_from_plays(&definition, &typed_plays),
            ),
            rank_tiers,
            scenario_metrics: metrics,
        })
    }

    /// Full detail for one benchmark: card + snapshot history + CSV plays +
    /// scenario tiers + per-category progress from the newest snapshot.
    #[tauri::command]
    pub async fn get_benchmark_detail(
        state: State<'_, AppState>,
        benchmark_id: i64,
    ) -> Result<BenchmarkDetail, String> {
        let state = state.inner().clone();
        run_blocking("detail", move || {
            let steam_id = steam_id_of(&state)?;
            if let Some(benchmark_row) = row_id(benchmark_id) {
                return custom_detail(&state, &steam_id, benchmark_row);
            }
            let card = build_card(
                &state,
                &steam_id,
                benchmark_id,
                &std::collections::HashSet::new(),
            )
            .map_err(|e| e.to_string())?
            .ok_or_else(|| format!("unknown benchmark id {benchmark_id}"))?;
            let (_, difficulty) = state
                .registry
                .by_id(benchmark_id as u64)
                .ok_or_else(|| format!("unknown benchmark id {benchmark_id}"))?;

            let history = state
                .store
                .history(&steam_id, benchmark_id)
                .map_err(|e| e.to_string())?;
            let snapshot_history: Vec<SnapshotPoint> = history
                .iter()
                .map(|s| SnapshotPoint {
                    captured_at: s.captured_at.to_rfc3339(),
                    benchmark_progress: s.benchmark_progress,
                })
                .collect();

            let latest = history.last();
            let scenario_ranks: Vec<ScenarioRank> = latest
                .map(|s| s.scenarios.clone())
                .unwrap_or_default()
                .into_iter()
                .map(|row| ScenarioRank {
                    tier: kovaaks_core::rank_from_index(
                        row.scenario_rank.max(0) as u32,
                        &difficulty,
                    ),
                    scenario: row.scenario,
                    score: row.score,
                    leaderboard_rank: row.leaderboard_rank,
                    scenario_rank: row.scenario_rank,
                    rank_maxes: row.rank_maxes.clone(),
                })
                .collect();

            // CSV plays for every scenario of the newest snapshot, merged +
            // sorted; each point keeps its scenario so the UI can scope the
            // underlay to the selected scenario. Scenarios missing from the
            // snapshot entirely still need their plays, so scan ALL local
            // plays of scenarios seen in any snapshot of this benchmark.
            // Kept as typed tuples through both consumers below; serialized
            // to `PlayPoint` rfc3339 strings only at the DTO boundary.
            let mut benchmark_scenarios: std::collections::BTreeSet<String> =
                std::collections::BTreeSet::new();
            for snap in &history {
                for row in &snap.scenarios {
                    benchmark_scenarios.insert(row.scenario.clone());
                }
            }
            let mut plays: Vec<(String, chrono::DateTime<chrono::Utc>, f64)> = Vec::new();
            for scenario in &benchmark_scenarios {
                for play in state
                    .store
                    .plays_history(&steam_id, scenario)
                    .map_err(|e| e.to_string())?
                {
                    plays.push((scenario.clone(), play.played_at, play.score));
                }
            }
            plays.sort_by_key(|p| p.1);
            let play_points: Vec<PlayPoint> = plays
                .iter()
                .map(|(scenario, played_at, score)| PlayPoint {
                    scenario: scenario.clone(),
                    played_at: played_at.to_rfc3339(),
                    score: *score,
                })
                .collect();

            // Per-category progress: sum of that category's scenario scores in the
            // newest snapshot; tier from the API's own category_rank index.
            let mut per_category: BTreeMap<String, Vec<&kovaaks_core::store::StoredScenario>> =
                BTreeMap::new();
            if let Some(snapshot) = latest {
                for row in &snapshot.scenarios {
                    per_category
                        .entry(row.category.clone())
                        .or_default()
                        .push(row);
                }
            }
            let categories: Vec<CategoryCard> = per_category
                .into_iter()
                .map(|(name, rows)| {
                    let progress: i64 = rows.iter().map(|r| r.score).sum();
                    let category_rank = rows
                        .iter()
                        .map(|r| r.category_rank.max(0) as u32)
                        .max()
                        .unwrap_or(0);
                    CategoryCard {
                        name,
                        progress,
                        rank_tier: kovaaks_core::rank_from_index(category_rank, &difficulty),
                    }
                })
                .collect();

            // Per-scenario chart series: synced snapshot points, falling back
            // to local CSV plays for scenarios without a synced score (see
            // kovaaks_core::metrics::build_scenario_history). `plays` already
            // carries typed timestamps — no string round-trip.
            let scenario_history = scenario_history_dtos(
                kovaaks_core::metrics::build_scenario_history(&history, &plays),
            );

            Ok(BenchmarkDetail {
                card,
                snapshot_history,
                plays: play_points,
                scenario_ranks,
                categories,
                scenario_history,
                rank_tiers: difficulty.rank_colors.clone(),
                scenario_metrics: {
                    let mut map = std::collections::BTreeMap::new();
                    let latest_rows = latest
                        .map(|snap| snap.scenarios.clone())
                        .unwrap_or_default();
                    for s in &latest_rows {
                        map.insert(
                            s.scenario.clone(),
                            metrics_for_scenario_combined(
                                &state.store,
                                &steam_id,
                                benchmark_id,
                                &s.scenario,
                            )
                            .unwrap_or_default(),
                        );
                    }
                    map
                },
            })
        })
        .await?
    }

    /// CSV ingest counters from the last scan + last sync timestamp.
    #[tauri::command]
    pub fn ingest_status(state: State<'_, AppState>) -> Result<IngestStatus, String> {
        Ok(ingest_status_from(&state.store))
    }

    /// Dashboard money shot: banking sections (one per category) with each
    /// benchmark's tier history over time.
    #[tauri::command]
    pub async fn dashboard_rollup(
        state: State<'_, AppState>,
    ) -> Result<DashboardFamiliesDto, String> {
        let steam_id = steam_id_of(&state)?;
        let store = state.store.clone();
        run_blocking("dashboard", move || {
            kovaaks_core::dashboard::dashboard_families(&store, &steam_id)
                .map(|families| DashboardFamiliesDto {
                    families: families
                        .into_iter()
                        .map(|f| FamilyRowDto {
                            benchmark_name: f.benchmark_name,
                            color: f.color,
                            categories: f.categories,
                            difficulties: f
                                .difficulties
                                .into_iter()
                                .map(|d| FamilyDiffDto {
                                    difficulty_name: d.difficulty_name,
                                    kovaaks_id: d.kovaaks_id,
                                    current_rank: d.current_rank,
                                    current_tier: d.current_tier,
                                    tier_names: d.tier_names,
                                    series: d.series,
                                    benchmark_progress: d.benchmark_progress,
                                })
                                .collect(),
                        })
                        .collect(),
                })
                .map_err(|e| e.to_string())
        })
        .await?
    }

    /// Week-at-a-glance report (7-day window): plays, PBs, top improvements,
    /// rank changes. Frontend camelCase-enforced by the DTO test.
    #[tauri::command]
    pub async fn weekly_report(state: State<'_, AppState>) -> Result<WeeklyReportDto, String> {
        // Cache hit within 10 minutes: no store lock, instant remounts.
        if let Some((at, r)) = state.weekly_cache.lock().ok().and_then(|g| g.clone()) {
            if at.elapsed() < std::time::Duration::from_secs(600) {
                return Ok(WeeklyReportDto::from(r));
            }
        }
        let steam_id = steam_id_of(&state)?;
        let store = state.store.clone();
        let report = run_blocking("weekly", move || {
            kovaaks_core::weekly::weekly_report(&store, &steam_id, chrono::Utc::now())
        })
        .await?
        .map_err(|e| e.to_string())?;
        if let Ok(mut g) = state.weekly_cache.lock() {
            *g = Some((std::time::Instant::now(), report.clone()));
        }
        Ok(WeeklyReportDto::from(report))
    }

    /// Six-week streak calendar: plays per local calendar day from the local
    /// plays table. Cheap enough to refresh on its own after
    /// `local-plays-updated` (one query + per-timestamp bucketing), unlike the
    /// merged-series weekly report.
    #[tauri::command]
    pub async fn plays_calendar(state: State<'_, AppState>) -> Result<PlaysCalendarDto, String> {
        let steam_id = steam_id_of(&state)?;
        let store = state.store.clone();
        let days = run_blocking("calendar", move || {
            kovaaks_core::weekly::plays_calendar(&store, &steam_id, CALENDAR_DAYS)
        })
        .await?
        .map_err(|e| e.to_string())?;
        Ok(PlaysCalendarDto {
            days: days
                .into_iter()
                .map(|(date, plays)| PlayDayDto {
                    date: date.to_string(),
                    plays,
                })
                .collect(),
        })
    }

    /// CSV series export: one row per merged score point, analysis-friendly.
    #[tauri::command]
    pub async fn export_series_csv(state: State<'_, AppState>) -> Result<String, String> {
        let steam_id = steam_id_of(&state)?;
        let csv = state
            .store
            .export_series_csv(&steam_id)
            .map_err(|e| e.to_string())?;
        let home =
            std::env::var("USERPROFILE").map_err(|_| "no user profile directory".to_string())?;
        let path_buf = std::path::PathBuf::from(home);
        let docs = path_buf.join("Documents");
        let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S");
        let path = docs.join(format!("kairos-series-{stamp}.csv"));
        std::fs::write(&path, csv).map_err(|e| e.to_string())?;
        Ok(path.display().to_string())
    }

    /// Full-backup export: dump every store table to
    /// Documents/kairos-export-<timestamp>.json. Returns the written path.
    #[tauri::command]
    pub async fn export_backup(state: State<'_, AppState>) -> Result<String, String> {
        let data = state.store.export_all().map_err(|e| e.to_string())?;
        let home =
            std::env::var("USERPROFILE").map_err(|_| "no user profile directory".to_string())?;
        let path_buf = std::path::PathBuf::from(home);
        let docs = path_buf.join("Documents");
        let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S");
        let path = docs.join(format!("kairos-export-{stamp}.json"));
        let json = serde_json::to_string_pretty(&data).map_err(|e| e.to_string())?;
        std::fs::write(&path, json).map_err(|e| e.to_string())?;
        Ok(path.display().to_string())
    }

    /// Re-scan the local KovaaK's stats CSVs (no network). Forward-only like
    /// the sync-time scan; returns the refreshed ingest counters.
    #[tauri::command]
    pub async fn refresh_local(state: State<'_, AppState>) -> Result<IngestStatus, String> {
        let state = state.inner().clone();
        run_blocking("refresh", move || {
            // Prefer the scan's own counts when it ran; fall back to the
            // stored meta (last scan's counters) when there was no profile.
            let status = match run_csv_scan(&state.store) {
                Some((seen, inserted)) => IngestStatus {
                    csv_seen: seen as u64,
                    csv_inserted: inserted as u64,
                    last_synced_at: state.store.get_meta(LAST_SYNCED_KEY).ok().flatten(),
                },
                None => ingest_status_from(&state.store),
            };
            Ok(status)
        })
        .await?
    }

    /// Current app settings.
    #[tauri::command]
    pub fn get_settings(state: State<'_, AppState>) -> Result<AppSettings, String> {
        Ok(state.load_settings())
    }

    /// Reconcile a benchmark's latest API snapshot against the local CSV
    /// plays since that snapshot was taken. Read-only, no network: the
    /// "discrepancy" is exactly the new unreported activity — plays newer
    /// than the snapshot that may hold PBs KovaaK's web hasn't ranked yet.
    #[derive(TS)]
    #[ts(export)]
    #[derive(Debug, Clone, Serialize, Deserialize)]
    #[serde(rename_all = "snake_case")]
    pub struct ReconcileDto {
        /// RFC3339 timestamp of the newest API snapshot for the benchmark.
        pub last_synced_at: Option<String>,
        /// True when local plays exist newer than the snapshot.
        pub has_pending: bool,
        /// Local plays newer than the snapshot (newest first).
        pub plays_since: Vec<ReconcilePlayDto>,
    }

    #[derive(TS)]
    #[ts(export)]
    #[derive(Debug, Clone, Serialize, Deserialize)]
    #[serde(rename_all = "snake_case")]
    pub struct ReconcilePlayDto {
        pub scenario: String,
        pub played_at: String,
        pub score: f64,
        /// How much this play beats the player's previous best on that
        /// scenario, when positive (a live PB estimate).
        pub beats_previous_best: Option<f64>,
    }

    #[tauri::command]
    pub fn reconcile(
        state: State<'_, AppState>,
        benchmark_id: i64,
    ) -> Result<ReconcileDto, String> {
        let steam_id = steam_id_of(&state)?;
        let history = state
            .store
            .history(&steam_id, benchmark_id)
            .map_err(|e| e.to_string())?;
        let last_synced_at = history.last().map(|s| s.captured_at.to_rfc3339());
        let since = history.last().map(|s| s.captured_at);
        let mut plays_since: Vec<ReconcilePlayDto> = Vec::new();
        if let Some(since_ts) = since {
            // The benchmark's scenarios come from the newest snapshot rows.
            let scenario_names = history
                .last()
                .map(|s| {
                    s.scenarios
                        .iter()
                        .map(|row| row.scenario.clone())
                        .collect::<std::collections::BTreeSet<String>>()
                })
                .unwrap_or_default();
            for scenario in &scenario_names {
                let hist = state
                    .store
                    .plays_history(&steam_id, scenario)
                    .map_err(|e| e.to_string())?;
                let prior_best = hist
                    .iter()
                    .take_while(|h| h.played_at <= since_ts)
                    .map(|h| h.score)
                    .fold(-1.0f64, f64::max);
                // Best local play newer than the snapshot, per scenario.
                if let Some(play) = hist
                    .iter()
                    .skip_while(|h| h.played_at <= since_ts)
                    .max_by(|a, b| a.played_at.cmp(&b.played_at))
                {
                    let beats = (play.score - prior_best.max(0.0)).max(0.0);
                    plays_since.push(ReconcilePlayDto {
                        scenario: play.scenario.clone(),
                        played_at: play.played_at.to_rfc3339(),
                        score: play.score,
                        beats_previous_best: if beats > 0.0 { Some(beats) } else { None },
                    });
                }
            }
        }
        plays_since.sort_by(|a, b| b.played_at.cmp(&a.played_at));
        Ok(ReconcileDto {
            last_synced_at,
            has_pending: !plays_since.is_empty(),
            plays_since,
        })
    }

    /// Toggle a benchmark's favorite pin. Returns the new state (true = pinned).
    #[tauri::command]
    pub fn toggle_favorite(state: State<'_, AppState>, benchmark_id: i64) -> Result<bool, String> {
        let steam_id = steam_id_of(&state)?;
        let favorites = state
            .store
            .favorites(&steam_id)
            .map_err(|e| e.to_string())?;
        let now_favorite = if favorites.contains(&benchmark_id) {
            state
                .store
                .remove_favorite(&steam_id, benchmark_id)
                .map_err(|e| e.to_string())?;
            false
        } else {
            state
                .store
                .add_favorite(&steam_id, benchmark_id)
                .map_err(|e| e.to_string())?;
            true
        };
        refresh_jump_list(state.inner());
        Ok(now_favorite)
    }

    /// Consume the benchmark a launch flag / jump-list click asked to open.
    #[tauri::command]
    pub fn take_open_benchmark(state: State<'_, AppState>) -> Option<i64> {
        state
            .pending_open_benchmark
            .lock()
            .ok()
            .and_then(|mut pending| pending.take())
    }

    // ---------------------------------------------------------------------
    // Personal scenario goals (v0.6.0)
    // ---------------------------------------------------------------------

    /// Whole days from today to a `YYYY-MM-DD` deadline (negative = overdue).
    fn goal_days_left(deadline: Option<&str>) -> Option<i64> {
        let date = chrono::NaiveDate::parse_from_str(deadline?, "%Y-%m-%d").ok()?;
        Some((date - chrono::Local::now().date_naive()).num_days())
    }

    /// Wire goal with its computed `best`/`done`/`days_left` fields.
    fn goal_dto(goal: kovaaks_core::store::ScenarioGoal, best: f64) -> ScenarioGoalDto {
        ScenarioGoalDto {
            days_left: goal_days_left(goal.deadline.as_deref()),
            done: kovaaks_core::store::goal_crossed(best, goal.target),
            scenario: goal.scenario,
            target: goal.target,
            best,
            deadline: goal.deadline,
        }
    }

    /// Best known score for one scenario (snapshots merged with local plays).
    fn goal_best(state: &AppState, steam_id: &str, scenario: &str) -> Result<f64, String> {
        let mut best = state
            .store
            .scenario_scores_by_name(steam_id, &[scenario.to_string()])
            .map_err(|e| e.to_string())?;
        Ok(best.remove(scenario).unwrap_or(0.0))
    }

    /// Every personal scenario goal of the connected player, with the current
    /// best score resolved into `done` and the deadline into `days_left`.
    #[tauri::command]
    pub fn goals(state: State<'_, AppState>) -> Result<Vec<ScenarioGoalDto>, String> {
        let steam_id = steam_id_of(&state)?;
        let goals = state
            .store
            .scenario_goals(&steam_id)
            .map_err(|e| e.to_string())?;
        let names: Vec<String> = goals.iter().map(|g| g.scenario.clone()).collect();
        let best = state
            .store
            .scenario_scores_by_name(&steam_id, &names)
            .map_err(|e| e.to_string())?;
        Ok(goals
            .into_iter()
            .map(|g| {
                let score = best.get(&g.scenario).copied().unwrap_or(0.0);
                goal_dto(g, score)
            })
            .collect())
    }

    /// Set or overwrite one scenario target. `deadline` is `YYYY-MM-DD` or
    /// null. Validation (positive finite target, parseable date) happens in
    /// the store, the user-data boundary.
    #[tauri::command]
    pub fn set_goal(
        state: State<'_, AppState>,
        scenario: String,
        target: f64,
        deadline: Option<String>,
    ) -> Result<ScenarioGoalDto, String> {
        let steam_id = steam_id_of(&state)?;
        state
            .store
            .set_scenario_goal(&steam_id, &scenario, target, deadline.as_deref())
            .map_err(|e| e.to_string())?;
        // Re-read so the DTO carries the stored name/deadline. The name is
        // matched verbatim (real KovaaK's names can be padded).
        let name = scenario.as_str();
        let saved = state
            .store
            .scenario_goals(&steam_id)
            .map_err(|e| e.to_string())?
            .into_iter()
            .find(|g| g.scenario == name)
            .ok_or_else(|| "goal was not saved".to_string())?;
        let best = goal_best(state.inner(), &steam_id, &saved.scenario)?;
        Ok(goal_dto(saved, best))
    }

    /// Remove one scenario target. Returns whether a goal existed.
    #[tauri::command]
    pub fn clear_goal(state: State<'_, AppState>, scenario: String) -> Result<bool, String> {
        let steam_id = steam_id_of(&state)?;
        state
            .store
            .clear_scenario_goal(&steam_id, &scenario)
            .map_err(|e| e.to_string())
    }

    /// Deep-launch a scenario in KovaaK's: KovaaK's registers the
    /// `steam://run/824270/?action=jump-to-scenario;name=<name>` scheme with
    /// spaces percent-encoded (official deep-linking doc, patch 3.0.0).
    /// The relay through `cmd /C start` is the OS route for opening a URL
    /// from a desktop app.
    #[tauri::command]
    pub fn launch_scenario(scenario: String) -> Result<(), String> {
        let uri = kovaaks_scenario_uri(&scenario);
        open_url(&uri);
        Ok(())
    }

    /// Deep-launch a difficulty's shared scenario set in KovaaK's: the
    /// difficulty's sharecode goes through the official jump-to-playlist
    /// deep link (KovaaK's 3.0.0: playlists share that way).
    #[tauri::command]
    pub fn launch_benchmark(state: State<'_, AppState>, benchmark_id: i64) -> Result<(), String> {
        let Some((_bench, difficulty)) = state.inner().registry.by_id(benchmark_id as u64) else {
            return Err(format!("unknown benchmark id {benchmark_id}"));
        };
        let uri = kovaaks_playlist_uri(&difficulty.sharecode);
        open_url(&uri);
        Ok(())
    }

    /// Persist app settings (stats dir override, sync interval).
    /// Phase 2 of the overview: grind chips for every played difficulty. The
    /// grind engine binary-searches per scenario — seconds of work that the
    /// first paint must not queue behind; the UI calls this after render and
    /// merges the chips into the already-visible cards.
    #[tauri::command]
    pub async fn grind_overview(state: State<'_, AppState>) -> Result<Vec<GrindChipDto>, String> {
        let state = state.inner().clone();
        run_blocking("grind_overview", move || {
            let steam_id = steam_id_of(&state)?;
            let mut chips = Vec::new();
            for benchmark_id in state
                .store
                .played_benchmarks(&steam_id)
                .map_err(|e| e.to_string())?
            {
                let Some((def, diff)) = state.registry.by_id(benchmark_id as u64) else {
                    continue;
                };
                let Some(snap) = state
                    .store
                    .latest(&steam_id, benchmark_id)
                    .map_err(|e| e.to_string())?
                    .filter(|snap| !snap.scenarios.is_empty())
                else {
                    continue;
                };
                let progress = kovaaks_core::stored_to_progress(&snap);
                let grind = kovaaks_core::grind::next_targets(&progress, def, &diff);
                let plateaued = {
                    // Complete tiers can't plateau: a meaningless tag would
                    // read as a bug. The engine owns the completion answer
                    // (detail panel and this chip now agree on it).
                    if grind.complete {
                        false
                    } else {
                        snap.scenarios.iter().any(|row| {
                            kovaaks_core::series::scenario_series(
                                &state.store,
                                &steam_id,
                                benchmark_id,
                                &row.scenario,
                            )
                            .map(|series| {
                                kovaaks_core::consistency::scenario_consistency(&series).plateaued
                            })
                            .unwrap_or(false)
                        })
                    }
                };
                let runs = if grind.targets.is_empty() && grind.plan.is_empty() {
                    0
                } else if grind.targets.is_empty() {
                    grind.plan.len() as u32
                } else {
                    grind.targets.len() as u32
                };
                chips.push(GrindChipDto {
                    benchmark_id,
                    runs_to_next: runs,
                    plateaued,
                });
            }
            Ok(chips)
        })
        .await?
    }

    // ---------------------------------------------------------------------
    // Custom benchmarks (v0.5.0)
    // ---------------------------------------------------------------------

    /// App-facing id of a custom benchmark row (always negative).
    fn app_id(rowid: i64) -> i64 {
        -rowid
    }

    /// Rowid behind an app-facing id, if it is a custom bench id.
    fn row_id(benchmark_id: i64) -> Option<i64> {
        (benchmark_id < 0).then_some(-benchmark_id)
    }

    /// Resolve a stored row into the wire DTO, scoring it against the player's
    /// current data (snapshots + local plays).
    fn custom_dto(
        state: &AppState,
        steam_id: &str,
        row: &CustomBenchRow,
    ) -> Result<CustomBenchDto, String> {
        let names: Vec<String> = row.scenarios.iter().map(|s| s.scenario.clone()).collect();
        let scores = state
            .store
            .scenario_scores_by_name(steam_id, &names)
            .map_err(|e| e.to_string())?;
        let ranked = kovaaks_core::custom::rank_custom(row, &scores).map_err(|e| e.to_string())?;
        let tier_of = |tier: u32| -> Option<RankTier> {
            if tier == 0 {
                return None;
            }
            row.tier_names.get(tier as usize - 1).map(|name| RankTier {
                name: name.clone(),
                color: kovaaks_core::custom::tier_color(row, tier as usize - 1).to_string(),
            })
        };
        let scenarios = ranked
            .scenarios
            .iter()
            .map(|state_row| CustomScenarioDto {
                scenario: state_row.scenario.clone(),
                category: state_row.category.clone(),
                subcategory: state_row.subcategory.clone(),
                thresholds: row
                    .scenarios
                    .iter()
                    .find(|r| r.scenario == state_row.scenario)
                    .map(|r| r.thresholds.clone())
                    .unwrap_or_default(),
                score: state_row.score,
                tier: state_row.tier,
                tier_name: tier_of(state_row.tier).map(|t| t.name),
                next_threshold: state_row.next_threshold,
                delta: state_row.delta,
            })
            .collect::<Vec<_>>();
        let subcategories = ranked
            .subcategories
            .iter()
            .map(|s| CustomSubcategoryDto {
                subcategory: s.subcategory.clone(),
                counted: s.counted.clone(),
                tier: s.tier,
                tier_name: tier_of(s.tier).map(|t| t.name),
                energy: s.energy,
            })
            .collect();
        Ok(CustomBenchDto {
            benchmark_id: app_id(row.id),
            name: row.name.clone(),
            abbreviation: row.abbreviation.clone(),
            color: row.color.clone(),
            tier_colors: row.tier_colors.clone(),
            rule: row.rule.clone(),
            top_n: row.top_n,
            tier_names: row.tier_names.clone(),
            rank_index: ranked.rank,
            complete: ranked.complete,
            energy: ranked.energy,
            rank: tier_of(ranked.rank),
            next_rank_name: row.tier_names.get(ranked.rank as usize).cloned(),
            scenarios,
            subcategories,
        })
    }

    /// Validate a wire DTO and convert it into a store row.
    fn custom_row(dto: &CustomBenchDto) -> Result<CustomBenchRow, String> {
        let row = CustomBenchRow {
            id: row_id(dto.benchmark_id).unwrap_or(0),
            name: dto.name.trim().to_string(),
            abbreviation: dto.abbreviation.trim().to_string(),
            color: dto.color.clone(),
            tier_colors: dto.tier_colors.clone(),
            rule: dto.rule.clone(),
            top_n: dto.top_n,
            tier_names: dto.tier_names.clone(),
            scenarios: dto
                .scenarios
                .iter()
                .map(|s| {
                    // Scenario names are matched against KovaaK's data
                    // verbatim — real names can carry a trailing space, so
                    // never trim here (validation only checks emptiness).
                    CustomScenarioRow {
                        scenario: s.scenario.clone(),
                        category: s.category.clone(),
                        subcategory: s.subcategory.trim().to_string(),
                        thresholds: s.thresholds.clone(),
                    }
                })
                .collect(),
        };
        kovaaks_core::custom::validate(&row).map_err(|e| e.to_string())?;
        Ok(row)
    }

    /// Map a scored rank onto the builder preview shape.
    pub(super) fn preview_from_rank(
        ranked: &kovaaks_core::custom::CustomRank,
        subcategory_count: u32,
    ) -> CustomBenchPreviewDto {
        CustomBenchPreviewDto {
            rank: ranked.rank,
            energy: ranked.energy,
            subcategories: subcategory_count,
        }
    }

    /// Mid-edit fallback: the draft does not validate yet, so preview Unranked
    /// while still reporting how many subcategories it spans.
    fn preview_fallback(bench: &CustomBenchDto) -> CustomBenchPreviewDto {
        let mut seen: Vec<&str> = Vec::new();
        for scenario in &bench.scenarios {
            let name = scenario.subcategory.trim();
            if !name.is_empty() && !seen.contains(&name) {
                seen.push(name);
            }
        }
        CustomBenchPreviewDto {
            rank: 0,
            energy: 0.0,
            subcategories: seen.len() as u32,
        }
    }

    /// Pure preview computation: build the core row, score it with the real
    /// rank rule, and fall back to Unranked while the draft is invalid.
    pub(super) fn preview_of(bench: &CustomBenchDto) -> CustomBenchPreviewDto {
        let Ok(row) = custom_row(bench) else {
            return preview_fallback(bench);
        };
        // Scores are the draft's own row scores (duplicates: last wins). Same
        // rank RULE as a saved bench, but not the same score freshness: a save
        // is ranked against the player's current bests (snapshot + plays),
        // while the preview uses the scores carried in the draft. They can
        // differ if data changed since the draft was loaded.
        let scores: std::collections::HashMap<String, f64> = bench
            .scenarios
            .iter()
            .map(|scenario| (scenario.scenario.clone(), scenario.score))
            .collect();
        match kovaaks_core::custom::rank_custom(&row, &scores) {
            Ok(ranked) => preview_from_rank(&ranked, ranked.subcategories.len() as u32),
            Err(_) => preview_fallback(bench),
        }
    }

    /// Every custom benchmark of the connected player, scored.
    #[tauri::command]
    pub fn custom_benches(state: State<'_, AppState>) -> Result<Vec<CustomBenchDto>, String> {
        let steam_id = steam_id_of(&state)?;
        let rows = state
            .store
            .custom_benches(&steam_id)
            .map_err(|e| e.to_string())?;
        rows.iter()
            .map(|row| custom_dto(&state, &steam_id, row))
            .collect()
    }

    /// Create (`benchmark_id == 0`) or update (`benchmark_id < 0`) a custom
    /// benchmark, returning the saved, scored bench.
    #[tauri::command]
    pub fn save_custom_bench(
        state: State<'_, AppState>,
        bench: CustomBenchDto,
    ) -> Result<CustomBenchDto, String> {
        let steam_id = steam_id_of(&state)?;
        let mut row = custom_row(&bench)?;
        if row.id == 0 {
            let rowid = state
                .store
                .create_custom_bench(&steam_id, &row)
                .map_err(|e| e.to_string())?;
            row.id = rowid;
        } else if !state
            .store
            .update_custom_bench(&steam_id, &row)
            .map_err(|e| e.to_string())?
        {
            return Err(format!("unknown custom benchmark {}", bench.benchmark_id));
        }
        custom_dto(&state, &steam_id, &row)
    }

    /// Live builder preview: run the real rank rule (`rank_custom`) on the
    /// draft bench. Pure local math — no profile, store or network access — so
    /// the chip can never drift from what a save produces. An invalid draft
    /// (mid-edit) previews Unranked instead of erroring.
    #[tauri::command]
    pub fn custom_bench_preview(bench: CustomBenchDto) -> CustomBenchPreviewDto {
        preview_of(&bench)
    }

    /// Delete a custom benchmark (its favorites go with it).
    #[tauri::command]
    pub fn delete_custom_bench(
        state: State<'_, AppState>,
        benchmark_id: i64,
    ) -> Result<(), String> {
        let steam_id = steam_id_of(&state)?;
        let rowid = row_id(benchmark_id).ok_or_else(|| "not a custom benchmark".to_string())?;
        state
            .store
            .delete_custom_bench(&steam_id, rowid)
            .map_err(|e| e.to_string())?;
        refresh_jump_list(state.inner());
        Ok(())
    }

    /// Scenarios the player can add to a custom bench, with their current best
    /// score (snapshots + local plays) so the picker can show something useful.
    #[tauri::command]
    pub fn known_scenarios(state: State<'_, AppState>) -> Result<Vec<ScenarioChoiceDto>, String> {
        let steam_id = steam_id_of(&state)?;
        let known = state
            .store
            .known_scenarios(&steam_id)
            .map_err(|e| e.to_string())?;
        let names: Vec<String> = known.iter().map(|(n, _)| n.clone()).collect();
        let scores = state
            .store
            .scenario_scores_by_name(&steam_id, &names)
            .map_err(|e| e.to_string())?;
        Ok(known
            .into_iter()
            .map(|(scenario, category)| ScenarioChoiceDto {
                score: scores.get(&scenario).copied(),
                scenario,
                category,
            })
            .collect())
    }

    /// Build an editable custom-bench preset from a registry difficulty: its
    /// official tier names/colors plus the scenarios and ladders in the
    /// player's newest local snapshot. Purely local — no network.
    pub(crate) fn bench_preset_from(
        registry: &Registry,
        store: &Store,
        steam_id: &str,
        benchmark_id: i64,
    ) -> Result<BenchPresetDto, String> {
        if benchmark_id <= 0 {
            return Err("not a registry benchmark".into());
        }
        let (def, difficulty) = registry
            .by_id(benchmark_id as u64)
            .ok_or_else(|| format!("unknown benchmark id {benchmark_id}"))?;
        let snapshot = store
            .latest(steam_id, benchmark_id)
            .map_err(|e| e.to_string())?
            .ok_or_else(|| {
                format!(
                    "No local data for {} / {} yet — sync it once first.",
                    def.name, difficulty.name
                )
            })?;
        let tier_names: Vec<String> = difficulty
            .rank_colors
            .iter()
            .map(|tier| tier.name.clone())
            .collect();
        let tier_colors: Vec<String> = difficulty
            .rank_colors
            .iter()
            .map(|tier| tier.color.clone())
            .collect();
        let mut warnings = Vec::new();
        let mut scenarios = Vec::new();
        for row in &snapshot.scenarios {
            if row.rank_maxes.len() != tier_names.len() {
                warnings.push(format!(
                    "\"{}\" was skipped: {} thresholds for {} tiers.",
                    row.scenario.trim(),
                    row.rank_maxes.len(),
                    tier_names.len()
                ));
                continue;
            }
            if row.rank_maxes.iter().any(|t| *t < 0.0)
                || row.rank_maxes.windows(2).any(|w| w[1] <= w[0])
            {
                warnings.push(format!(
                    "\"{}\" was skipped: its ladder is not strictly ascending.",
                    row.scenario.trim()
                ));
                continue;
            }
            let category = if row.category.trim().is_empty() {
                "Custom".to_string()
            } else {
                row.category.clone()
            };
            scenarios.push(PresetScenarioDto {
                scenario: row.scenario.clone(),
                category: category.clone(),
                // The registry asset counts scenarios per subcategory but does
                // not name them; grouping by author category keeps every row
                // editable and valid.
                subcategory: category,
                thresholds: row.rank_maxes.clone(),
                score: row.score as f64,
            });
        }
        if scenarios.is_empty() {
            return Err(format!(
                "{} / {} has no scenario ladders to start from.",
                def.name, difficulty.name
            ));
        }
        Ok(BenchPresetDto {
            benchmark_id,
            name: format!("{} {}", def.name, difficulty.name),
            abbreviation: def.abbreviation.clone(),
            color: if def.color.is_empty() {
                tier_colors
                    .first()
                    .cloned()
                    .unwrap_or_else(|| "#b08d57".to_string())
            } else {
                def.color.clone()
            },
            tier_names,
            tier_colors,
            scenarios,
            warnings,
        })
    }

    /// Prefill a new custom bench from a registry difficulty (local data only).
    #[tauri::command]
    pub fn registry_bench_preset(
        state: State<'_, AppState>,
        benchmark_id: i64,
    ) -> Result<BenchPresetDto, String> {
        let steam_id = steam_id_of(&state)?;
        bench_preset_from(state.registry, &state.store, &steam_id, benchmark_id)
    }

    /// Build the overview card for one custom benchmark (no snapshots: a custom
    /// bench's history is its own scenario tables, not the API's).
    fn build_custom_card(
        state: &AppState,
        steam_id: &str,
        row: &CustomBenchRow,
        favorite_ids: &std::collections::HashSet<i64>,
    ) -> Result<BenchmarkCard, String> {
        let dto = custom_dto(state, steam_id, row)?;
        let scored: Vec<f64> = dto
            .scenarios
            .iter()
            .map(|s| s.score)
            .filter(|s| *s > 0.0)
            .collect();
        let avg = if scored.is_empty() {
            0.0
        } else {
            scored.iter().sum::<f64>() / scored.len() as f64
        };
        let high = scored.iter().copied().fold(0.0f64, f64::max);
        let id = app_id(row.id);
        Ok(BenchmarkCard {
            benchmark_id: id,
            benchmark_name: dto.name.clone(),
            abbreviation: dto.abbreviation.clone(),
            difficulty_name: "Custom".to_string(),
            rank: dto.rank.clone(),
            benchmark_progress: 0,
            next_rank_name: dto.next_rank_name.clone(),
            next_rank_delta: dto
                .scenarios
                .iter()
                .filter_map(|s| s.delta)
                .filter(|d| *d > 0.0)
                .fold(None, |acc: Option<f64>, d| {
                    Some(acc.map_or(d, |a| a.min(d)))
                })
                .map(|d| d.round() as i64),
            avg_score: avg,
            high_score: high,
            avg_improvement_pct: None,
            high_improvement_pct: None,
            samples: scored.len(),
            last_synced: None,
            is_favorite: favorite_ids.contains(&id),
            snapshot_history: Vec::new(),
            benchmark_types: vec!["Custom".to_string()],
            pure_type: None,
            difficulty_count: 1,
            variants: Vec::new(),
        })
    }

    /// Wire shape of an exported custom bench file. Versioned so a future
    /// change can migrate instead of guessing.
    #[derive(Debug, Clone, Serialize, Deserialize)]
    #[serde(rename_all = "snake_case")]
    pub struct CustomBenchFile {
        pub kairos_custom_bench: u32,
        pub bench: CustomBenchDto,
    }

    /// Export one custom bench as a shareable JSON string (no personal data:
    /// scores are local and are not included).
    #[tauri::command]
    pub fn export_custom_bench(
        state: State<'_, AppState>,
        benchmark_id: i64,
    ) -> Result<ExportBenchDto, String> {
        let steam_id = steam_id_of(&state)?;
        let rowid = row_id(benchmark_id).ok_or_else(|| "not a custom benchmark".to_string())?;
        let row = state
            .store
            .custom_benches(&steam_id)
            .map_err(|e| e.to_string())?
            .into_iter()
            .find(|r| r.id == rowid)
            .ok_or_else(|| format!("unknown custom benchmark {benchmark_id}"))?;
        let mut dto = custom_dto(&state, &steam_id, &row)?;
        // The file is a template: ids and live scores stay local.
        dto.benchmark_id = 0;
        for scenario in &mut dto.scenarios {
            scenario.score = 0.0;
            scenario.tier = 0;
            scenario.tier_name = None;
            scenario.next_threshold = None;
            scenario.delta = None;
        }
        dto.rank_index = 0;
        dto.complete = false;
        dto.energy = 0.0;
        dto.rank = None;
        dto.next_rank_name = None;
        dto.subcategories.clear();
        let file = CustomBenchFile {
            kairos_custom_bench: 1,
            bench: dto,
        };
        let json = serde_json::to_string_pretty(&file).map_err(|e| e.to_string())?;

        // Also drop a copy in Documents so the bench can be shared as a file.
        let home =
            std::env::var("USERPROFILE").map_err(|_| "no user profile directory".to_string())?;
        let safe: String = row
            .name
            .chars()
            .map(|c| if c.is_alphanumeric() { c } else { '-' })
            .collect();
        let path = std::path::PathBuf::from(home)
            .join("Documents")
            .join(format!("kairos-bench-{safe}.json"));
        std::fs::write(&path, &json).map_err(|e| e.to_string())?;

        Ok(ExportBenchDto {
            path: path.display().to_string(),
            json,
        })
    }

    /// Import a custom bench from an exported JSON string. Unknown scenarios or
    /// scenarios missing thresholds are dropped with a warning; everything else
    /// is kept so a shared bench still lands.
    #[tauri::command]
    pub fn import_custom_bench(
        state: State<'_, AppState>,
        json: String,
    ) -> Result<ImportBenchDto, String> {
        let steam_id = steam_id_of(&state)?;
        let value: serde_json::Value =
            serde_json::from_str(&json).map_err(|e| format!("not valid JSON: {e}"))?;
        let bench_value = value.get("bench").cloned().unwrap_or_else(|| value.clone());
        let mut dto: CustomBenchDto = serde_json::from_value(bench_value)
            .map_err(|e| format!("not a custom bench file: {e}"))?;
        dto.benchmark_id = 0;

        let known: std::collections::HashSet<String> = state
            .store
            .known_scenarios(&steam_id)
            .map_err(|e| e.to_string())?
            .into_iter()
            .map(|(name, _)| name)
            .collect();
        let mut warnings: Vec<String> = Vec::new();
        let mut kept: Vec<CustomScenarioDto> = Vec::new();
        for scenario in dto.scenarios.drain(..) {
            if !known.contains(&scenario.scenario) {
                warnings.push(format!(
                    "\"{}\" is not in your history yet — add it after you play it.",
                    scenario.scenario.trim()
                ));
                continue;
            }
            if scenario.thresholds.len() != dto.tier_names.len() {
                warnings.push(format!(
                    "\"{}\" has {} thresholds for {} tiers.",
                    scenario.scenario.trim(),
                    scenario.thresholds.len(),
                    dto.tier_names.len()
                ));
                continue;
            }
            kept.push(scenario);
        }
        dto.scenarios = kept;
        if dto.scenarios.is_empty() {
            return Err("nothing to import: none of those scenarios are in your history".into());
        }
        if dto.rule == "top_n" && dto.top_n == 0 {
            dto.top_n = 1;
        }

        let row = custom_row(&dto)?;
        let rowid = state
            .store
            .create_custom_bench(&steam_id, &row)
            .map_err(|e| e.to_string())?;
        let saved = state
            .store
            .custom_benches(&steam_id)
            .map_err(|e| e.to_string())?
            .into_iter()
            .find(|r| r.id == rowid)
            .ok_or_else(|| "imported bench vanished".to_string())?;
        Ok(ImportBenchDto {
            bench: custom_dto(&state, &steam_id, &saved)?,
            warnings,
        })
    }

    /// Save a composed report image (PNG bytes from the webview canvas) to
    /// Pictures/Kairos and return the path.
    #[tauri::command]
    pub fn save_report_png(bytes: Vec<u8>) -> Result<String, String> {
        let home =
            std::env::var("USERPROFILE").map_err(|_| "no user profile directory".to_string())?;
        let dir = std::path::PathBuf::from(home)
            .join("Pictures")
            .join("Kairos");
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S");
        let path = dir.join(format!("kairos-card-{stamp}.png"));
        std::fs::write(&path, bytes).map_err(|e| e.to_string())?;
        Ok(path.display().to_string())
    }

    /// Cached global board size lifetime: percentiles move slowly, and this is
    /// the only outbound call the app makes on a user's behalf outside sync.
    const GLOBAL_TTL_SECS: i64 = 24 * 60 * 60;

    /// A scenario's position on its public global board (rank + board size).
    ///
    /// Off unless `show_global_percentiles` is enabled. Cached for a day; on a
    /// network failure the stale cached size is reused rather than failing the
    /// view, and with no cache at all the chip simply stays hidden.
    #[tauri::command]
    pub async fn scenario_global(
        state: State<'_, AppState>,
        scenario: String,
    ) -> Result<Option<ScenarioGlobalDto>, String> {
        let steam_id = steam_id_of(&state)?;
        if !state.load_settings().show_global_percentiles {
            return Ok(None);
        }
        let rank = state
            .store
            .scenario_leaderboard_rank(&steam_id, &scenario)
            .map_err(|e| e.to_string())?;
        if rank <= 0 {
            return Ok(None);
        }

        let cached = state
            .store
            .global_total(&scenario)
            .map_err(|e| e.to_string())?;
        let fresh = cached
            .as_ref()
            .map(|(_, at)| (chrono::Utc::now() - *at).num_seconds() < GLOBAL_TTL_SECS)
            .unwrap_or(false);

        let total = if fresh {
            cached.as_ref().map(|(t, _)| *t).unwrap_or(0)
        } else {
            let client = KovaaksClient::new().map_err(|e| e.to_string())?;
            match client.scenario_global(&scenario).await {
                Ok(Some(total)) => {
                    state
                        .store
                        .put_global_total(&scenario, total)
                        .map_err(|e| e.to_string())?;
                    total
                }
                Ok(None) => 0,
                Err(_) => cached.map(|(t, _)| t).unwrap_or(0),
            }
        };
        if total == 0 {
            return Ok(None);
        }
        Ok(Some(ScenarioGlobalDto {
            rank,
            total,
            percentile: 100.0 * rank as f64 / total as f64,
        }))
    }

    #[tauri::command]
    pub fn set_settings(state: State<'_, AppState>, settings: AppSettings) -> Result<(), String> {
        state.save_settings(&settings)
    }
    /// Copy a composed report image to the OS clipboard. The webview renders and
    /// rasterizes the report (SVG → canvas); Rust only owns the platform write.
    #[tauri::command]
    pub fn copy_report_image(width: u32, height: u32, rgba: Vec<u8>) -> Result<(), String> {
        use arboard::ImageData;
        if rgba.len() != (width as usize) * (height as usize) * 4 {
            return Err(format!(
                "rgba length {} does not match {}x{}",
                rgba.len(),
                width,
                height
            ));
        }
        arboard::Clipboard::new()
            .map_err(|e| e.to_string())?
            .set_image(ImageData {
                width: width as usize,
                height: height as usize,
                bytes: rgba.into(),
            })
            .map_err(|e| e.to_string())
    }

    /// Pin the shared series→DTO mapping (registry + custom detail paths):
    /// running-high PB list, single-point neutral rule, plateau summary.
    #[cfg(test)]
    mod tests {
        use super::*;
        use chrono::TimeZone;

        fn series(points: &[(i64, i64)]) -> kovaaks_core::metrics::ScenarioSeries {
            kovaaks_core::metrics::ScenarioSeries {
                scenario: "GridShot".to_string(),
                category: "Clicking".to_string(),
                source: kovaaks_core::metrics::ScenarioSeriesSource::Local,
                points: points
                    .iter()
                    .map(|(t, score)| kovaaks_core::metrics::ScenarioPoint {
                        at: chrono::Utc.timestamp_opt(*t, 0).unwrap(),
                        score: *score,
                        from_play: true,
                    })
                    .collect(),
            }
        }

        #[test]
        fn dtos_emit_running_high_pb_points() {
            let out = scenario_history_dtos(vec![series(&[(100, 500), (200, 400), (300, 600)])]);
            assert_eq!(out.len(), 1);
            assert_eq!(out[0].scenario, "GridShot");
            assert_eq!(out[0].category, "Clicking");
            assert_eq!(out[0].points.len(), 3, "every merged point is kept");
            let pbs: Vec<i64> = out[0].pb_points.iter().map(|p| p.score).collect();
            assert_eq!(pbs, vec![500, 600], "running highs only");
            assert_eq!(out[0].plateau.best, 600.0);
        }

        #[test]
        fn dtos_treat_a_single_point_as_neutral() {
            let out = scenario_history_dtos(vec![series(&[(100, 500)])]);
            assert!(out[0].pb_points.is_empty(), "one point is not a PB run");
            assert!(!out[0].plateau.plateaued);
            assert_eq!(out[0].plateau.cv, 0.0);
            assert_eq!(out[0].plateau.best, 500.0);
            assert_eq!(out[0].plateau.days_since_pb, 0.0);
        }
    }
}

// ---------------------------------------------------------------------------
// Wiring
// ---------------------------------------------------------------------------

/// Tauri entry point: state, setup hooks, command registration.
pub fn run() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let port_file = db_path().with_file_name("instance.port");
    let listener = match instance::claim(&port_file, &args) {
        instance::InstanceClaim::Primary(listener) => listener,
        instance::InstanceClaim::Secondary => return,
    };
    let initial_action = instance::parse_launch_action(&args);
    let store = Store::open(&db_path()).expect("open sqlite store");
    csv_ingest::ensure_cutoff(&store).expect("seed first-run csv cutoff");
    // Runtime registry override: fetched from evxl on a previous launch.
    kovaaks_core::Registry::install_override_path(
        db_path().with_file_name("registry-override.json"),
    );
    let registry: &'static Registry = Box::leak(Box::new(Registry));
    let scan_store = store.clone();
    tauri::Builder::default()
        .setup(move |app| {
            // Later launches hand their flags to this process and exit.
            if let Some(listener) = listener {
                let handle = app.handle().clone();
                std::thread::spawn(move || instance::serve(listener, handle));
            }
            // First-run CSV scan in the background (tolerates a missing
            // KovaaK's install; no-ops until a profile is connected).
            tauri::async_runtime::spawn_blocking(move || run_csv_scan(&scan_store));
            // Tray: session-workflow anchor. The menu is built per-launch so
            // the KovaaK's item honors the setting read at startup; Show
            // restores and focuses the main window.
            {
                use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
                let settings = app.state::<AppState>().load_settings();
                let menu = build_tray_menu(app, settings.launch_with_kovaaks)?;
                TrayIconBuilder::with_id("kairos")
                    .icon(app.default_window_icon().expect("window icon").clone())
                    .tooltip("Kairos")
                    .menu(&menu)
                    .on_menu_event(|app, event| match tray_action(event.id().as_ref()) {
                        TrayAction::Show => {
                            if let Some(w) = app.get_webview_window("main") {
                                let _ = w.show();
                                let _ = w.unminimize();
                                let _ = w.set_focus();
                            }
                        }
                        TrayAction::Launch => open_url(&kovaaks_open_uri()),
                        TrayAction::Quit => app.exit(0),
                        TrayAction::Ignore => {}
                    })
                    .on_tray_icon_event(|tray, event| {
                        if let TrayIconEvent::Click {
                            button: MouseButton::Left,
                            button_state: MouseButtonState::Up,
                            ..
                        } = event
                        {
                            let app = tray.app_handle();
                            if let Some(w) = app.get_webview_window("main") {
                                let _ = w.show();
                                let _ = w.set_focus();
                            }
                        }
                    })
                    .build(app)?;
            }
            // Live CSV watcher: emits local-plays-updated when new plays land.
            let state = app.state::<AppState>().inner().clone();
            refresh_jump_list(&state);
            watcher::spawn(app.handle().clone(), state);
            // Update chip: deferred, cached (24h) and opt-out-able.
            update_check::spawn_launch_check(app.handle().clone());
            if let Some(action) = initial_action {
                perform_launch(app.handle(), action);
            }
            // Registry update check (background, silent on failure): new
            // benchmark seasons arrive without waiting on a rebuild.
            tauri::async_runtime::spawn(async move {
                match kovaaks_core::registry_update::fetch_live_registry().await {
                    Ok(json) => {
                        let path = db_path().with_file_name("registry-override.json");
                        match kovaaks_core::registry_update::persist_override(&path, &json) {
                            Ok(()) => {
                                eprintln!("registry updated from evxl (takes effect next launch)")
                            }
                            Err(e) => eprintln!("registry persist failed: {e}"),
                        }
                    }
                    Err(e) => eprintln!("registry update skipped: {e}"),
                }
            });
            Ok(())
        })
        .manage(AppState {
            store,
            registry,
            evxl: EvxlClient::new().expect("evxl http client"),
            weekly_cache: std::sync::Arc::new(std::sync::Mutex::new(None)),
            pending_open_benchmark: std::sync::Arc::new(std::sync::Mutex::new(None)),
        })
        // Close-to-tray: the X hides the window instead of exiting so the
        // CSV watcher keeps the sheet fresh while KovaaK's runs. Quit
        // explicitly through the tray menu.
        .on_window_event(|window, event| {
            if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                let close_to_tray = window.state::<AppState>().load_settings().close_to_tray;
                if close_to_tray {
                    api.prevent_close();
                    let _ = window.hide();
                }
            }
        })
        .invoke_handler(tauri::generate_handler![
            commands::resolve_profile,
            commands::get_profile,
            commands::quit_app,
            commands::sync_now,
            commands::rank_changes,
            commands::grind_next,
            commands::get_overview,
            commands::get_benchmark_detail,
            commands::ingest_status,
            commands::refresh_local,
            commands::export_backup,
            commands::export_series_csv,
            commands::weekly_report,
            commands::plays_calendar,
            commands::dashboard_rollup,
            commands::get_settings,
            commands::set_settings,
            commands::grind_overview,
            commands::launch_scenario,
            commands::launch_benchmark,
            commands::reconcile,
            commands::toggle_favorite,
            commands::take_open_benchmark,
            commands::goals,
            commands::set_goal,
            commands::clear_goal,
            commands::copy_report_image,
            commands::custom_benches,
            commands::save_custom_bench,
            commands::custom_bench_preview,
            commands::delete_custom_bench,
            commands::known_scenarios,
            commands::registry_bench_preset,
            commands::export_custom_bench,
            commands::import_custom_bench,
            commands::save_report_png,
            commands::scenario_global,
            update_check::update_status,
            update_check::check_update_now,
            update_check::open_release_page,
        ])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}

#[cfg(test)]
mod tests {
    use super::*;

    /// REGRESSION (v0.5.0): tray items were built with `MenuItemBuilder::new`,
    /// which leaves the id to muda — it assigns a counter ("0", "1", …). The
    /// handler matched on the labels, so no item ever fired and Quit did
    /// nothing. Both sides now use the same explicit ids.
    /// Companion guard: the builder must keep passing our ids. Mock-runtime
    /// tests can't load here (WebView2 loader mismatch), so this checks the
    /// construction itself — the exact line that caused the bug.
    #[test]
    fn tray_items_are_built_with_explicit_ids() {
        let src = include_str!("lib.rs");
        for (constant, label) in [
            ("TRAY_SHOW", "Show Kairos"),
            ("TRAY_LAUNCH", "Launch KovaaK's"),
            ("TRAY_QUIT", "Quit"),
        ] {
            let expected = format!("MenuItemBuilder::with_id({constant}, {label:?})");
            assert!(src.contains(&expected), "missing {expected}");
        }
        // split so this assertion does not match its own source text
        let unlabelled = concat!("MenuItemBuilder::", "new(\"");
        assert!(
            !src.contains(unlabelled),
            "tray items need with_id(): a generated id never reaches the handler"
        );
    }

    #[test]
    fn tray_menu_ids_route_to_their_actions() {
        assert_eq!(tray_action(TRAY_SHOW), TrayAction::Show);
        assert_eq!(tray_action(TRAY_LAUNCH), TrayAction::Launch);
        assert_eq!(tray_action(TRAY_QUIT), TrayAction::Quit);
        // muda's auto-generated ids are numeric, and the labels are not ids.
        for other in ["0", "1", "Quit", "Show Kairos", "Launch KovaaK's", ""] {
            assert_eq!(tray_action(other), TrayAction::Ignore, "id {other:?}");
        }
    }

    /// The profile gate's error strings are UI-visible: a missing profile must
    /// stay exactly "no profile connected", and store errors pass through
    /// verbatim (`to_string()`). One resolver, one contract.
    #[test]
    fn profile_gate_error_strings_are_stable() {
        assert_eq!(
            commands::require_steam_id(Ok(None)).unwrap_err(),
            "no profile connected"
        );
        let profile = kovaaks_core::types::PlayerProfile {
            steam_id: "76561198000000001".into(),
            persona: "P".into(),
            avatar_url: String::new(),
            country: String::new(),
        };
        assert_eq!(
            commands::require_steam_id(Ok(Some(profile))).unwrap(),
            "76561198000000001"
        );
        let err = kovaaks_core::Error::SteamNotFound("nope".into());
        let expected = err.to_string();
        assert_eq!(
            commands::require_steam_id(Err(err)).unwrap_err(),
            expected,
            "store errors must pass through verbatim"
        );
    }

    /// REGRESSION (skeleton-forever bug): the frontend reads snake_case fields
    /// (benchmark_progress, next_rank_delta, …). camelCase wire output made
    /// every card render throw `undefined.toLocaleString` and the overview
    /// froze on skeletons. If this test fails, the DTO serde casing drifted
    /// from ui/src/lib/api.ts again.
    #[test]
    fn dto_wire_format_is_snake_case() {
        let card = BenchmarkCard {
            benchmark_id: 459,
            benchmark_name: "Voltaic S5".into(),
            abbreviation: "VT".into(),
            difficulty_name: "Novice".into(),
            rank: Some(RankTier {
                name: "Gold".into(),
                color: "#CAB148".into(),
            }),
            benchmark_progress: 180000,
            next_rank_name: None,
            next_rank_delta: None,
            avg_score: 1.0,
            high_score: 1.0,
            avg_improvement_pct: None,
            high_improvement_pct: None,
            samples: 1,
            last_synced: None,
            is_favorite: false,
            snapshot_history: vec![],
            benchmark_types: vec!["Clicking".into(), "Tracking".into()],
            pure_type: None,
            difficulty_count: 2,
            variants: vec![],
        };
        let json = serde_json::to_string(&card).unwrap();
        for key in [
            "\"benchmark_id\"",
            "\"benchmark_types\":",
            "\"benchmark_name\"",
            "\"difficulty_name\"",
            "\"benchmark_progress\"",
            "\"next_rank_name\"",
            "\"next_rank_delta\"",
            "\"avg_score\"",
            "\"high_score\"",
            "\"avg_improvement_pct\"",
            "\"high_improvement_pct\"",
            "\"last_synced\"",
            "\"snapshot_history\"",
        ] {
            assert!(json.contains(key), "missing {key} in {json}");
        }
        assert!(
            !json.contains("benchmarkId"),
            "camelCase leaked into wire format: {json}"
        );

        let detail = BenchmarkDetail {
            card: card.clone(),
            snapshot_history: vec![],
            plays: vec![PlayPoint {
                scenario: "VT Pasu Novice S5".into(),
                played_at: "2026-09-02T22:00:00Z".into(),
                score: 1281.61,
            }],
            scenario_ranks: vec![ScenarioRank {
                scenario: "VT Pasu Novice S5".into(),
                score: 128161,
                leaderboard_rank: 169,
                tier: None,
                scenario_rank: 4,
                rank_maxes: vec![555.0, 660.0, 745.0, 800.0],
            }],
            categories: vec![CategoryCard {
                name: "Clicking".into(),
                progress: 60000,
                rank_tier: None,
            }],
            scenario_history: vec![ScenarioHistorySeries {
                scenario: "VT Pasu Novice S5".into(),
                category: "Clicking".into(),
                source: ScenarioHistorySource::Snapshot,
                points: vec![ScenarioHistoryPoint {
                    captured_at: "2026-09-02T22:00:00Z".into(),
                    score: 1282,
                    from_play: false,
                }],
                pb_points: Vec::new(),
                plateau: PlateauInfo {
                    days_since_pb: 0.0,
                    plateaued: false,
                    cv: 0.0,
                    best: 1282.0,
                },
            }],
            rank_tiers: vec![
                RankTier {
                    name: "Iron".into(),
                    color: "#999999".into(),
                },
                RankTier {
                    name: "Bronze".into(),
                    color: "#FF9900".into(),
                },
                RankTier {
                    name: "Silver".into(),
                    color: "#CBD9E6".into(),
                },
                RankTier {
                    name: "Gold".into(),
                    color: "#CAB148".into(),
                },
            ],
            scenario_metrics: std::collections::BTreeMap::from([(
                "VT Pasu Novice S5".to_string(),
                kovaaks_core::Metrics {
                    avg_score: 1280.0,
                    high_score: 1282.0,
                    avg_improvement_pct: Some(5.0),
                    high_improvement_pct: Some(2.0),
                    samples: 2,
                },
            )]),
        };
        let json = serde_json::to_string(&detail).unwrap();
        for key in [
            "\"scenario_ranks\"",
            "\"leaderboard_rank\"",
            "\"rank_tier\"",
            "\"snapshot_history\"",
            "\"from_play\"",
        ] {
            assert!(json.contains(key), "missing {key} in {json}");
        }
        assert!(
            !json.contains("leaderboardRank"),
            "camelCase leaked: {json}"
        );

        let calendar = PlaysCalendarDto {
            days: vec![PlayDayDto {
                date: "2026-09-10".into(),
                plays: 2,
            }],
        };
        let json = serde_json::to_string(&calendar).unwrap();
        assert!(
            json.contains("\"days\"") && json.contains("\"date\"") && json.contains("\"plays\""),
            "calendar DTO must stay snake_case: {json}"
        );
    }

    #[test]
    fn preset_prefills_from_registry_and_local_snapshot() {
        use kovaaks_core::{BenchmarkProgress, CategoryProgress, ScenarioEntry};

        let path = std::env::temp_dir().join(format!(
            "kairos-preset-{}-{}.db",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let store = Store::open(&path).unwrap();
        let progress = BenchmarkProgress {
            benchmark_progress: 1000.0,
            overall_rank: 3,
            categories: vec![(
                "Clicking".to_string(),
                CategoryProgress {
                    benchmark_progress: 1000.0,
                    category_rank: 3,
                    rank_maxes: vec![100.0, 200.0, 300.0, 400.0],
                    scenarios: vec![(
                        "VT Pasu Novice S5".to_string(),
                        ScenarioEntry {
                            score: 1234.0,
                            leaderboard_rank: 1,
                            scenario_rank: 3,
                            rank_maxes: vec![555.0, 660.0, 745.0, 800.0],
                            leaderboard_id: 98059,
                        },
                    )],
                },
            )],
        };
        store
            .record_snapshot("76561190000000001", 459, &progress, chrono::Utc::now())
            .unwrap();

        let preset =
            crate::commands::bench_preset_from(&Registry, &store, "76561190000000001", 459)
                .expect("registry preset");
        assert_eq!(preset.name, "Voltaic S5 Novice");
        assert_eq!(preset.abbreviation, "VT");
        assert_eq!(preset.tier_names, vec!["Iron", "Bronze", "Silver", "Gold"]);
        assert_eq!(preset.tier_colors[0], "#999999");
        assert_eq!(preset.scenarios.len(), 1);
        assert_eq!(preset.scenarios[0].scenario, "VT Pasu Novice S5");
        assert_eq!(
            preset.scenarios[0].thresholds,
            vec![555.0, 660.0, 745.0, 800.0],
            "thresholds come verbatim from the registry ladder"
        );
        assert_eq!(preset.scenarios[0].subcategory, "Clicking");

        drop(store);
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
        }
    }

    #[test]
    fn settings_roundtrip_with_defaults() {
        let json = serde_json::to_string(&AppSettings::default()).unwrap();
        let back: AppSettings = serde_json::from_str(&json).unwrap();
        assert_eq!(back, AppSettings::default());
        assert_eq!(back.sync_interval_hours, 6);
        // Corrupt blob falls back to defaults, never panics.
        let corrupt: Option<AppSettings> = serde_json::from_str("{oops").ok();
        assert_eq!(corrupt, None);
    }

    #[test]
    fn ladder_from_rows_sorts_and_dedups() {
        assert_eq!(
            ladder_from_rows(&[1000.0, 500.0, 1000.0, 2000.0]),
            vec![500, 1000, 2000]
        );
        assert!(ladder_from_rows(&[]).is_empty());
    }

    #[test]
    fn next_rank_picks_threshold_strictly_above_progress() {
        let difficulty = Difficulty {
            name: "Test".into(),
            kovaaks_benchmark_id: 1,
            sharecode: String::new(),
            rank_colors: vec![
                RankTier {
                    name: "Bronze".into(),
                    color: "#000".into(),
                },
                RankTier {
                    name: "Silver".into(),
                    color: "#111".into(),
                },
                RankTier {
                    name: "Gold".into(),
                    color: "#222".into(),
                },
            ],
            categories: Vec::new(),
            scenario_selection: None,
        };
        let ladder = [500, 1000, 2000];
        let (name, delta) = next_rank_from_ladder(400, &ladder, &difficulty);
        assert_eq!(name.as_deref(), Some("Bronze"));
        assert_eq!(delta, Some(100));
        let (name, delta) = next_rank_from_ladder(500, &ladder, &difficulty);
        assert_eq!(name.as_deref(), Some("Silver"));
        assert_eq!(delta, Some(500));
        let (name, delta) = next_rank_from_ladder(2000, &ladder, &difficulty);
        assert_eq!(name, None);
        assert_eq!(delta, None);
        let (name, delta) = next_rank_from_ladder(0, &[], &difficulty);
        assert_eq!(name, None);
        assert_eq!(delta, None);
    }

    /// The deep-launch URI must match KovaaK's official scheme exactly:
    /// steam app id 824270, jump-to-scenario, spaces as %20.
    #[test]
    fn scenario_uri_matches_kovaaks_deeplink_scheme() {
        assert_eq!(
            kovaaks_scenario_uri("VT Pasu Advanced S5"),
            "steam://run/824270/?action=jump-to-scenario;name=VT%20Pasu%20Advanced%20S5"
        );
        assert_eq!(
            kovaaks_scenario_uri("Gravity Strafes a+"),
            "steam://run/824270/?action=jump-to-scenario;name=Gravity%20Strafes%20a+"
        );
    }

    /// The benchmark launcher uses the official playlist deep link.
    #[test]
    fn playlist_uri_matches_kovaaks_deeplink_scheme() {
        assert_eq!(
            kovaaks_playlist_uri("KovaaKsQuestingSunsetorangeSmg"),
            "steam://run/824270/?action=jump-to-playlist;sharecode=KovaaKsQuestingSunsetorangeSmg"
        );
    }

    /// The tray's plain launch item opens the game without an action param.
    #[test]
    fn kovaaks_open_uri_is_the_plain_run_link() {
        assert_eq!(kovaaks_open_uri(), "steam://run/824270/");
    }

    fn preview_scenario(
        scenario: &str,
        subcategory: &str,
        score: f64,
        thresholds: Vec<f64>,
    ) -> CustomScenarioDto {
        CustomScenarioDto {
            scenario: scenario.into(),
            category: "Cat".into(),
            subcategory: subcategory.into(),
            thresholds,
            score,
            tier: 0,
            tier_name: None,
            next_threshold: None,
            delta: None,
        }
    }

    fn preview_bench(rule: &str, scenarios: Vec<CustomScenarioDto>) -> CustomBenchDto {
        CustomBenchDto {
            benchmark_id: 0,
            name: "Preview test".into(),
            abbreviation: "PT".into(),
            color: "#b08d57".into(),
            tier_colors: Vec::new(),
            rule: rule.into(),
            top_n: 0,
            tier_names: vec!["Bronze".into(), "Silver".into()],
            scenarios,
            rank_index: 0,
            complete: false,
            energy: 0.0,
            rank: None,
            next_rank_name: None,
            subcategories: Vec::new(),
        }
    }

    /// An invalid draft is normal mid-edit: the preview comes back Unranked
    /// (never an error) and still counts the distinct non-empty subcategories.
    #[test]
    fn custom_bench_preview_falls_back_to_unranked_on_invalid_draft() {
        let mut bench = preview_bench(
            "all",
            vec![
                preview_scenario("A", "Main", 150.0, vec![100.0]),
                preview_scenario("B", "Aim", 250.0, vec![100.0]),
                preview_scenario("C", "  ", 50.0, vec![100.0]),
            ],
        );
        // No name: validate() rejects the draft before ranking.
        bench.name = String::new();
        let preview = commands::preview_of(&bench);
        assert_eq!(preview.rank, 0);
        assert_eq!(preview.energy, 0.0);
        assert_eq!(preview.subcategories, 2);
    }

    /// The happy path runs the real rule: "all" takes the subcategory floor.
    #[test]
    fn custom_bench_preview_uses_the_real_all_rule() {
        let bench = preview_bench(
            "all",
            vec![
                preview_scenario("A", "Main", 150.0, vec![100.0, 200.0]),
                preview_scenario("B", "Main", 250.0, vec![100.0, 200.0]),
            ],
        );
        let preview = commands::preview_of(&bench);
        assert_eq!(preview.rank, 1);
        assert_eq!(preview.energy, 1.0);
        assert_eq!(preview.subcategories, 1);
    }

    /// Energy uses `harmonic_strict`: one unplayed subcategory (energy 0)
    /// zeroes the bench instead of the plain harmonic mean sneaking past.
    #[test]
    fn custom_bench_preview_energy_is_strict() {
        let bench = preview_bench(
            "energy",
            vec![
                preview_scenario("A", "Main", 250.0, vec![100.0, 200.0]),
                preview_scenario("B", "Aim", 0.0, vec![100.0, 200.0]),
            ],
        );
        let preview = commands::preview_of(&bench);
        assert_eq!(preview.rank, 0);
        assert_eq!(preview.energy, 0.0);
        assert_eq!(preview.subcategories, 2);
    }
}
