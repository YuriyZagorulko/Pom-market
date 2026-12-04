//! One PostgreSQL session lock per capture segment.
//! Every retention, repack, rollup, recovery, and delete uses `segment_lock_key`.
//! `pg_try_advisory_lock` does not wait, so two segments cannot deadlock.
//! The connection is closed on drop, including after a panic, and PostgreSQL then releases the lock.

use sqlx::pool::PoolConnection;
use sqlx::{PgPool, Postgres};
use uuid::Uuid;

pub fn segment_lock_key(id: Uuid) -> i64 {
    i64::from_be_bytes(id.as_bytes()[..8].try_into().unwrap_or([0; 8]))
}

pub struct SegmentGuard {
    conn: Option<PoolConnection<Postgres>>,
    keys: Vec<i64>,
}

impl SegmentGuard {
    pub async fn try_acquire(pool: &PgPool, mut ids: Vec<Uuid>) -> Result<Option<Self>, String> {
        ids.sort();
        ids.dedup();
        let mut conn = pool.acquire().await.map_err(|err| err.to_string())?;
        conn.close_on_drop();
        let mut keys = Vec::new();
        for id in ids {
            let key = segment_lock_key(id);
            let locked: bool = sqlx::query_scalar("SELECT pg_try_advisory_lock($1)")
                .bind(key)
                .fetch_one(&mut *conn)
                .await
                .map_err(|err| err.to_string())?;
            if !locked {
                for held in keys.iter().rev() {
                    let _ = sqlx::query("SELECT pg_advisory_unlock($1)")
                        .bind(held)
                        .execute(&mut *conn)
                        .await;
                }
                return Ok(None);
            }
            keys.push(key);
        }
        Ok(Some(Self {
            conn: Some(conn),
            keys,
        }))
    }

    pub async fn release(mut self) {
        if let Some(conn) = self.conn.as_mut() {
            for key in self.keys.iter().rev() {
                let _ = sqlx::query("SELECT pg_advisory_unlock($1)")
                    .bind(key)
                    .execute(&mut **conn)
                    .await;
            }
        }
        self.keys.clear();
    }
}

impl Drop for SegmentGuard {
    fn drop(&mut self) {
        self.conn.take();
    }
}
