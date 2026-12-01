//! Database prerequisites for the private issuer's release probes.
use super::{Error, Handles, grant, protocol3, recovery, store, tickets};
use sqlx::PgConnection;

/// Check privileges using the serving role and resolve relation and column
/// names on its search path. EXPLAIN without ANALYZE checks the write plans,
/// including their ON CONFLICT clauses, without consuming a budget or ticket,
/// firing triggers, advancing a generation, or touching an existing handle.
pub async fn check_release_database(
    db: &mut PgConnection,
    handles: Option<Handles>,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "SELECT a.id, a.status, a.game_auth_generation, a.native_security_generation,
                t.ticket_hash, t.account_id, t.game_generation, t.native_generation,
                t.audience, t.used_at, t.expires_at,
                n.attempt_ref, n.account_id, n.security_generation, n.ticket_hash,
                n.request_digest, n.response_body, n.expires_at_ms, n.created_at,
                r.attempt_ref, s.account_id, s.invalid, s.projection_epoch, s.source_authority,
                c.account_id, c.character_id, c.world_id, c.availability
         FROM accounts a, game_login_tickets t, native_admissions n, native_recoveries r,
              account_character_snapshots s, account_characters c
         LIMIT 0 FOR UPDATE OF a, t, n",
    )
    .execute(&mut *db)
    .await?;

    for statement in [
        store::BUDGET_UPSERT,
        store::ATTEMPT_INSERT,
        tickets::TICKET_REDEMPTION,
        protocol3::PLAY_GENERATION_UPSERT,
        protocol3::REVOKE_OLDER_HANDLES,
    ] {
        explain(db, statement).await?;
    }

    if handles.is_some() {
        sqlx::query("SELECT handle_hash, attempt_ref, expires_at, revoked_at FROM native_recovery_handles LIMIT 0")
            .execute(&mut *db)
            .await?;
    }

    if let Some(Handles::On {
        require_device_binding,
        devices_enabled,
        ..
    }) = handles
        && (!require_device_binding || devices_enabled)
    {
        sqlx::query(
            "SELECT h.handle_hash, h.account_id, h.character_id, h.world_id, h.channel_id,
                    h.security_generation, h.play_generation, h.device_family_id, h.device_key_thumbprint,
                    r.handle_hash, r.request_digest, r.response_body, r.expires_at_ms, r.account_id,
                    r.created_at, r.retires_at_ms, l.character_id, l.account_id, l.world_id,
                    l.channel_id, l.present, l.conflicted, l.assignment_epoch
             FROM native_recovery_handles h, native_recoveries r, native_recovery_locators l
             LIMIT 0 FOR UPDATE OF h, r",
        )
        .execute(&mut *db)
        .await?;
        for statement in [
            protocol3::HANDLE_INSERT,
            protocol3::HANDLE_REPLACEMENT,
            recovery::RECOVERY_INSERT,
        ] {
            explain(db, statement).await?;
        }
        // Previously issued tickets and handles can still name a device
        // family after device binding is made optional.
        sqlx::query(
            "SELECT t.device_family_id, d.id, d.account_id, d.device_public_key,
                    d.device_key_thumbprint, d.absolute_expires_at, d.idle_expires_at,
                    d.revoked_at, d.game_generation, d.native_generation
             FROM game_login_tickets t, device_sessions d LIMIT 0 FOR SHARE OF d",
        )
        .execute(&mut *db)
        .await?;
        explain(db, crate::devices::SUSPENSION_INVALIDATED_FAMILY).await?;
    }
    Ok(())
}

async fn explain(db: &mut PgConnection, statement: &'static str) -> Result<(), sqlx::Error> {
    // Use the simple query protocol: these placeholders are resolved by
    // GENERIC_PLAN itself, without values from a prepared-statement bind.
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "EXPLAIN (GENERIC_PLAN) {statement}"
    )))
    .execute(db)
    .await?;
    Ok(())
}

/// Qualify fresh native issuance without a ticket or account. At least one
/// configured World must have a route the serving selector would accept.
pub async fn release_route_ready(
    db: &mut PgConnection,
    projection_authority: &str,
    runtime: &crate::runtime::Settings,
    protocol3: bool,
) -> Result<(), Error> {
    tickets::require_live_feed(db, projection_authority).await?;
    let worlds: std::collections::BTreeSet<_> = runtime
        .peers
        .iter()
        .flat_map(|peer| peer.scopes.iter().map(|&(world, _)| world))
        .collect();
    for world in worlds {
        grant::lock_world_routes(db, world)
            .await
            .map_err(|_| Error::Unavailable)?;
        let at = tickets::seconds(db).await?;
        let selected = if protocol3 {
            grant::select3(db, runtime, world, None, at).await
        } else {
            grant::select(db, runtime, world, None, at).await
        };
        let (route, report) = match selected {
            Ok(selected) => selected,
            Err(Error::RouteUnavailable) => continue,
            Err(error) => return Err(error),
        };
        // Recheck after lock waits during selection, using the serving predicates.
        let at = tickets::seconds(db).await?;
        match grant::revalidate(db, runtime, world, &route, &report, at).await {
            Ok(()) => return tickets::require_live_feed(db, projection_authority).await,
            Err(Error::RouteUnavailable) => continue,
            Err(error) => return Err(error),
        }
    }
    Err(Error::RouteUnavailable)
}
