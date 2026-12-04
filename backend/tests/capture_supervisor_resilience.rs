//! Supervisor resilience helpers (no production deps).

use pommarket::capture_supervisor::resilience::{
    backoff_delay, is_transient_db_error, is_transient_docker_error,
};
use std::time::Duration;

#[test]
fn pool_timeout_is_transient() {
    assert!(is_transient_db_error(
        "pool timed out while waiting for an open connection"
    ));
}

#[test]
fn docker_connect_errors_are_transient() {
    assert!(is_transient_docker_error(
        "Cannot connect to the Docker daemon"
    ));
}

#[test]
fn backoff_caps_at_sixty_seconds() {
    let max = Duration::from_secs(60);
    let delay = backoff_delay(50, Duration::from_millis(500), max);
    assert!(delay <= max);
}
