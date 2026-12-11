//! E2E fixture (PAPER, `pommarket_e2e` only): GDSM positions built by real engine fills
//! through the store, for the Trading Lifecycle Playwright spec.
//!
//!   e2e_lifecycle_seed <trading_account_id>
//!   e2e_lifecycle_seed admin-create <email>    (password from E2E_ADMIN_PASSWORD)
//!   e2e_lifecycle_seed admin-disable <email>
//!
//! `admin-create` makes a per-run administrator for the spec. The harness generates its
//! password at runtime and passes it in the environment only, never in argv. `admin-disable`
//! suspends that administrator and overwrites its password hash with one for a fresh random
//! value, so the run's credentials stop working once the run ends.
//!
//! Creates one running paper strategy per market on the account:
//! - `e2e-yes`  : unpaired YES
//! - `e2e-no`   : unpaired NO
//! - `e2e-pair` : YES and NO (merge made uneconomic so both legs stay held)
//! - `e2e-thin` : unpaired YES (the spec thins its book: severe liquidity deterioration)
//!
//! Prints a JSON summary. Refuses any database other than `pommarket_e2e`.

use chrono::Utc;
use pommarket::db::connect;
use pommarket::gdsm::fixtures::rich_snap;
use pommarket::gdsm::{
    add_market, apply_snaps, create_strategy, set_status, Aggressor, CreateGdsm, Leg, ListedMarket,
    MarketSnap, Persisted, Print, QuoteMode, SimMode,
};
use rust_decimal::Decimal;
use serde_json::{json, Value};
use uuid::Uuid;

fn market(key: &str, title: &str, now: i64) -> MarketSnap {
    let mut s = rich_snap(now);
    s.condition_id = format!("cond-{key}");
    s.title = title.into();
    s.event_group = format!("grp-{key}");
    s.yes_token = format!("{key}-yes");
    s.no_token = format!("{key}-no");
    s.trades = vec![];
    s.book_ts = now;
    s.jump = Decimal::ZERO;
    s
}

fn e2e_url(var: &str) -> anyhow::Result<String> {
    let url = std::env::var(var)?;
    anyhow::ensure!(
        url.ends_with("/pommarket_e2e"),
        "refusing: not the pommarket_e2e database"
    );
    Ok(url)
}

/// Per-run E2E administrator: created on start, suspended and re-keyed on cleanup.
async fn admin_command(command: &str, email: &str) -> anyhow::Result<()> {
    anyhow::ensure!(
        email.starts_with("lifecycle-admin-") && email.ends_with("@example.com"),
        "refusing: not a per-run E2E administrator address"
    );
    let migration = connect(&e2e_url("MIGRATION_DATABASE_URL")?).await?;
    match command {
        "admin-create" => {
            let password = std::env::var("E2E_ADMIN_PASSWORD").map_err(|_| {
                anyhow::anyhow!("E2E_ADMIN_PASSWORD must be set in the environment")
            })?;
            let hash = pommarket::security::hash_password(&password)?;
            sqlx::query(
                "INSERT INTO users (email, display_name, password_hash, role, status, email_verified_at)
                 VALUES (lower($1), 'Lifecycle E2E admin', $2, 'admin', 'active', now())",
            )
            .bind(email)
            .bind(hash)
            .execute(&migration)
            .await?;
        }
        "admin-disable" => {
            let random: String =
                Uuid::new_v4().simple().to_string() + &Uuid::new_v4().simple().to_string();
            let hash = pommarket::security::hash_password(&random)?;
            sqlx::query(
                "UPDATE users SET status = 'suspended', password_hash = $2 WHERE email = lower($1) AND role = 'admin'",
            )
            .bind(email)
            .bind(hash)
            .execute(&migration)
            .await?;
        }
        _ => anyhow::bail!("unknown command {command}"),
    }
    println!("{}", json!({ "command": command, "ok": true }));
    Ok(())
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let mut args = std::env::args().skip(1);
    let first = args.next().unwrap_or_default();
    if first.starts_with("admin-") {
        let email = args
            .next()
            .ok_or_else(|| anyhow::anyhow!("usage: e2e_lifecycle_seed {first} <email>"))?;
        return admin_command(&first, &email).await;
    }
    let account: Uuid = std::env::args()
        .nth(1)
        .ok_or_else(|| anyhow::anyhow!("usage: e2e_lifecycle_seed <trading_account_id>"))?
        .parse()?;
    let migration_url = std::env::var("MIGRATION_DATABASE_URL")?;
    let app_url = std::env::var("APP_DATABASE_URL")?;
    for url in [&migration_url, &app_url] {
        anyhow::ensure!(
            url.ends_with("/pommarket_e2e"),
            "refusing: not the pommarket_e2e database"
        );
    }
    let migration = connect(&migration_url).await?;
    let app = connect(&app_url).await?;
    let user: Uuid = sqlx::query_scalar("SELECT user_id FROM trading_accounts WHERE id = $1")
        .bind(account)
        .fetch_one(&migration)
        .await?;
    let t0 = Utc::now().timestamp() - 60;
    let mut out = Vec::new();
    for (key, title, legs, keep_pair) in [
        ("e2e-yes", "E2E unpaired YES", vec![Leg::Yes], false),
        ("e2e-no", "E2E unpaired NO", vec![Leg::No], false),
        ("e2e-pair", "E2E YES and NO", vec![Leg::Yes, Leg::No], true),
        ("e2e-thin", "E2E thin liquidity", vec![Leg::Yes], false),
    ] {
        let template = market(key, title, t0);
        let id = create_strategy(
            &app,
            user,
            CreateGdsm {
                trading_account_id: account,
                name: format!("Lifecycle {title}"),
                quote_mode: QuoteMode::Hybrid,
                sim_mode: SimMode::Conservative,
                bankroll_usd: Decimal::from(2_500),
                config: Some(pommarket::gdsm::paper_10k()),
            },
        )
        .await
        .map_err(anyhow::Error::msg)?;
        add_market(
            &app,
            user,
            id,
            ListedMarket {
                condition_id: template.condition_id.clone(),
                event_group: template.event_group.clone(),
                title: template.title.clone(),
                yes_token: template.yes_token.clone(),
                no_token: template.no_token.clone(),
                end_ts: template.end_ts,
                tags: template.tags.clone(),
                neg_risk: false,
                closed: false,
            },
        )
        .await
        .map_err(anyhow::Error::msg)?;
        set_status(&app, user, id, true)
            .await
            .map_err(anyhow::Error::msg)?;
        apply_snaps(
            &app,
            Some(user),
            "user",
            id,
            std::slice::from_ref(&template),
            t0,
        )
        .await
        .map_err(anyhow::Error::msg)?;
        let raw: Value =
            sqlx::query_scalar("SELECT engine_state FROM gdsm_strategies WHERE id = $1")
                .bind(id)
                .fetch_one(&migration)
                .await?;
        let state: Persisted = serde_json::from_value(raw)?;
        let mut prints = Vec::new();
        for leg in &legs {
            let bid = state
                .engine
                .orders
                .iter()
                .find(|o| o.leg == *leg && o.live())
                .ok_or_else(|| anyhow::anyhow!("{key}: no resting bid on {leg:?}"))?;
            prints.push(Print {
                id: format!("seed-{key}-{leg:?}-{}", Uuid::new_v4()),
                leg: *leg,
                price: bid.limit - Decimal::new(5, 2),
                size: Decimal::from(100_000),
                ts: t0 + 2,
                aggressor: Aggressor::Sell,
            });
        }
        if keep_pair {
            // Make the merge uneconomic before the fills so both legs stay held; HARD
            // CLOSE then compares merge (collateral 0.70) against selling both legs.
            let raw: Value = sqlx::query_scalar("SELECT config FROM gdsm_strategies WHERE id = $1")
                .bind(id)
                .fetch_one(&migration)
                .await?;
            let mut cfg: pommarket::gdsm::GdsmConfig = serde_json::from_value(raw)?;
            cfg.merge_fee_per_share = Decimal::new(30, 2);
            sqlx::query("UPDATE gdsm_strategies SET config = $2 WHERE id = $1")
                .bind(id)
                .bind(serde_json::to_value(&cfg)?)
                .execute(&migration)
                .await?;
        }
        let mut fill = template.clone();
        fill.trades = prints;
        fill.book_ts = t0 + 3;
        apply_snaps(&app, Some(user), "user", id, &[fill], t0 + 3)
            .await
            .map_err(anyhow::Error::msg)?;
        let raw: Value =
            sqlx::query_scalar("SELECT engine_state FROM gdsm_strategies WHERE id = $1")
                .bind(id)
                .fetch_one(&migration)
                .await?;
        let state: Persisted = serde_json::from_value(raw)?;
        let inv = &state.engine.markets[&template.condition_id];
        out.push(json!({
            "key": key,
            "strategy_id": id,
            "condition_id": template.condition_id,
            "yes_token": template.yes_token,
            "no_token": template.no_token,
            "yes_shares": inv.yes_shares,
            "no_shares": inv.no_shares,
        }));
    }
    println!(
        "{}",
        serde_json::to_string(&json!({ "account_id": account, "markets": out }))?
    );
    Ok(())
}
