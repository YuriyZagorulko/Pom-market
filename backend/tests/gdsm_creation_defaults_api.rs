//! GDSM strategy creation through the HTTP API (`pommarket_test` only):
//! - `GET /api/v1/gdsm/profile` serves what a create without `config` stores;
//! - a UI-style create (no `config`) gets the one strategy profile at its bankroll:
//!   automatic selection, a 300 s scan pause, market rotation, market slots;
//! - patch refuses a scan interval the worker cannot honour and keeps the stored value;
//! - the selection status reports the interval the worker uses;
//! - a strategy stored before these defaults keeps its manual selection and 900 s pause.

mod common;
mod test_support;

use common::TestApi;
use reqwest::StatusCode;
use serde_json::{json, Value};
use uuid::Uuid;

async fn paper_account(migration: &sqlx::PgPool, email: &str) -> Uuid {
    let user: Uuid = sqlx::query_scalar("SELECT id FROM users WHERE email = $1")
        .bind(email)
        .fetch_one(migration)
        .await
        .unwrap();
    sqlx::query_scalar(
        "INSERT INTO trading_accounts (user_id, name, operating_mode, account_type, status)
         VALUES ($1,'Paper','paper_trading','paper','connected') RETURNING id",
    )
    .bind(user)
    .fetch_one(migration)
    .await
    .unwrap()
}

async fn get(api: &TestApi, token: &str, path: &str) -> Value {
    let (st, body) = api.request_json("GET", path, Some(token), None).await;
    assert_eq!(st, StatusCode::OK, "{path}: {body}");
    body
}

/// A decimal served as a JSON string, compared by value ("500" == "500.00").
fn usd(v: &Value) -> rust_decimal::Decimal {
    v.as_str()
        .unwrap_or_else(|| panic!("not a decimal string: {v}"))
        .parse()
        .unwrap()
}

fn cfg_of(detail: &Value) -> &Value {
    &detail["strategy"]["config"]
}

#[tokio::test]
#[ignore = "requires PostgreSQL pommarket_test"]
async fn new_strategies_start_with_the_live_paper_defaults() {
    let api = TestApi::boot().await;
    let migration = pommarket::db::connect(&std::env::var("MIGRATION_DATABASE_URL").unwrap())
        .await
        .unwrap();
    let admin = api
        .login_user(
            &std::env::var("BOOTSTRAP_ADMIN_EMAIL").unwrap(),
            &std::env::var("BOOTSTRAP_ADMIN_PASSWORD").unwrap(),
        )
        .await;
    let email = "gdsm-defaults@example.com";
    let pass = api.invite_user(&admin, email, "Defaults").await;
    let user = api.login_user(email, &pass).await;
    let account = paper_account(&migration, email).await;

    // Profile = what a create without config stores.
    let (st, profile) = api
        .request_json("GET", "/api/v1/gdsm/profile", Some(&user), None)
        .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(profile["selection_mode"], "automatic");
    assert_eq!(profile["selection_scan_interval_secs"], 300);
    assert_eq!(profile["market_rotation"]["enabled"], true);
    assert_eq!(profile["technical_max_markets"], 84);
    assert_eq!(profile["max_concurrent_markets"], 42);
    assert_eq!(profile["max_open_orders"], 126);

    // UI-style create: name, account, modes, bankroll; no config.
    let created = api
        .send(
            "POST",
            "/api/v1/gdsm",
            &user,
            json!({
                "trading_account_id": account,
                "name": "Defaults",
                "quote_mode": "hybrid",
                "sim_mode": "conservative",
                "bankroll_usd": "10000"
            }),
        )
        .await;
    assert_eq!(created["execution"], "paper");
    let id = created["id"].as_str().unwrap().to_string();
    let detail = get(&api, &user, &format!("/api/v1/gdsm/{id}")).await;
    let cfg = cfg_of(&detail);
    let live = get(&api, &user, &format!("/api/v1/gdsm/{id}?live=true")).await;
    assert_eq!(live["strategy"]["id"], detail["strategy"]["id"]);
    assert!(live.get("diagnostics").is_some());
    assert!(live["journal"]
        .as_array()
        .is_some_and(|rows| rows.len() <= 200));
    assert!(detail.get("diagnostics").is_some());

    assert_eq!(cfg["selection_mode"], "automatic");
    assert_eq!(cfg["selection_scan_interval_secs"], 300);
    assert_eq!(cfg["market_rotation"]["enabled"], true);
    assert!(cfg["maker_quoting"].is_object());
    assert_eq!(cfg["hybrid_exit"]["allow_sell"], true);
    for gone in ["hold_first", "first_leg_passive_entry", "order_replacement_policy"] {
        assert!(cfg.get(gone).is_none(), "{gone} is still served");
    }
    assert_eq!(cfg["max_pair_cost"], "0.98");
    assert_eq!(cfg["min_net_edge"], "0.01");
    assert_eq!(cfg["max_order_age_secs"], 0);
    assert_eq!(cfg["second_leg_window_secs"], 2_592_000);
    assert_eq!(
        usd(&cfg["max_unpaired_per_market_usd"]),
        "500.00".parse().unwrap()
    );
    assert_eq!(
        usd(&cfg["max_unpaired_total_usd"]),
        "2100.00".parse().unwrap()
    );
    assert_eq!(detail["strategy"]["status"], "draft");
    let ledger = get(&api, &user, &format!("/api/v1/gdsm/{id}/orders")).await;
    assert_eq!(ledger["orders"], json!([]));
    assert!(ledger.get("pagination").is_none());
    let page = get(
        &api,
        &user,
        &format!("/api/v1/gdsm/{id}/orders?limit=5&offset=0"),
    )
    .await;
    assert_eq!(page["orders"], ledger["orders"]);
    assert_eq!(page["capital"], ledger["capital"]);
    assert_eq!(
        page["pagination"],
        json!({"limit": 5, "offset": 0, "total": 0})
    );

    // The profile is persisted with bankroll-dependent formatting for its cash caps.
    let mut expected = profile.clone();
    let mut stored = cfg.clone();
    for c in [&mut expected, &mut stored] {
        for k in [
            "max_unpaired_per_market_usd",
            "max_unpaired_total_usd",
            "max_event_group_unpaired_usd",
            "shared_event_exposure_usd",
        ] {
            c.as_object_mut().unwrap().remove(k); // bankroll-derived, formatted to the cent
        }
    }
    assert_eq!(
        stored, expected,
        "stored config must equal the served profile"
    );

    // A smaller bankroll rescales deployment and the derived caps; filters stay.
    let small = api
        .send(
            "POST",
            "/api/v1/gdsm",
            &user,
            json!({ "trading_account_id": account, "name": "Small", "bankroll_usd": "2000" }),
        )
        .await;
    let small_id = small["id"].as_str().unwrap();
    let small_detail = get(&api, &user, &format!("/api/v1/gdsm/{small_id}")).await;
    let small_cfg = cfg_of(&small_detail);
    assert_eq!(
        usd(&small_cfg["max_deployed_usd"]),
        "1400.00".parse().unwrap()
    );
    assert_eq!(
        usd(&small_cfg["max_unpaired_per_market_usd"]),
        "100.00".parse().unwrap()
    );
    assert_eq!(
        usd(&small_cfg["max_unpaired_total_usd"]),
        "420.00".parse().unwrap()
    );
    assert_eq!(small_cfg["min_depth_usd"], "50");

    // Patch: an interval the worker cannot honour is refused and nothing changes.
    for bad in [5, 15, 30, 59] {
        let mut patched = cfg.clone();
        patched["selection_scan_interval_secs"] = json!(bad);
        let (st, body) = api
            .request_json(
                "PATCH",
                &format!("/api/v1/gdsm/{id}"),
                Some(&user),
                Some(json!({ "config": patched })),
            )
            .await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "{bad}: {body}");
        assert!(
            body.to_string().contains("selection_scan_interval_secs"),
            "{body}"
        );
    }
    let mut inverted = cfg.clone();
    // Above the profile's order size ($50): the smallest order would exceed the largest.
    inverted["min_clip_usd"] = json!("60");
    let (st, _) = api
        .request_json(
            "PATCH",
            &format!("/api/v1/gdsm/{id}"),
            Some(&user),
            Some(json!({ "config": inverted })),
        )
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    let after = get(&api, &user, &format!("/api/v1/gdsm/{id}")).await;
    assert_eq!(cfg_of(&after), cfg, "a refused patch changes nothing");

    let mut ok = cfg.clone();
    ok["selection_scan_interval_secs"] = json!(120);
    let (st, body) = api
        .request_json(
            "PATCH",
            &format!("/api/v1/gdsm/{id}"),
            Some(&user),
            Some(json!({ "config": ok })),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{body}");
    let (st, selection) = api
        .request_json(
            "GET",
            &format!("/api/v1/gdsm/{id}/selection"),
            Some(&user),
            None,
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{selection}");
    assert_eq!(selection["scan_interval_secs"], 120);
    assert_eq!(selection["configured_scan_interval_secs"], 120);
    assert_eq!(selection["selection_mode"], "automatic");

    // A strategy stored before these defaults (config without the selection fields).
    let mut legacy = serde_json::to_value(pommarket::gdsm::paper_10k()).unwrap();
    for k in [
        "selection_mode",
        "selection_scan_interval_secs",
        "market_rotation",
    ] {
        legacy.as_object_mut().unwrap().remove(k);
    }
    sqlx::query("UPDATE gdsm_strategies SET config = $2 WHERE id = $1")
        .bind(Uuid::parse_str(small_id).unwrap())
        .bind(&legacy)
        .execute(&migration)
        .await
        .unwrap();
    let (st, legacy_sel) = api
        .request_json(
            "GET",
            &format!("/api/v1/gdsm/{small_id}/selection"),
            Some(&user),
            None,
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{legacy_sel}");
    assert_eq!(legacy_sel["selection_mode"], "manual");
    assert_eq!(legacy_sel["scan_interval_secs"], 900);
    let stored: Value = sqlx::query_scalar("SELECT config FROM gdsm_strategies WHERE id = $1")
        .bind(Uuid::parse_str(small_id).unwrap())
        .fetch_one(&migration)
        .await
        .unwrap();
    assert_eq!(
        stored, legacy,
        "reading an existing strategy never rewrites its config"
    );
}

/// The profile is applied when the caller sends the served profile back as `config`: what
/// the API serves is what the row stores and what every reader gets.
#[tokio::test]
#[ignore = "requires PostgreSQL pommarket_test"]
async fn a_served_profile_is_stored_as_served() {
    let api = TestApi::boot().await;
    let migration = pommarket::db::connect(&std::env::var("MIGRATION_DATABASE_URL").unwrap())
        .await
        .unwrap();
    let admin = api
        .login_user(
            &std::env::var("BOOTSTRAP_ADMIN_EMAIL").unwrap(),
            &std::env::var("BOOTSTRAP_ADMIN_PASSWORD").unwrap(),
        )
        .await;
    let email = "gdsm-served-profile@example.com";
    let pass = api.invite_user(&admin, email, "Profile").await;
    let user = api.login_user(email, &pass).await;
    let account = paper_account(&migration, email).await;

    let path = "/api/v1/gdsm/profile?profile=adaptive_maker_inventory&bankroll=10000";
    let profile = get(&api, &user, path).await;
    assert_eq!(profile["max_pair_cost"], "0.98");
    assert!(profile["maker_quoting"].is_object());
    assert_eq!(profile["hybrid_exit"]["allow_sell"], true);
    assert!(profile["hybrid_exit"].get("loss_exit").is_none_or(Value::is_null));
    assert_eq!(
        profile,
        serde_json::to_value(pommarket::gdsm::profiles::adaptive_maker_inventory_config(
            "10000".parse().unwrap(),
        ))
        .unwrap(),
        "the API serves the library profile"
    );
    // A strategy created without `config` starts with the same profile.
    assert_eq!(get(&api, &user, "/api/v1/gdsm/profile").await, profile);
    for bad in [
        "/api/v1/gdsm/profile?profile=nope&bankroll=10000",
        "/api/v1/gdsm/profile?profile=balanced_adaptive&bankroll=10000",
        "/api/v1/gdsm/profile?profile=adaptive_maker_inventory",
        "/api/v1/gdsm/profile?profile=adaptive_maker_inventory&bankroll=0",
    ] {
        let (st, body) = api.request_json("GET", bad, Some(&user), None).await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "{bad}: {body}");
    }

    let created = api
        .send(
            "POST",
            "/api/v1/gdsm",
            &user,
            json!({
                "trading_account_id": account,
                "name": "Adaptive Maker Inventory",
                "quote_mode": "hybrid",
                "sim_mode": "conservative",
                "bankroll_usd": "10000",
                "config": profile
            }),
        )
        .await;
    assert_eq!(created["execution"], "paper");
    let id = created["id"].as_str().unwrap().to_string();
    let detail = get(&api, &user, &format!("/api/v1/gdsm/{id}")).await;
    let live = get(&api, &user, &format!("/api/v1/gdsm/{id}?live=true")).await;
    let stored: Value = sqlx::query_scalar("SELECT config FROM gdsm_strategies WHERE id = $1")
        .bind(Uuid::parse_str(&id).unwrap())
        .fetch_one(&migration)
        .await
        .unwrap();
    assert_eq!(cfg_of(&detail), &stored, "detail serves the stored row");
    assert_eq!(
        cfg_of(&live),
        &stored,
        "the live view serves the stored row"
    );

    let mut expected = profile.clone();
    let mut got = stored.clone();
    for c in [&mut expected, &mut got] {
        for k in [
            "max_unpaired_per_market_usd",
            "max_unpaired_total_usd",
            "max_event_group_unpaired_usd",
            "shared_event_exposure_usd",
        ] {
            c.as_object_mut().unwrap().remove(k); // bankroll-derived, formatted to the cent
        }
    }
    assert_eq!(got, expected, "stored config must equal the served profile");
    for (k, v) in [
        ("max_unpaired_per_market_usd", "500"),
        ("max_event_group_unpaired_usd", "750"),
        ("max_unpaired_total_usd", "2100"),
    ] {
        assert_eq!(usd(&stored[k]), v.parse().unwrap(), "{k}");
    }

    // A UI-style patch (the whole stored config with one field changed) keeps the rest.
    let mut patched = stored.clone();
    patched["selection_scan_interval_secs"] = json!(120);
    let (st, body) = api
        .request_json(
            "PATCH",
            &format!("/api/v1/gdsm/{id}"),
            Some(&user),
            Some(json!({ "config": patched })),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{body}");
    let after = get(&api, &user, &format!("/api/v1/gdsm/{id}")).await;
    let mut after_cfg = cfg_of(&after).clone();
    for c in [&mut after_cfg, &mut patched] {
        for k in [
            "max_unpaired_per_market_usd",
            "max_unpaired_total_usd",
            "max_event_group_unpaired_usd",
            "shared_event_exposure_usd",
        ] {
            c.as_object_mut().unwrap().remove(k); // re-derived from the bankroll on patch
        }
    }
    assert_eq!(after_cfg, patched);

    // A create without `config` stores the same profile; no removed setting appears.
    let plain = api
        .send(
            "POST",
            "/api/v1/gdsm",
            &user,
            json!({ "trading_account_id": account, "name": "Plain", "bankroll_usd": "10000" }),
        )
        .await;
    let plain_id = plain["id"].as_str().unwrap();
    let plain_detail = get(&api, &user, &format!("/api/v1/gdsm/{plain_id}")).await;
    for k in [
        "first_leg_selection",
        "first_leg_quote",
        "pair_sizing",
        "second_leg_full_remainder",
        "completion_reserve_pct",
        "first_leg_preferred",
    ] {
        assert!(
            cfg_of(&plain_detail).get(k).is_none(),
            "{k} on a default strategy"
        );
    }
}
