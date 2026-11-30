use sqlx::PgPool;
use std::time::Duration;
use tokio::time::{MissedTickBehavior, interval};

/// Start retention at portal startup, independently of analytics traffic and flags.
pub(super) fn start(pool: PgPool) {
    tokio::spawn(async move {
        let mut ticker = interval(Duration::from_secs(60));
        ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
        loop {
            ticker.tick().await;
            if prune(&pool).await.is_err() {
                tracing::warn!("analytics access audit retention failed");
            }
        }
    });
}

pub(super) async fn prune(pool: &PgPool) -> sqlx::Result<i64> {
    sqlx::query_scalar("SELECT prune_analytics_access_audit()")
        .fetch_one(pool)
        .await
}
