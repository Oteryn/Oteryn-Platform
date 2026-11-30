use super::{
    Error,
    http::{Surface, no_store, status},
    schema,
    store::{CONFLICT_FAMILY, conflict_subject, lock_epoch},
};
use axum::{
    Extension, Json, Router,
    extract::{DefaultBodyLimit, FromRequest, Request, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::post,
};
use oteryn_admin::{
    audit::{self, AuditContext, Entry},
    rbac::{self, CheckContext, MutationAuthorization, Permission},
    web::configured_guard,
};
use serde::Deserialize;
use serde_json::json;
use std::time::Duration;
use uuid::Uuid;

pub(super) fn router(state: &Surface) -> Result<Router, Box<dyn std::error::Error>> {
    if !state.config.ingest_enabled || !state.config.valid() {
        return Ok(Router::new());
    }
    configured_guard(
        Router::new()
            .route("/admin/today/reconcile", post(handle))
            .layer(DefaultBodyLimit::max(2048))
            .with_state(state.clone()),
        state.db.clone(),
        Permission::Access,
    )
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Cut {
    source_authority: String,
    world_id: String,
    projection_epoch: String,
    projection_revision: String,
    fingerprint: String,
    resync_started_at: String,
    complete_through: String,
}

async fn handle(
    State(state): State<Surface>,
    Extension(actor): Extension<CheckContext>,
    Extension(authorization): Extension<MutationAuthorization>,
    request: Request,
) -> Response {
    let code = match tokio::time::timeout(
        Duration::from_secs(3),
        Json::<Cut>::from_request(request, &()),
    )
    .await
    {
        Ok(Ok(Json(cut))) => match cut.reconcile(&state, actor, &authorization).await {
            Ok(()) => StatusCode::NO_CONTENT,
            Err(Error::Unauthorized) => StatusCode::FORBIDDEN,
            Err(error) => status(error),
        },
        Ok(Err(_)) => StatusCode::BAD_REQUEST,
        Err(_) => StatusCode::REQUEST_TIMEOUT,
    };
    let mut response = code.into_response();
    no_store(&mut response);
    response
}

impl Cut {
    async fn reconcile(
        &self,
        state: &Surface,
        actor: CheckContext,
        authorization: &MutationAuthorization,
    ) -> Result<(), Error> {
        let world = schema::world_id(&self.world_id)?;
        schema::decimal(&self.projection_epoch, false)?;
        schema::decimal(&self.projection_revision, false)?;
        let start = schema::seconds(&self.resync_started_at)?;
        let complete = schema::seconds(&self.complete_through)?;
        if !schema::authority(&self.source_authority)
            || self.fingerprint.len() != 64
            || !self
                .fingerprint
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            return Err(Error::BadInput);
        }
        let authority = state.config.source_authority.clone();
        let mut tx = state.db.begin().await?;
        oteryn_db::mutation_budget(&mut tx).await?;
        require_owner(&mut tx, actor.account).await?;
        rbac::authorize_mutation_with_resources(
            &mut tx,
            &[],
            move |connection| Box::pin(async move {
                lock_epoch(connection).await?;
                sqlx::query("SELECT world_id FROM today_snapshots WHERE authority=$1 AND world_id=$2 FOR UPDATE")
                    .bind(authority)
                    .bind(world)
                    .execute(connection)
                    .await?;
                Ok(())
            }),
            authorization,
            actor,
            &[Permission::Access],
        ).await.map_err(|error| match error {
            rbac::Error::Denied => Error::Unauthorized,
            _ => Error::Unavailable,
        })?;
        require_owner(&mut tx, actor.account).await?;

        if self.source_authority != state.config.source_authority
            || !state.config.worlds.contains(&world)
            || start == 0
            || start > complete
        {
            return Err(Error::Conflict);
        }

        let worlds: Vec<Uuid> = state.config.worlds.iter().copied().collect();
        let subject = conflict_subject(&self.source_authority, world);
        let (conflict_epoch, conflict_revision): (String, String) = sqlx::query_as(
            "UPDATE today_snapshots s SET conflicted=false
             FROM public_projection_conflicts c, public_projection_state p, today_watermarks w
             WHERE s.authority=$1 AND s.world_id=$2 AND s.conflicted
               AND p.id=1 AND p.highest_epoch=s.epoch
               AND s.epoch=$3::numeric AND s.revision=$4::numeric AND encode(s.fingerprint,'hex')=$5
               AND c.family=$6 AND c.subject=$7 AND (s.epoch,s.revision) > (c.epoch,c.revision)
               AND w.authority=s.authority AND w.epoch=s.epoch AND w.complete_through >= $9
               AND w.observed <= floor(extract(epoch FROM statement_timestamp()))::bigint+1
               AND $9 >= floor(extract(epoch FROM statement_timestamp()))::bigint-29
               AND NOT EXISTS (
                   SELECT 1 FROM unnest($10::uuid[]) configured(world_id)
                   WHERE NOT EXISTS (
                       SELECT 1 FROM today_snapshots baseline
                       WHERE baseline.authority=s.authority AND baseline.world_id=configured.world_id
                         AND baseline.epoch=s.epoch AND baseline.observed BETWEEN $8 AND $9
                         AND baseline.content IS NOT NULL
                         AND baseline.received_at >= statement_timestamp()-interval '30 days'
                   )
               )
             RETURNING c.epoch::text,c.revision::text",
        )
        .bind(&self.source_authority)
        .bind(world)
        .bind(&self.projection_epoch)
        .bind(&self.projection_revision)
        .bind(&self.fingerprint)
        .bind(CONFLICT_FAMILY)
        .bind(&subject)
        .bind(start)
        .bind(complete)
        .bind(&worlds)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(Error::Conflict)?;

        audit::append(
            &mut tx,
            Entry {
                context: AuditContext {
                    actor: Some(actor.account),
                    request_id: Uuid::now_v7(),
                },
                action: "today.quarantine.reconciled",
                target: &format!("today:{subject}"),
                before: json!({
                    "conflicted": true,
                    "projection_epoch": conflict_epoch,
                    "projection_revision": conflict_revision,
                }),
                after: json!({
                    "conflicted": false,
                    "projection_epoch": self.projection_epoch,
                    "projection_revision": self.projection_revision,
                    "fingerprint": self.fingerprint,
                    "resync_started_at": self.resync_started_at,
                    "complete_through": self.complete_through,
                }),
            },
        )
        .await
        .map_err(|_| Error::Unavailable)?;
        // Keep the expiry check on the commit side of the audit write.
        oteryn_db::mutation_budget(&mut tx).await?;
        let cleared = sqlx::query(
            "DELETE FROM public_projection_conflicts WHERE family=$1 AND subject=$2
             AND $3 >= floor(extract(epoch FROM clock_timestamp()))::bigint-29",
        )
        .bind(CONFLICT_FAMILY)
        .bind(&subject)
        .bind(complete)
        .execute(&mut *tx)
        .await?;
        if cleared.rows_affected() != 1 {
            return Err(Error::Conflict);
        }
        tx.commit().await?;
        Ok(())
    }
}

async fn require_owner(connection: &mut sqlx::PgConnection, actor: Uuid) -> Result<(), Error> {
    let owner: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM account_roles ar JOIN roles r ON r.id=ar.role_id
                       WHERE ar.account_id=$1 AND r.key=$2 AND r.built_in)",
    )
    .bind(actor)
    .bind(rbac::BuiltInRole::PlatformAdmin.key())
    .fetch_one(connection)
    .await?;
    if !owner {
        return Err(Error::Unauthorized);
    }
    Ok(())
}
