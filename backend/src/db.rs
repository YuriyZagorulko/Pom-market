use std::borrow::Cow;

use sqlx::{
    migrate::{Migration, Migrator},
    PgPool, Postgres, Transaction,
};
use uuid::Uuid;

pub type Tx<'a> = Transaction<'a, Postgres>;

/// Release migration chain embedded at compile time (backend/migrations).
///
/// Version 71 is not in this chain (see [`UNUSED_CAPTURE_V2_CATALOG_MIGRATOR`]). Every other
/// version is present.
pub static MIGRATOR: Migrator = sqlx::migrate!("./migrations");

/// `0071_capture_v2_catalog.sql` (`backend/migrations-capture-v2`). No startup path applies it.
///
/// Capture V2 keeps its catalog on disk (`.seal.json`, `catalog.jsonl`); no code reads these
/// tables. The file is kept byte for byte only because some development and test databases
/// applied it before it left the chain, and the startup ledger check must still verify that
/// row's checksum. Editing or deleting it would break those databases' startup.
pub static UNUSED_CAPTURE_V2_CATALOG_MIGRATOR: Migrator = sqlx::migrate!("./migrations-capture-v2");

/// Versions that live outside [`MIGRATOR`] on purpose.
pub const OUT_OF_CHAIN_MIGRATION_VERSIONS: &[i64] = &[71];

/// The migrator API, worker and replay worker run at startup.
///
/// It is [`MIGRATOR`], plus an out-of-chain migration only when the database ledger already
/// records it (development and test databases that applied 0071 before it left the chain).
/// That migration is then checksum-checked, never re-applied. An out-of-chain migration
/// that is not in the ledger is never applied here, so no database gains the unused
/// catalog tables. Any other unknown ledger version still fails with `VersionMissing`.
pub async fn release_migrator(pool: &PgPool) -> anyhow::Result<Migrator> {
    let ledger: Option<String> =
        sqlx::query_scalar("SELECT to_regclass('public._sqlx_migrations')::text")
            .fetch_one(pool)
            .await?;
    let applied: Vec<i64> = if ledger.is_some() {
        sqlx::query_scalar("SELECT version FROM _sqlx_migrations")
            .fetch_all(pool)
            .await?
    } else {
        Vec::new()
    };
    Ok(release_migrator_for(&applied))
}

/// [`release_migrator`] for a known set of applied ledger versions.
pub fn release_migrator_for(applied: &[i64]) -> Migrator {
    let mut migrations: Vec<Migration> = MIGRATOR.iter().cloned().collect();
    migrations.extend(
        UNUSED_CAPTURE_V2_CATALOG_MIGRATOR
            .iter()
            .filter(|m| applied.contains(&m.version))
            .cloned(),
    );
    migrations.sort_by_key(|m| m.version);
    Migrator {
        migrations: Cow::Owned(migrations),
        ..Migrator::DEFAULT
    }
}

async fn run_release_migrations(pool: &PgPool) -> anyhow::Result<()> {
    release_migrator(pool).await?.run(pool).await?;
    Ok(())
}

pub async fn connect(url: &str) -> anyhow::Result<PgPool> {
    Ok(PgPool::connect(url).await?)
}

/// Startup connect for API and worker. Transient outages retry; bad credentials return.
pub async fn connect_with_retry(
    url: &str,
    options: &crate::db_resilience::PoolConnectOptions,
) -> anyhow::Result<PgPool> {
    crate::db_resilience::wait_for_pool_transient(url, options)
        .await
        .map_err(anyhow::Error::msg)
}

pub async fn migrate(url: &str) -> anyhow::Result<()> {
    let pool = connect(url).await?;
    run_release_migrations(&pool).await
}

pub async fn migrate_with_retry(
    url: &str,
    options: &crate::db_resilience::PoolConnectOptions,
) -> anyhow::Result<()> {
    let pool = connect_with_retry(url, options).await?;
    run_release_migrations(&pool).await
}

/// Every migration recorded in `_sqlx_migrations` must exist in this binary with the same checksum.
/// Call before event processing when `POM_SKIP_STARTUP_MIGRATION` skips `migrate()`.
pub async fn verify_migration_ledger(pool: &PgPool) -> anyhow::Result<()> {
    let applied: Vec<(i64, Vec<u8>)> =
        sqlx::query_as("SELECT version, checksum FROM _sqlx_migrations ORDER BY version")
            .fetch_all(pool)
            .await?;
    for (version, checksum) in applied {
        // An out-of-chain migration recorded in the ledger must still match its file.
        let embedded = MIGRATOR
            .iter()
            .chain(UNUSED_CAPTURE_V2_CATALOG_MIGRATOR.iter())
            .find(|m| m.version == version)
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "migration {version} was previously applied but is missing from the resolved migrations"
                )
            })?;
        if embedded.checksum != checksum {
            anyhow::bail!(
                "migration {version} checksum mismatch between database and application binary; rebuild api/worker from current source"
            );
        }
    }
    Ok(())
}

/// Highest embedded migration version (for startup logs / diagnostics).
pub fn embedded_migration_head_version() -> i64 {
    MIGRATOR.iter().map(|m| m.version).max().unwrap_or(0)
}

#[cfg(test)]
mod migration_source_tests {
    use super::*;

    #[test]
    fn embedded_migrations_are_sequential_except_the_unused_capture_v2_catalog() {
        let mut versions: Vec<i64> = MIGRATOR.iter().map(|m| m.version).collect();
        versions.sort_unstable();
        assert!(
            versions.last().copied().unwrap_or(0) >= 72,
            "expected migration head >= 72, got {:?}",
            versions.last()
        );
        for w in versions.windows(2) {
            let gap: Vec<i64> = (w[0] + 1..w[1]).collect();
            assert!(
                gap.iter()
                    .all(|v| OUT_OF_CHAIN_MIGRATION_VERSIONS.contains(v)),
                "non-sequential migration versions: {w:?}"
            );
        }
        let mut all = versions.clone();
        all.extend(UNUSED_CAPTURE_V2_CATALOG_MIGRATOR.iter().map(|m| m.version));
        all.sort_unstable();
        all.dedup();
        assert_eq!(all, (1..=all.len() as i64).collect::<Vec<_>>());
    }

    #[test]
    fn the_release_chain_does_not_contain_the_capture_v2_catalog() {
        assert!(MIGRATOR.iter().all(|m| m.version != 71));
        assert!(MIGRATOR.iter().all(|m| !m.sql.contains("capture_v2_")));
        let deferred: Vec<i64> = UNUSED_CAPTURE_V2_CATALOG_MIGRATOR
            .iter()
            .map(|m| m.version)
            .collect();
        assert_eq!(deferred, OUT_OF_CHAIN_MIGRATION_VERSIONS);
        assert!(MIGRATOR.iter().any(|m| m.version == 72));
    }

    #[test]
    fn the_out_of_chain_file_keeps_the_checksum_databases_already_recorded() {
        // sha384 of 0071_capture_v2_catalog.sql as committed in dbe01f2.
        let expected = "43f83160d282763b2a22100c3886f2c9c508b59241650aef6b5487f08637fba0b4c7595c517911f53087e5d0b3b64faf";
        let m = UNUSED_CAPTURE_V2_CATALOG_MIGRATOR.iter().next().unwrap();
        let hex: String = m.checksum.iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(hex, expected);
    }

    #[test]
    fn a_fresh_database_never_gets_the_out_of_chain_migration() {
        let fresh = release_migrator_for(&[]);
        assert!(fresh.iter().all(|m| m.version != 71));
        assert_eq!(fresh.iter().count(), MIGRATOR.iter().count());
        // A release database (1..=70, 72..) gets nothing extra either.
        let release: Vec<i64> = MIGRATOR.iter().map(|m| m.version).collect();
        assert!(release_migrator_for(&release)
            .iter()
            .all(|m| m.version != 71));
    }

    #[test]
    fn a_database_that_already_applied_0071_keeps_validating_it() {
        let applied: Vec<i64> = (1..=embedded_migration_head_version()).collect();
        let m = release_migrator_for(&applied);
        let versions: Vec<i64> = m.iter().map(|m| m.version).collect();
        assert_eq!(versions, applied);
        assert!(!m.ignore_missing, "unknown ledger versions must still fail");
        assert!(m.locking);
    }
}

pub async fn begin_as(
    pool: &PgPool,
    user_id: Option<Uuid>,
    role: &str,
) -> anyhow::Result<Tx<'static>> {
    // sqlx checks the connection out of the pool, so the transaction does not borrow `pool`.
    // Callers can pass a temporary `LivePool::get()` and keep using the transaction.
    let mut tx = pool.begin().await?;
    sqlx::query("SELECT set_config('app.user_id', $1, true), set_config('app.role', $2, true)")
        .bind(user_id.map(|id| id.to_string()).unwrap_or_default())
        .bind(role)
        .execute(&mut *tx)
        .await?;
    Ok(tx)
}
