//! Worker job: close bans whose interval has passed and tell the game.
use super::store;
use oteryn_db::outbox::{Cleanup, CleanupFuture};
use sqlx::PgPool;

const BATCH: i64 = 100;

#[derive(Debug)]
pub struct ExpiryJob {
    pub pool: PgPool,
}
impl Cleanup for ExpiryJob {
    fn clean(&self) -> CleanupFuture<'_> {
        Box::pin(async move {
            store::expire_due(&self.pool, BATCH)
                .await
                .map(drop)
                .map_err(|error| error.to_string())
        })
    }
}
