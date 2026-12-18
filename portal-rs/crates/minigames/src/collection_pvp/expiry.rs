//! Recovery for rotated tournaments whose organizer has closed their account.
use super::{Flags, Result, cancel_locked_tournaments, http, lock_active_catalogue};
use oteryn_db::outbox::{Cleanup, CleanupFuture};
use sqlx::PgPool;
use uuid::Uuid;

#[derive(Debug)]
pub struct TournamentExpiry(PgPool);

impl TournamentExpiry {
    pub const JOB: &str = "collection-pvp.expire-orphaned-tournaments";

    pub fn configured(pool: PgPool) -> Option<Self> {
        Self::new(
            pool,
            http::configured_flags(),
            oteryn_world::configured_world_enabled(),
        )
    }

    pub(super) fn new(pool: PgPool, flags: Flags, world_enabled: bool) -> Option<Self> {
        (flags.pvp && world_enabled).then_some(Self(pool))
    }

    async fn expire(&self) -> Result<()> {
        let mut tx = crate::browser::begin(&self.0).await?;
        // Lock tournaments before the active pointer, matching play and organizer cancellation.
        // Closed accounts are terminal. Take no participant locks or make any account writes.
        let candidates: Vec<(Uuid, Uuid)> = sqlx::query_as(
            "SELECT t.id,w.version_id
             FROM collection_pvp_tournaments t
             JOIN accounts a ON a.id=t.organizer AND a.status='closed'
             CROSS JOIN world_active_version w
             WHERE w.singleton AND t.status IN ('registration','active')
               AND EXISTS(SELECT 1 FROM collection_pvp_entries e WHERE e.tournament_id=t.id
                          AND CASE WHEN pg_input_is_valid(e.deck->>'world','uuid')
                                   THEN (e.deck->>'world')::uuid <> w.version_id END)
             ORDER BY t.id LIMIT 16 FOR UPDATE OF t SKIP LOCKED",
        )
        .fetch_all(&mut *tx)
        .await?;
        if let Some(&(_, scanned_version)) = candidates.first()
            && lock_active_catalogue(&mut tx).await? == Some(scanned_version)
        {
            let ids: Vec<_> = candidates.into_iter().map(|(id, _)| id).collect();
            sqlx::query(
                "INSERT INTO audit_log(actor,action,target,before,after,request_id)
                 SELECT NULL,'collection.tournament.expired',id::text,
                        jsonb_build_object('status',status),
                        '{\"status\":\"cancelled\",\"reason\":\"closed_organizer_catalogue_rotated\"}'::jsonb,
                        uuidv7()
                 FROM collection_pvp_tournaments WHERE id=ANY($1)",
            )
            .bind(&ids)
            .execute(&mut *tx)
            .await?;
            cancel_locked_tournaments(&mut tx, &ids).await?;
        }
        tx.commit().await?;
        Ok(())
    }
}

impl Cleanup for TournamentExpiry {
    fn clean(&self) -> CleanupFuture<'_> {
        Box::pin(async move { self.expire().await.map_err(|error| error.to_string()) })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn expiry_requires_pvp_and_world_flags() -> sqlx::Result<()> {
        let pool = PgPool::connect_lazy("postgres://localhost/unused")?;
        for pvp in [false, true] {
            for world in [false, true] {
                let flags = Flags { pvp, sets: true };
                assert_eq!(
                    TournamentExpiry::new(pool.clone(), flags, world).is_some(),
                    pvp && world,
                );
            }
        }
        Ok(())
    }
}
