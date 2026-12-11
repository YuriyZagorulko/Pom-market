//! HTTP gates of the trading lifecycle (`pommarket_test` only):
//! - EMERGENCY STOP records reason, operator and time; no automatic return to RUN;
//! - returning to RUN requires a passing reconciliation;
//! - HARD CLOSE requires the typed confirmation and a current Liquidation Preview;
//! - safe deployment: prepare = SOFT CLOSE only (never liquidates), readiness checks;
//! - Trading Control Center, positions risk and residual endpoints respond.

mod common;
mod test_support;

use common::TestApi;
use reqwest::StatusCode;
use serde_json::json;
use uuid::Uuid;

#[tokio::test]
#[ignore = "requires PostgreSQL pommarket_test"]
async fn lifecycle_api_gates() {
    let api = TestApi::boot().await;
    let migration = pommarket::db::connect(&std::env::var("MIGRATION_DATABASE_URL").unwrap())
        .await
        .unwrap();
    let admin = api
        .login_user("admin@example.com", "admin-password-1")
        .await;
    let pass = api
        .invite_user(&admin, "lifecycle-api@example.com", "Lifecycle")
        .await;
    let user = api.login_user("lifecycle-api@example.com", &pass).await;
    let account: Uuid = Uuid::parse_str(
        api.send(
            "POST",
            "/api/v1/accounts",
            &user,
            json!({
                "name": "Lifecycle",
                "signature_type": "eoa",
                "signer_address": "0x70997970C51812dc3A010C7d01b50e0d17dc79C8",
                "funder_address": "0x70997970C51812dc3A010C7d01b50e0d17dc79C8"
            }),
        )
        .await["id"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    sqlx::query("UPDATE trading_accounts SET operating_mode = 'paper_trading' WHERE id = $1")
        .bind(account)
        .execute(&migration)
        .await
        .unwrap();

    // --- EMERGENCY STOP -------------------------------------------------------
    let (st, _) = api
        .request_json(
            "POST",
            &format!("/api/v1/accounts/{account}/trading-control/kill-switch/activate"),
            Some(&user),
            Some(json!({})),
        )
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "confirmation is required");
    api.send(
        "POST",
        &format!("/api/v1/accounts/{account}/trading-control/kill-switch/activate"),
        &user,
        json!({"confirm": true, "reason": "venue incident"}),
    )
    .await;
    let center = api
        .send("GET", "/api/v1/trading-control-center", &user, json!(null))
        .await;
    let row = center["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["id"] == json!(account))
        .unwrap()
        .clone();
    assert_eq!(row["mode"], "EMERGENCY_STOP");
    assert_eq!(row["reason"], "venue incident");
    assert_eq!(row["changed_by"], "lifecycle-api@example.com");
    assert!(row["changed_at"].is_string());
    assert_eq!(center["live_trading_enabled"], false);
    let audit: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM audit_log WHERE action = 'account_kill_switch_on' AND target = $1
           AND metadata->>'reason' = 'venue incident'",
    )
    .bind(account.to_string())
    .fetch_one(&migration)
    .await
    .unwrap();
    assert_eq!(audit, 1);

    // --- RUN requires a passing reconciliation ---------------------------------
    sqlx::query(
        "INSERT INTO orders (user_id, trading_account_id, client_order_id, operating_mode, order_type, side, token_id, limit_price, size_shares, status, origin, position_reserved_usd, fee_reserved_usd)
         SELECT user_id, id, gen_random_uuid(), 'paper_trading', 'FAK', 'buy', 'tok-recon', 0.5, 10, 'submitted', 'copy', 0, 0
         FROM trading_accounts WHERE id = $1",
    )
    .bind(account)
    .execute(&migration)
    .await
    .unwrap();
    let (st, body) = api
        .request_json(
            "POST",
            &format!("/api/v1/accounts/{account}/trading-control/kill-switch/deactivate"),
            Some(&user),
            Some(json!({"confirm": true})),
        )
        .await;
    assert_eq!(st, StatusCode::CONFLICT, "{body}");
    assert!(body["error"]
        .as_str()
        .unwrap()
        .contains("reconciliation failed"));
    let state: String =
        sqlx::query_scalar("SELECT trading_control_state FROM trading_accounts WHERE id = $1")
            .bind(account)
            .fetch_one(&migration)
            .await
            .unwrap();
    assert_eq!(
        state, "kill_switch",
        "a failed reconciliation keeps trading blocked"
    );
    sqlx::query("UPDATE orders SET status = 'cancelled' WHERE trading_account_id = $1")
        .bind(account)
        .execute(&migration)
        .await
        .unwrap();
    let rec = api
        .send(
            "POST",
            &format!("/api/v1/accounts/{account}/reconcile"),
            &user,
            json!({}),
        )
        .await;
    assert_eq!(rec["ok"], true, "{rec}");
    api.send(
        "POST",
        &format!("/api/v1/accounts/{account}/trading-control/kill-switch/deactivate"),
        &user,
        json!({"confirm": true, "reason": "incident resolved"}),
    )
    .await;

    // --- Safe deployment --------------------------------------------------------
    let prep = api
        .send(
            "POST",
            "/api/v1/deployment/prepare",
            &user,
            json!({"confirm": true}),
        )
        .await;
    assert_eq!(prep["soft_closed_accounts"], json!([account]));
    assert_eq!(prep["readiness"]["liquidates"], false);
    let state: String =
        sqlx::query_scalar("SELECT trading_control_state FROM trading_accounts WHERE id = $1")
            .bind(account)
            .fetch_one(&migration)
            .await
            .unwrap();
    assert_eq!(state, "soft_close");
    let ready = api
        .send("GET", "/api/v1/deployment/readiness", &user, json!(null))
        .await;
    let acct = &ready["accounts"].as_array().unwrap()[0];
    assert_eq!(acct["checks"][0]["passed"], true, "{ready}");
    assert_eq!(acct["checks"][2]["passed"], true, "no live buys");
    assert_eq!(acct["checks"][3]["passed"], true, "reconciliation ok");

    // --- HARD CLOSE needs confirmation and a fresh preview ----------------------
    let (st, _) = api
        .request_json(
            "POST",
            &format!("/api/v1/accounts/{account}/hard-close"),
            Some(&user),
            Some(json!({"confirmation": "CLOSE ALL"})),
        )
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "preview required");
    let preview = api
        .send(
            "GET",
            &format!("/api/v1/accounts/{account}/hard-close/preview"),
            &user,
            json!(null),
        )
        .await;
    let pid = preview["preview_id"].as_str().unwrap().to_string();
    assert!(preview["gdsm"]["totals"].is_object(), "{preview}");
    assert!(preview["valid_until"].is_string());
    let (st, _) = api
        .request_json(
            "POST",
            &format!("/api/v1/accounts/{account}/hard-close"),
            Some(&user),
            Some(json!({"confirmation": "close all", "preview_id": pid})),
        )
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "exact phrase required");
    sqlx::query("UPDATE liquidation_previews SET valid_until = now() - interval '1 second' WHERE id = $1::uuid")
        .bind(&pid)
        .execute(&migration)
        .await
        .unwrap();
    let (st, body) = api
        .request_json(
            "POST",
            &format!("/api/v1/accounts/{account}/hard-close"),
            Some(&user),
            Some(json!({"confirmation": "CLOSE ALL", "preview_id": pid})),
        )
        .await;
    assert_eq!(st, StatusCode::CONFLICT, "{body}");
    assert!(body["error"].as_str().unwrap().contains("stale"));
    let preview = api
        .send(
            "GET",
            &format!("/api/v1/accounts/{account}/hard-close/preview"),
            &user,
            json!(null),
        )
        .await;
    let started = api
        .send(
            "POST",
            &format!("/api/v1/accounts/{account}/hard-close"),
            &user,
            json!({"confirmation": "CLOSE ALL", "preview_id": preview["preview_id"], "reason": "end of test"}),
        )
        .await;
    let op = started["operation_id"].as_str().unwrap();
    let detail = api
        .send(
            "GET",
            &format!("/api/v1/accounts/{account}/hard-close/{op}"),
            &user,
            json!(null),
        )
        .await;
    assert!(
        detail["preview_generated_at"].is_string(),
        "the confirmed preview is kept: {detail}"
    );
    assert_eq!(detail["reason"], "end of test");
    let ops = api
        .send(
            "GET",
            &format!("/api/v1/accounts/{account}/hard-close-operations"),
            &user,
            json!(null),
        )
        .await;
    assert!(!ops["operations"].as_array().unwrap().is_empty());

    // --- Read endpoints ----------------------------------------------------------
    let risk = api
        .send("GET", "/api/v1/positions-risk", &user, json!(null))
        .await;
    assert_eq!(risk["alert_policy"], "notify_only");
    let residuals = api
        .send("GET", "/api/v1/residuals?status=all", &user, json!(null))
        .await;
    assert!(residuals["residuals"].is_array());
    let (st, _) = api
        .request_json("GET", "/api/v1/residuals?status=bogus", Some(&user), None)
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    let (st, _) = api
        .request_json(
            "GET",
            &format!("/api/v1/residuals/{}", Uuid::new_v4()),
            Some(&user),
            None,
        )
        .await;
    assert_eq!(st, StatusCode::NOT_FOUND);

    // Another user cannot read this account's control state.
    let pass2 = api
        .invite_user(&admin, "lifecycle-other@example.com", "Other")
        .await;
    let other = api.login_user("lifecycle-other@example.com", &pass2).await;
    let (st, _) = api
        .request_json(
            "POST",
            &format!("/api/v1/accounts/{account}/reconcile"),
            Some(&other),
            Some(json!({})),
        )
        .await;
    assert_ne!(st, StatusCode::OK);
}
