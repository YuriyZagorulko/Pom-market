//! Historical recording API + WireMock supervisor (pommarket_test only).

mod common;
mod test_support;

#[path = "helpers/capture_supervisor_mocks.rs"]
mod capture_supervisor_mocks;

use std::env;
use std::time::Duration;

use capture_supervisor_mocks::{audit_actions, reset_supervisor, wiremock_report};
use common::TestApi;
use serde_json::json;
use test_support::assert_all_test_database_urls;
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const SUP_TOKEN: &str = "recording-test-token";

fn set_supervisor_env(url: &str) {
    env::set_var("CAPTURE_SUPERVISOR_URL", url);
    env::set_var("CAPTURE_SUPERVISOR_TOKEN", SUP_TOKEN);
    env::set_var("CAPTURE_RECORDING_START_WAIT_SECS", "0");
    env::set_var("CAPTURE_RECORDING_STOP_WAIT_SECS", "0");
    env::set_var("CAPTURE_RECORDING_TRUST_SUPERVISOR", "true");
    env::set_var("CAPTURE_SUPERVISOR_HTTP_TIMEOUT_SECS", "2");
}

async fn admin_token(api: &TestApi) -> String {
    api.login_user("admin@example.com", "admin-password-1")
        .await
}

async fn supervisor_row(api: &TestApi) -> (String, i64, String) {
    let mut tx = pommarket::db::begin_as(&api.worker, None, "worker")
        .await
        .expect("worker tx");
    let row: (String, i64, String) = sqlx::query_as(
        "SELECT supervisor_desired, supervisor_version, supervisor_operation FROM clob_capture_settings WHERE id = 1",
    )
    .fetch_one(&mut *tx)
    .await
    .unwrap();
    tx.commit().await.ok();
    row
}

async fn mock_start_ok(server: &MockServer) {
    Mock::given(method("POST"))
        .and(path("/start"))
        .and(header("authorization", format!("Bearer {SUP_TOKEN}")))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(wiremock_report("running", "running", true, None)),
        )
        .mount(server)
        .await;
}

async fn mock_stop_ok(server: &MockServer) {
    Mock::given(method("POST"))
        .and(path("/stop"))
        .and(header("authorization", format!("Bearer {SUP_TOKEN}")))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(wiremock_report("stopped", "stopped", true, None)),
        )
        .mount(server)
        .await;
}

#[tokio::test]
#[ignore = "requires PostgreSQL pommarket_test"]
async fn recording_start_and_stop_wiremock() {
    assert_all_test_database_urls();
    let mock = MockServer::start().await;
    set_supervisor_env(&mock.uri());
    mock_start_ok(&mock).await;
    mock_stop_ok(&mock).await;
    let api = TestApi::boot().await;
    reset_supervisor(&api.worker).await;
    let token = admin_token(&api).await;
    let (status, body) = api
        .request_json(
            "POST",
            "/api/v1/historical-data/recording/start",
            Some(&token),
            Some(json!({})),
        )
        .await;
    assert_eq!(status, 200, "{body:?}");
    let (desired, _, op) = supervisor_row(&api).await;
    assert_eq!(desired, "running");
    assert_eq!(op, "idle");
    let actions = audit_actions(&api.worker).await;
    assert!(actions.iter().any(|a| a == "recording_start_requested"));
    assert!(actions.iter().any(|a| a == "recording_started"));
    let (status, _body) = api
        .request_json(
            "POST",
            "/api/v1/historical-data/recording/stop",
            Some(&token),
            Some(json!({})),
        )
        .await;
    assert_eq!(status, 200);
    let (desired, _, _) = supervisor_row(&api).await;
    assert_eq!(desired, "stopped");
}

#[tokio::test]
#[ignore = "requires PostgreSQL pommarket_test"]
async fn recording_supervisor_unreachable_preserves_desired() {
    assert_all_test_database_urls();
    env::set_var("CAPTURE_SUPERVISOR_URL", "http://127.0.0.1:1");
    env::set_var("CAPTURE_SUPERVISOR_TOKEN", SUP_TOKEN);
    env::remove_var("CAPTURE_RECORDING_TRUST_SUPERVISOR");
    let api = TestApi::boot().await;
    reset_supervisor(&api.worker).await;
    let token = admin_token(&api).await;
    let (status, _body) = api
        .request_json(
            "POST",
            "/api/v1/historical-data/recording/start",
            Some(&token),
            Some(json!({})),
        )
        .await;
    assert_eq!(status, 503);
    let (desired, version, _) = supervisor_row(&api).await;
    assert_eq!(desired, "running");
    assert!(version >= 1);
    let actions = audit_actions(&api.worker).await;
    assert!(actions.contains(&"recording_start_requested".to_string()));
    assert!(actions.contains(&"recording_start_failed".to_string()));
}

#[tokio::test]
#[ignore = "requires PostgreSQL pommarket_test"]
async fn recording_supervisor_timeout() {
    assert_all_test_database_urls();
    let mock = MockServer::start().await;
    set_supervisor_env(&mock.uri());
    Mock::given(method("POST"))
        .and(path("/start"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_delay(Duration::from_secs(5))
                .set_body_json(wiremock_report("running", "running", true, None)),
        )
        .mount(&mock)
        .await;
    let api = TestApi::boot().await;
    reset_supervisor(&api.worker).await;
    let token = admin_token(&api).await;
    let (status, _) = api
        .request_json(
            "POST",
            "/api/v1/historical-data/recording/start",
            Some(&token),
            Some(json!({})),
        )
        .await;
    assert_eq!(status, 503);
    let (desired, _, _) = supervisor_row(&api).await;
    assert_eq!(desired, "running");
}

#[tokio::test]
#[ignore = "requires PostgreSQL pommarket_test"]
async fn recording_hdd_preflight_reported() {
    assert_all_test_database_urls();
    let mock = MockServer::start().await;
    set_supervisor_env(&mock.uri());
    Mock::given(method("POST"))
        .and(path("/start"))
        .respond_with(ResponseTemplate::new(200).set_body_json(wiremock_report(
            "running",
            "stopped",
            false,
            Some("uuid mismatch"),
        )))
        .mount(&mock)
        .await;
    let api = TestApi::boot().await;
    reset_supervisor(&api.worker).await;
    let token = admin_token(&api).await;
    let (status, _) = api
        .request_json(
            "POST",
            "/api/v1/historical-data/recording/start",
            Some(&token),
            Some(json!({})),
        )
        .await;
    assert!(status == 400 || status == 503);
    let (desired, _, _) = supervisor_row(&api).await;
    assert_eq!(desired, "running");
}

#[tokio::test]
#[ignore = "requires PostgreSQL pommarket_test"]
async fn recording_resume_calls_supervisor_when_desired_already_running() {
    assert_all_test_database_urls();
    let mock = MockServer::start().await;
    set_supervisor_env(&mock.uri());
    mock_start_ok(&mock).await;
    let api = TestApi::boot().await;
    reset_supervisor(&api.worker).await;
    sqlx::query(
        "UPDATE clob_capture_settings SET supervisor_desired = 'running', enabled = true, supervisor_operation = 'idle'
         WHERE id = 1",
    )
    .execute(&api.worker)
    .await
    .unwrap();
    let token = admin_token(&api).await;
    let (status, body) = api
        .request_json(
            "POST",
            "/api/v1/historical-data/recording/start",
            Some(&token),
            Some(json!({})),
        )
        .await;
    assert_eq!(status, 200, "{body:?}");
    assert_eq!(
        body.get("supervisor_desired").and_then(|v| v.as_str()),
        Some("running")
    );
    let actions = audit_actions(&api.worker).await;
    assert!(actions.contains(&"recording_start_requested".to_string()));
}

#[tokio::test]
#[ignore = "requires PostgreSQL pommarket_test"]
async fn recording_idempotent_start_stop() {
    assert_all_test_database_urls();
    let mock = MockServer::start().await;
    set_supervisor_env(&mock.uri());
    mock_start_ok(&mock).await;
    mock_stop_ok(&mock).await;
    let api = TestApi::boot().await;
    reset_supervisor(&api.worker).await;
    let token = admin_token(&api).await;
    let (_, _) = api
        .request_json(
            "POST",
            "/api/v1/historical-data/recording/start",
            Some(&token),
            Some(json!({})),
        )
        .await;
    let (_, body2) = api
        .request_json(
            "POST",
            "/api/v1/historical-data/recording/start",
            Some(&token),
            Some(json!({})),
        )
        .await;
    assert_eq!(
        body2.get("supervisor_desired").and_then(|v| v.as_str()),
        Some("running")
    );
    let (_, _) = api
        .request_json(
            "POST",
            "/api/v1/historical-data/recording/stop",
            Some(&token),
            Some(json!({})),
        )
        .await;
    let (_, body4) = api
        .request_json(
            "POST",
            "/api/v1/historical-data/recording/stop",
            Some(&token),
            Some(json!({})),
        )
        .await;
    assert_eq!(
        body4.get("supervisor_desired").and_then(|v| v.as_str()),
        Some("stopped")
    );
}

#[tokio::test]
#[ignore = "requires PostgreSQL pommarket_test"]
async fn recording_stale_supervisor_response() {
    assert_all_test_database_urls();
    let mock = MockServer::start().await;
    set_supervisor_env(&mock.uri());
    Mock::given(method("POST"))
        .and(path("/start"))
        .respond_with(ResponseTemplate::new(409).set_body_json(json!({ "error": "stale" })))
        .mount(&mock)
        .await;
    let api = TestApi::boot().await;
    reset_supervisor(&api.worker).await;
    let token = admin_token(&api).await;
    let (status, _) = api
        .request_json(
            "POST",
            "/api/v1/historical-data/recording/start",
            Some(&token),
            Some(json!({})),
        )
        .await;
    assert_eq!(status, 503);
}

#[tokio::test]
#[ignore = "requires PostgreSQL pommarket_test"]
async fn recording_parallel_start_stop() {
    assert_all_test_database_urls();
    let mock = MockServer::start().await;
    set_supervisor_env(&mock.uri());
    mock_start_ok(&mock).await;
    mock_stop_ok(&mock).await;
    let api = TestApi::boot().await;
    reset_supervisor(&api.worker).await;
    let token = admin_token(&api).await;
    let client = api.http.clone();
    let base = api.base.clone();
    let tok_start = token.clone();
    let tok_stop = token.clone();
    let h1 = tokio::spawn(async move {
        client
            .post(format!("{base}/api/v1/historical-data/recording/start"))
            .header("authorization", format!("Bearer {tok_start}"))
            .json(&json!({}))
            .send()
            .await
            .unwrap()
            .status()
    });
    let client2 = api.http.clone();
    let base2 = api.base.clone();
    let h2 = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(30)).await;
        client2
            .post(format!("{base2}/api/v1/historical-data/recording/stop"))
            .header("authorization", format!("Bearer {tok_stop}"))
            .json(&json!({}))
            .send()
            .await
            .unwrap()
            .status()
    });
    let (s1, s2) = tokio::join!(h1, h2);
    assert!(s1.unwrap().is_success() || s2.unwrap().is_success());
    let (desired, _, _) = supervisor_row(&api).await;
    assert!(desired == "running" || desired == "stopped");
}

#[tokio::test]
#[ignore = "requires PostgreSQL pommarket_test"]
async fn legacy_capture_cannot_enable() {
    assert_all_test_database_urls();
    env::remove_var("CAPTURE_SUPERVISOR_URL");
    let api = TestApi::boot().await;
    reset_supervisor(&api.worker).await;
    let token = admin_token(&api).await;
    let (status, _) = api
        .request_json(
            "POST",
            "/api/v1/historical-data/capture",
            Some(&token),
            Some(json!({ "enabled": true })),
        )
        .await;
    assert_eq!(status, 400);
}

#[tokio::test]
#[ignore = "requires PostgreSQL pommarket_test"]
async fn status_merges_supervisor_remote() {
    assert_all_test_database_urls();
    let mock = MockServer::start().await;
    env::set_var("CAPTURE_SUPERVISOR_URL", mock.uri());
    env::set_var("CAPTURE_SUPERVISOR_TOKEN", SUP_TOKEN);
    Mock::given(method("GET"))
        .and(path("/status"))
        .and(header("authorization", format!("Bearer {SUP_TOKEN}")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "supervisor": { "desired": "running", "version": 3, "operation": "idle" },
            "container": "stopped",
            "hdd": { "ok": false, "error": "marker missing" },
            "last_reconcile": null
        })))
        .mount(&mock)
        .await;
    let api = TestApi::boot().await;
    let token = admin_token(&api).await;
    let (_, body) = api
        .request_json("GET", "/api/v1/historical-data/status", Some(&token), None)
        .await;
    assert_eq!(
        body.get("supervisor_reachable").and_then(|v| v.as_bool()),
        Some(true)
    );
    assert_eq!(
        body.get("capture_container_reported")
            .and_then(|v| v.as_bool()),
        Some(false)
    );
}
