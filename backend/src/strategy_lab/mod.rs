//! Strategy Lab — orchestrates historical GDSM replays for fair comparison.

mod allowlist;
mod fingerprint;
mod orchestrator;
mod store;

pub use allowlist::{merge_baseline_with_overrides, validate_variant_overrides, variant_allowlist};
pub use fingerprint::{config_hash, dataset_fingerprint, DATASET_FINGERPRINT_VERSION};
pub use orchestrator::{
    build_progress_report, can_start, cancel_experiment, compute_progress, start_experiment,
    tick_strategy_lab_experiments,
};
pub use store::{
    add_variant, build_variant_replay_config, clone_variant, create_experiment, get_experiment,
    list_experiments, list_variants, lock_experiment, patch_experiment_draft,
    soft_delete_experiment, ExperimentRow, VariantRow,
};
