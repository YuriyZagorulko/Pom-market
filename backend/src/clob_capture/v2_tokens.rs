//! Token list for Capture V2. A database outage is not an empty subscription.

use sqlx::PgPool;

use crate::db::begin_as;

/// Sorted token ids the recorder should subscribe to, or a database failure.
///
/// `Unavailable` must not be treated as "subscribe to nothing". An empty
/// `Ready` list means capture is disabled or the watchlist has no tokens.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TokenLoad {
    Ready(Vec<String>),
    Unavailable(String),
}

pub async fn load_capture_v2_tokens(pool: &PgPool) -> TokenLoad {
    let mut tx = match begin_as(pool, None, "worker").await {
        Ok(tx) => tx,
        Err(err) => return TokenLoad::Unavailable(err.to_string()),
    };
    let prefs = match super::store::settings(&mut tx).await {
        Ok(prefs) => prefs,
        Err(err) => return TokenLoad::Unavailable(err),
    };
    if !prefs.enabled {
        if let Err(err) = tx.commit().await {
            return TokenLoad::Unavailable(err.to_string());
        }
        return TokenLoad::Ready(Vec::new());
    }
    let tokens = match super::market_data_store::capture_targets(&mut tx).await {
        Ok((tokens, _)) => tokens,
        Err(err) => return TokenLoad::Unavailable(err),
    };
    if let Err(err) = tx.commit().await {
        return TokenLoad::Unavailable(err.to_string());
    }
    let mut ids: Vec<String> = tokens.into_iter().map(|token| token.token_id).collect();
    ids.sort();
    ids.dedup();
    TokenLoad::Ready(ids)
}

/// A database failure keeps the current socket. Only a real list change restarts it.
pub fn subscription_should_restart(current: &[String], load: &TokenLoad) -> bool {
    match load {
        TokenLoad::Unavailable(_) => false,
        TokenLoad::Ready(next) => next.as_slice() != current,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_database_outage_does_not_clear_the_subscription() {
        let current = vec!["yes-a".into(), "no-a".into()];
        assert!(!subscription_should_restart(
            &current,
            &TokenLoad::Unavailable("connection refused".into())
        ));
        assert!(!subscription_should_restart(
            &current,
            &TokenLoad::Ready(current.clone())
        ));
        assert!(subscription_should_restart(
            &current,
            &TokenLoad::Ready(vec!["yes-a".into()])
        ));
        assert!(subscription_should_restart(
            &current,
            &TokenLoad::Ready(vec!["no-a".into(), "yes-a".into(), "yes-b".into()])
        ));
    }
}
