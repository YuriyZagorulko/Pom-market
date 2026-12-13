//! Host-side orchestration for `pom-clob-capture` (Docker only; no trading).

mod config;
mod db;
mod docker;
mod gate;
pub mod hdd;
pub mod reconcile;
pub mod resilience;
mod server;
mod singleton;

pub use crate::clob_capture::SupervisorState;
pub use config::SupervisorConfig;
pub use db::load_capture_health;
pub use gate::{
    admin_recording_status, admin_recording_status_label, process_running, recording_phase,
    recording_state_label,
    AdminRecordingStatus, RecordingPhase,
};
pub use reconcile::reconcile_once;
pub use server::run_server;
pub use singleton::acquire_singleton_lock;
