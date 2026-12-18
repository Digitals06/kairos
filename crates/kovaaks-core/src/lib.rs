//! kovaaks-core — domain, storage, HTTP and CSV ingest for the KovaaK's
//! companion app.
//!
//! No UI dependencies; consumed by the Tauri app crate. Offline-first: the
//! evxl benchmark registry is embedded at compile time.

pub mod bench_type;
pub mod consistency;
pub mod csv_ingest;
pub mod custom;
pub mod dashboard;
pub mod day;
pub mod error;
pub mod grind;
pub mod http;
pub mod kovaaks;
pub mod metrics;
pub mod overview;
pub mod rankcalc;
pub mod rankdiff;
pub mod ranks;
pub mod registry;
pub mod registry_update;
pub mod series;
pub mod steam;
pub mod store;
pub mod streaks;
pub mod sync;
pub mod types;
pub mod update_check;
pub mod weekly;

pub use error::{Error, Result};
pub use http::USER_AGENT;
pub use kovaaks::KovaaksClient;
pub use metrics::{
    compute, compute_trailing_30d, compute_window, metrics_for_benchmark,
    metrics_for_scenario_combined, metrics_for_scenario_plays, Metrics,
};
pub use rankdiff::{
    compute_rank_changes, engine_rank_for_snapshot, stored_to_progress, RankChange,
};
pub use ranks::{rank_for, rank_from_index, scenario_rank_tier};
pub use registry::Registry;
pub use series::improving_only;
pub use steam::EvxlClient;
pub use store::{SnapshotWrite, Store, StoredScenario, StoredSnapshot};
pub use sync::{ProgressSource, SyncEngine, SyncReport};
pub use types::{
    BenchmarkDef, BenchmarkProgress, CategoryProgress, Difficulty, PlayRecord, PlayerProfile,
    RankTier, ScenarioEntry,
};
