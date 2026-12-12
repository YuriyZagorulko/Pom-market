//! Clean paper launch helper (local only). Creates one new paper trading account and one new
//! hold-first GDSM paper strategy through the normal store path (`store::create_strategy`,
//! which validates the config and derives the dynamic exposure limits), or marks it running.
//! The new strategy has market rotation and the trade-flow admission gate on (F3,
//! `MarketRotationConfig::recommended`); every other parameter is `paper_10k()`.
//!
//! Reads `MIGRATION_DATABASE_URL` and `APP_DATABASE_URL` from the environment and never prints
//! them. Refuses any database other than the one named by `--db`.
//!
//! ```text
//! gdsm_clean_launch --db <name> create <user_uuid> <bankroll_usd> <strategy name>
//! gdsm_clean_launch --db <name> start <user_uuid> <strategy_uuid>
//! ```

use std::env;

use pommarket::db::connect;
use pommarket::gdsm::exposure_limits;
use pommarket::gdsm::{create_strategy, paper_10k, set_status, CreateGdsm, QuoteMode, SimMode};
use rust_decimal::Decimal;
use std::str::FromStr;
use uuid::Uuid;

#[tokio::main]
async fn main() {
    let args: Vec<String> = env::args().collect();
    if args.len() < 5 || args[1] != "--db" {
        eprintln!("usage: gdsm_clean_launch --db <name> create <user> <bankroll> <name> | start <user> <strategy>");
        std::process::exit(2);
    }
    let want_db = &args[2];
    let migration = connect(&env::var("MIGRATION_DATABASE_URL").expect("MIGRATION_DATABASE_URL"))
        .await
        .expect("connect migration role");
    let app = connect(&env::var("APP_DATABASE_URL").expect("APP_DATABASE_URL"))
        .await
        .expect("connect app role");
    for pool in [&migration, &app] {
        let db: String = sqlx::query_scalar("SELECT current_database()")
            .fetch_one(pool)
            .await
            .unwrap();
        assert_eq!(&db, want_db, "refusing: connected to {db}, expected {want_db}");
    }
    match args[3].as_str() {
        "create" => {
            let user = Uuid::parse_str(&args[4]).expect("user uuid");
            let bankroll = Decimal::from_str(&args[5]).expect("bankroll");
            let name = args[6..].join(" ");
            let account: Uuid = sqlx::query_scalar(
                "INSERT INTO trading_accounts (user_id, name, operating_mode, account_type, status)
                 VALUES ($1, 'Paper (hold-first clean launch)', 'paper_trading', 'paper', 'connected')
                 RETURNING id",
            )
            .bind(user)
            .fetch_one(&migration)
            .await
            .expect("create paper account");
            let mut cfg = paper_10k();
            cfg.selection_mode = pommarket::gdsm::SelectionMode::Automatic;
            assert!(cfg.hold_first && !cfg.adaptive_unpaired);
            cfg.market_rotation = pommarket::gdsm::rotation::MarketRotationConfig::recommended();
            let id = create_strategy(
                &app,
                user,
                CreateGdsm {
                    trading_account_id: account,
                    name,
                    quote_mode: QuoteMode::Hybrid,
                    sim_mode: SimMode::Conservative,
                    bankroll_usd: bankroll,
                    config: Some(cfg.clone()),
                },
            )
            .await
            .expect("create strategy");
            let r = exposure_limits::resolved_for(&cfg, bankroll)
                .expect("dynamic limits")
                .expect("valid bankroll");
            println!("account_id={account}");
            println!("strategy_id={id}");
            println!("limits: {}", exposure_limits::describe(&r));
            println!(
                "market_rotation: {}",
                serde_json::to_string(&cfg.market_rotation).expect("rotation config")
            );
        }
        "start" => {
            let user = Uuid::parse_str(&args[4]).expect("user uuid");
            let id = Uuid::parse_str(&args[5]).expect("strategy uuid");
            let status = set_status(&app, user, id, true).await.expect("start");
            println!("strategy_id={id} status={status}");
        }
        other => panic!("unknown command {other}"),
    }
}
