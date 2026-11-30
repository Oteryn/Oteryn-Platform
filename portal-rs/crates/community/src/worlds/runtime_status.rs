//! Runtime status source over Registry membership and GameAuth's fenced read model.

use std::{sync::Arc, time::Duration};

use oteryn_gameauth::runtime::{self, EvidenceState};
use oteryn_internal_api::canonical::Value;
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use super::{ChannelEvidence, Evidence, EvidenceRead, StatusSource};

const CHANNEL_LIMIT: usize = 256;
const READ_TIMEOUT: Duration = Duration::from_secs(2);

/// The fenced runtime source, or `None` when runtime status is disabled.
pub fn source(db: PgPool, settings: runtime::Settings) -> Option<Arc<dyn StatusSource>> {
    settings
        .enabled
        .then(|| Arc::new(RuntimeStatus { db, settings }) as Arc<dyn StatusSource>)
}

/// [`source`] with GameAuth's runtime status settings from the environment.
pub fn configured_source(db: PgPool) -> Option<Arc<dyn StatusSource>> {
    source(
        db,
        runtime::configured_settings(|key| std::env::var(key).ok()),
    )
}

struct RuntimeStatus {
    db: PgPool,
    settings: runtime::Settings,
}

/// A current channel and the route revision its report must name.
type Scope = (Uuid, Uuid, Option<String>);

impl StatusSource for RuntimeStatus {
    fn read<'a>(&'a self, worlds: &'a [Uuid]) -> EvidenceRead<'a> {
        Box::pin(async {
            if worlds.is_empty() {
                return Evidence::default();
            }
            // A busy or unavailable runtime source leaves the registry readable.
            tokio::time::timeout(READ_TIMEOUT, self.read_snapshot(worlds))
                .await
                .ok()
                .and_then(Result::ok)
                .unwrap_or_default()
        })
    }
}

impl RuntimeStatus {
    async fn read_snapshot(&self, worlds: &[Uuid]) -> Result<Evidence, sqlx::Error> {
        // GameAuth must see ownership changes committed while its fence waits.
        let mut tx = self.db.begin().await?;
        sqlx::raw_sql(
            "SET TRANSACTION ISOLATION LEVEL READ COMMITTED;
             SET LOCAL lock_timeout = '500ms';
             SET LOCAL statement_timeout = '2s'",
        )
        .execute(&mut *tx)
        .await?;
        let scopes = current_scopes(&mut tx, worlds).await?;
        if scopes.len() > CHANNEL_LIMIT {
            // A partial registry inventory cannot establish world readiness.
            return Ok(Evidence::default());
        }
        let mut evidence = Evidence {
            clock_uncertainty_seconds: u64::from(self.settings.clock_uncertainty_seconds),
            ..Evidence::default()
        };
        for (world, channel, route_revision) in &scopes {
            let observation = runtime::read_in(&mut tx, &self.settings, *world, *channel, 0)
                .await
                .ok();
            evidence
                .channels
                .entry(*world)
                .or_default()
                .push(self.public_evidence(observation, route_revision.as_deref()));
        }
        // Membership and routes can change independently of GameAuth's fence.
        if current_scopes(&mut tx, worlds).await? != scopes {
            return Ok(Evidence::default());
        }
        // Check the clock after all fence waits so early channels can age out.
        let checked_at: i64 =
            sqlx::query_scalar("SELECT floor(extract(epoch FROM clock_timestamp()))::bigint")
                .fetch_one(&mut *tx)
                .await?;
        tx.commit().await?;
        evidence.checked_at = u64::try_from(checked_at).unwrap_or_default();
        Ok(evidence)
    }

    fn public_evidence(
        &self,
        observation: Option<runtime::Observation>,
        route_revision: Option<&str>,
    ) -> ChannelEvidence {
        let Some(observation) = observation else {
            return ChannelEvidence::Unknown;
        };
        let Some(observed_at) = observation
            .observed_at
            .and_then(|at| u64::try_from(at).ok())
        else {
            return ChannelEvidence::Unknown;
        };
        // A report about another route revision says nothing about the current route.
        let content = observation.content.as_ref();
        let current_route = matches!(
            (content.and_then(|v| v.get("route_revision")), route_revision),
            (Some(Value::String(reported)), Some(current)) if reported == current
        );
        if !current_route {
            return ChannelEvidence::Unknown;
        }
        match observation.state {
            EvidenceState::Stale => ChannelEvidence::Stale { observed_at },
            EvidenceState::Fresh => match content.and_then(|v| v.get("ready")) {
                Some(Value::Bool(ready)) => ChannelEvidence::Fresh {
                    observed_at,
                    ready: *ready,
                    fresh_through: observed_at.saturating_add(u64::from(
                        self.settings
                            .freshness_seconds
                            .saturating_sub(self.settings.clock_uncertainty_seconds),
                    )),
                },
                _ => ChannelEvidence::Unknown,
            },
            EvidenceState::Invalid | EvidenceState::Unavailable => ChannelEvidence::Unknown,
        }
    }
}

async fn current_scopes(db: &mut PgConnection, worlds: &[Uuid]) -> Result<Vec<Scope>, sqlx::Error> {
    sqlx::query_as(
        "SELECT world_id, channel_id, native_route_revision FROM game_channels
         WHERE world_id = ANY($1) ORDER BY world_id, channel_id LIMIT $2",
    )
    .bind(worlds)
    .bind((CHANNEL_LIMIT + 1) as i64)
    .fetch_all(db)
    .await
}
