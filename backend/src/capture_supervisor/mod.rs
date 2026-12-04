//! Host-side orchestration for `pom-clob-capture` (Docker only; no trading).

mod config;
mod db;
mod docker;
mod gate;
mod singleton;
pub mod hdd;
pub mod reconcile;
pub mod resilience;
mod server;

pub use config::SupervisorConfig;
pub use crate::clob_capture::SupervisorState;
pub use gate::{
    admin_recording_status, admin_recording_status_label, process_running, recording_phase, AdminRecordingStatus, RecordingPhase,
};
pub use db::load_capture_health;
pub use reconcile::reconcile_once;
pub use server::run_server;
pub use singleton::acquire_singleton_lock;