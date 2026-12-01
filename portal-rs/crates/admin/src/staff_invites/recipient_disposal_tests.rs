use super::*;

#[tokio::test]
async fn disposal_erases_recipient_invites_after_primary_email_change() -> TestResult {
    recipient_invite_disposal(None).await
}

#[tokio::test]
async fn disposal_attributes_pre_upgrade_invites_and_acceptance_audit() -> TestResult {
    recipient_invite_disposal(Some(20261208100370)).await
}

async fn recipient_invite_disposal(previous_version: Option<i64>) -> TestResult {
    use crate::rbac::staff::{self, InvitationKey, InviteError, NewInvitation};
    use oteryn_db::outbox::{self, Cleanup};
    use oteryn_identity::{
        email_change, mfa, password,
        termination::{self, ActorProof, Terminations, retention::Retention},
    };
    use std::sync::Arc;

    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let f = Fixture::open_at(previous_version).await?;
    let pool = &f.invites.pool;
    let subject = f.recipient.account;
    let old_email = "recipient@example.invalid";
    let new_email = "changed-recipient@example.invalid";
    let passphrase = "integration fixture password";

    let issue = async |email, locale, key| {
        f.invites
            .create(f.inviter, &f.key, email, vec![f.role], locale, request(key))
            .await
    };
    assert!(matches!(
        issue("invalid address", "en", Uuid::now_v7()).await,
        Err(Error::InvalidInput)
    ));
    let request_id = Uuid::now_v7();
    let pending = issue(old_email, "pl", request_id).await?;
    // A later verification of this address must not attribute an older invite.
    let unowned = issue(new_email, "en", Uuid::now_v7()).await?;
    let (pending_job, payload): (Uuid, String) =
        sqlx::query_as("SELECT id,payload::text FROM outbox WHERE kind=$1 AND idempotency_key=$2")
            .bind(MAIL_KIND)
            .bind(pending.to_string())
            .fetch_one(pool)
            .await?;
    let DeliveryDecision::Send { token, locale, .. } = delivery(pool, &f.key, &payload).await?
    else {
        return Err("issued invitation should be deliverable".into());
    };
    assert_eq!(locale, "pl");
    assert!(matches!(
        f.invites.accept(f.inviter, &token).await,
        Err(Error::Denied)
    ));

    let legacy_key = InvitationKey::from_secret(&"34".repeat(32)).ok_or("invitation key")?;
    let auth = rbac::MutationAuthorization::new(Arc::new(Authorizer::new(
        pool.clone(),
        PortalIdentity::configured(pool.clone()),
    )));
    let accepted = staff::create(
        pool,
        &auth,
        f.inviter,
        &legacy_key,
        NewInvitation {
            email: old_email,
            role: f.role,
            days: 1,
            locale: "en",
        },
    )
    .await?;
    let legacy_mail = staff::mail(
        pool,
        &legacy_key,
        accepted,
        "https://portal.example.invalid",
    )
    .await?
    .ok_or("legacy invitation mail")?;
    let (_, legacy_token) = legacy_mail
        .body
        .rsplit_once("?token=")
        .ok_or("legacy invitation link")?;
    let foreign = account(pool, "wrong-recipient@example.invalid").await?;
    let foreign_session = foreign.session_proof.ok_or("foreign session proof")?;
    assert!(matches!(
        staff::accept(
            pool,
            foreign.account,
            &foreign_session.session_hash,
            legacy_token
        )
        .await,
        Err(InviteError::Unavailable)
    ));
    let subject_session = f.recipient.session_proof.ok_or("subject session proof")?;
    staff::accept(pool, subject, &subject_session.session_hash, legacy_token).await?;
    sqlx::query("UPDATE accounts SET password_hash=$2 WHERE id=$1")
        .bind(subject)
        .bind(password::hash(passphrase)?)
        .execute(pool)
        .await?;

    if previous_version.is_some() {
        oteryn_db::migrate(pool).await?;
    }

    // Seed the confirmed request at its scheduled boundary. The actual address
    // installation, session revocation and replay go through the identity worker.
    sqlx::query(
        "INSERT INTO account_email_changes(account_id,kind,old_email,new_email,confirmation_hash,
          revert_hash,immediate,confirmed_at,apply_after,expires_at,revert_until)
         VALUES($1,'primary',$2,$3,sha256('confirmed'::bytea),sha256('revert'::bytea),
                false,now(),now(),now()+interval '1 day',now()+interval '30 days')",
    )
    .bind(subject)
    .bind(old_email)
    .bind(new_email)
    .execute(pool)
    .await?;
    let mut change = email_change::Service {
        pool: pool.clone(),
        enabled: false,
        security: Arc::new(email_change::TransactionalSecurity(mfa::Mfa::new(
            pool.clone(),
            [7; 32],
        ))),
        origin: "https://portal.example.invalid".to_owned(),
    };
    assert_eq!(change.apply_due().await?, 0);
    change.enabled = true;
    assert_eq!(change.apply_due().await?, 1);
    assert_eq!(change.apply_due().await?, 0);
    assert_eq!(
        sqlx::query_as::<_, (String, bool)>(
            "SELECT email, EXISTS(SELECT FROM account_backup_emails WHERE account_id=$1)
             FROM accounts WHERE id=$1"
        )
        .bind(subject)
        .fetch_one(pool)
        .await?,
        (new_email.to_owned(), false)
    );

    let new_owner = account(pool, old_email).await?;
    let unrelated = issue(old_email, "en", Uuid::now_v7()).await?;
    assert_eq!(issue(old_email, "pl", request_id).await?, pending);

    let database_url = std::env::var("PORTAL_TEST_DATABASE_URL")?;
    let worker_pool = invite_test_pool(&database_url, &f.schema).await?;
    let boundary = Arc::new(RecipientClosureBoundary(subject));
    let disabled = Terminations::new(
        pool.clone(),
        termination::Config::default(),
        boundary.clone(),
    )?;
    let proof = ActorProof("verified fixture proof".to_owned());
    assert!(matches!(
        disabled
            .request(subject, &proof, passphrase, "TERMINATE")
            .await,
        Err(termination::Error::Disabled)
    ));
    assert_eq!(disabled.deletion_page(subject).await?, None);
    let config = termination::Config {
        enabled: true,
        ..termination::Config::default()
    };
    let closures = Terminations::new(pool.clone(), config, boundary.clone())?;
    assert!(matches!(
        closures
            .request(subject, &proof, passphrase, "wrong confirmation")
            .await,
        Err(termination::Error::InvalidInput)
    ));
    let closure = closures
        .request(subject, &proof, passphrase, "TERMINATE")
        .await?;
    sqlx::query(
        "UPDATE account_terminations SET created_at=now()-interval '15 days',
                 scheduled_for=now()-interval '1 day' WHERE id=$1",
    )
    .bind(closure.id)
    .execute(pool)
    .await?;
    assert_eq!(
        Terminations::new(worker_pool.clone(), config, boundary)?
            .run_worker(10)
            .await?
            .finalized,
        1
    );

    // Advance the persisted clocks for synthetic records preceding closure.
    // Keep the panel invite live so every consumer can observe its removal.
    sqlx::query("UPDATE staff_invites SET created_at=now()-interval '32 days' WHERE id=ANY($1)")
        .bind(vec![pending, unrelated, unowned])
        .execute(pool)
        .await?;
    sqlx::query(
        "UPDATE account_terminations SET finalized_at=now()-interval '31 days' WHERE id=$1",
    )
    .bind(closure.id)
    .execute(pool)
    .await?;

    let worker = Retention(worker_pool);
    let jobs = outbox::claim(&worker.0, 100, 60).await?;
    let job = jobs
        .iter()
        .find(|job| job.id == pending_job)
        .ok_or("panel invite delivery claim")?;
    worker.clean().await?;
    let marker = || {
        sqlx::query_as::<_, (Option<OffsetDateTime>, Option<Uuid>)>(
            "SELECT disposed_at,disposal_audit_id FROM account_terminations WHERE id=$1",
        )
        .bind(closure.id)
        .fetch_one(pool)
    };
    assert_eq!(
        marker().await?,
        (None, None),
        "attributed delivery lease must defer closure disposal"
    );
    for job in &jobs {
        assert!(outbox::finish(&worker.0, job, None, false).await?);
    }
    worker.0.close().await;

    let restarted = Retention(invite_test_pool(&database_url, &f.schema).await?);
    restarted.clean().await?;
    assert!(!outbox::finish(&restarted.0, job, None, false).await?);
    let disposed = marker().await?;
    assert!(disposed.0.is_some() && disposed.1.is_some());

    let states: (bool, bool, bool, i64, bool) = sqlx::query_as(
        "SELECT EXISTS(SELECT FROM staff_invites WHERE id=$1),
           EXISTS(SELECT FROM staff_invitations WHERE id=$2),
           EXISTS(SELECT FROM outbox WHERE (kind='email.staff-invite' AND idempotency_key=$1::uuid::text)
                OR (kind='email.staff_invitation' AND idempotency_key=$2::uuid::text)),
           (SELECT count(*) FROM staff_invites WHERE id=ANY($3)),
           EXISTS(SELECT FROM audit_log WHERE actor=$4 AND target=$2::uuid::text
                  AND action='rbac.invitation.accepted')",
    )
    .bind(pending)
    .bind(accepted)
    .bind(vec![unrelated, unowned])
    .bind(subject)
    .fetch_one(pool)
    .await?;
    assert_eq!(states, (false, false, false, 2, true));
    let listing = pending_for(pool, f.inviter.account, None).await?;
    assert_eq!(listing.len(), 2);
    assert!(listing.iter().any(|row| row.id == unrelated));
    assert!(listing.iter().any(|row| row.id == unowned));
    let mut connection = pool.acquire().await?;
    assert!(matches!(
        Pending::by_id(&mut connection, pending).await,
        Err(Error::Denied)
    ));
    drop(connection);
    assert!(matches!(
        delivery(pool, &f.key, &payload).await?,
        DeliveryDecision::Closed
    ));
    assert!(matches!(
        f.invites.accept(new_owner, &token).await,
        Err(Error::Denied)
    ));
    assert!(
        staff::mail(
            pool,
            &legacy_key,
            accepted,
            "https://portal.example.invalid"
        )
        .await?
        .is_none()
    );
    assert!(matches!(
        staff::preview(pool, new_owner.account, legacy_token).await,
        Err(InviteError::Unavailable)
    ));
    check_disposed_recipient_views(
        &f,
        pending,
        unrelated,
        &token,
        legacy_token,
        new_owner.account,
    )
    .await?;
    check_invitation_export(pool, f.inviter.account, pending, accepted, unrelated).await?;

    restarted.clean().await?;
    assert_eq!(marker().await?, disposed);
    restarted.0.close().await;
    f.close().await
}

#[derive(Debug)]
struct RecipientClosureBoundary(Uuid);

impl oteryn_identity::termination::Boundary for RecipientClosureBoundary {
    fn authorize<'a>(
        &'a self,
        _: &'a mut sqlx::Transaction<'_, sqlx::Postgres>,
        account: Uuid,
        proof: &'a oteryn_identity::termination::ActorProof,
    ) -> oteryn_identity::termination::BoundaryFuture<'a> {
        Box::pin(async move {
            if account == self.0 && proof.0 == "verified fixture proof" {
                Ok(())
            } else {
                Err(oteryn_identity::termination::Error::Unauthorized)
            }
        })
    }

    fn check_blockers<'a>(
        &'a self,
        _: &'a mut sqlx::Transaction<'_, sqlx::Postgres>,
        _: Uuid,
    ) -> oteryn_identity::termination::BoundaryFuture<'a> {
        Box::pin(async { Ok(()) })
    }

    fn revoke<'a>(
        &'a self,
        tx: &'a mut sqlx::Transaction<'_, sqlx::Postgres>,
        account: Uuid,
        _: bool,
    ) -> oteryn_identity::termination::BoundaryFuture<'a> {
        Box::pin(async move {
            sqlx::query("DELETE FROM web_sessions WHERE account_id=$1")
                .bind(account)
                .execute(&mut **tx)
                .await?;
            Ok(())
        })
    }
}

async fn check_disposed_recipient_views(
    f: &Fixture,
    removed: Uuid,
    retained: Uuid,
    panel_token: &str,
    legacy_token: &str,
    current_owner: Uuid,
) -> TestResult {
    use axum::{
        body::{Body, to_bytes},
        extract::ConnectInfo,
        http::{Request, StatusCode},
    };
    use std::net::SocketAddr;
    use tower::ServiceExt;

    let pool = &f.invites.pool;
    let (_, issuer_cookie) = crate::test_staff::proof_with_cookie(pool, f.inviter.account).await?;
    let (_, owner_cookie) = crate::test_staff::proof_with_cookie(pool, current_owner).await?;
    let app = router(pool.clone(), Some(f.key.clone()))
        .map_err(|error| error.to_string())?
        .merge(crate::web::configured_router(pool.clone()).map_err(|error| error.to_string())?)
        .layer(axum::Extension(oteryn_web::ratelimit::RateLimiter::new(
            pool.clone(),
        )));
    let enabled = std::env::var("OTERYN_ADMIN_PANEL").as_deref() == Ok("true");
    assert_eq!(
        crate::web::configured_dashboard_link(pool.clone())
            .map_err(|error| error.to_string())?
            .is_some(),
        enabled
    );
    let staff_host =
        std::env::var("OTERYN_ADMIN_HOST").unwrap_or_else(|_| "staff.example.invalid".to_owned());
    let request = |path: &str, host: &str, cookie: &str, lang: &str| {
        Request::get(path)
            .header("host", host)
            .header("cookie", cookie)
            .header("accept-language", lang)
            .extension(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 12345))))
            .body(Body::empty())
    };
    for lang in ["pl", "en"] {
        let listing = format!("/admin/staff-invites?lang={lang}");
        let detail = format!("/admin/staff-invites?approval={removed}&lang={lang}");
        let panel_link = format!("/{lang}/staff-invite?token={panel_token}");
        let legacy_link = format!("/{lang}/staff-invitation?token={legacy_token}");
        for (path, host, cookie, on_status) in [
            (
                listing.as_str(),
                staff_host.as_str(),
                issuer_cookie.as_str(),
                StatusCode::OK,
            ),
            (
                detail.as_str(),
                staff_host.as_str(),
                issuer_cookie.as_str(),
                StatusCode::FORBIDDEN,
            ),
            (
                panel_link.as_str(),
                "portal.example.invalid",
                owner_cookie.as_str(),
                StatusCode::FORBIDDEN,
            ),
            (
                "/admin/roles/invitations",
                staff_host.as_str(),
                issuer_cookie.as_str(),
                StatusCode::OK,
            ),
        ] {
            let response = app
                .clone()
                .oneshot(request(path, host, cookie, lang)?)
                .await?;
            assert_eq!(
                response.status(),
                if enabled {
                    on_status
                } else {
                    StatusCode::NOT_FOUND
                },
                "{}",
                path.split('?').next().unwrap_or(path)
            );
            if enabled && path == listing {
                let body = to_bytes(response.into_body(), 128 * 1024).await?;
                let body = std::str::from_utf8(&body)?;
                assert!(body.contains(&crate::web::text(lang, "staff-invite-title")));
                assert!(body.contains(&retained.to_string()));
                assert!(!body.contains(&removed.to_string()));
            }
        }
        let response = app
            .clone()
            .oneshot(request(
                &legacy_link,
                "portal.example.invalid",
                &owner_cookie,
                lang,
            )?)
            .await?;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }
    Ok(())
}

async fn check_invitation_export(
    pool: &PgPool,
    issuer: Uuid,
    removed: Uuid,
    legacy_removed: Uuid,
    retained: Uuid,
) -> TestResult {
    use axum::{body::to_bytes, http::StatusCode};
    use oteryn_identity::export::{ExportConfig, stream_download};

    let (_, cookie) = crate::test_staff::proof_with_cookie(pool, issuer).await?;
    crate::test_staff::recent_password(pool, &cookie).await?;
    let (_, session) = cookie.split_once('=').ok_or("export session cookie")?;
    assert!(matches!(
        stream_download(pool, &ExportConfig::default(), session).await,
        Err(StatusCode::NOT_FOUND)
    ));
    let body = stream_download(pool, &ExportConfig { enabled: true }, session)
        .await
        .map_err(|status| status.to_string())?;
    let export: serde_json::Value = serde_json::from_slice(&to_bytes(body, 1024 * 1024).await?)?;
    let panel = export["staff_invites"]
        .as_array()
        .ok_or("staff invite export")?;
    assert!(panel.iter().any(|row| row["id"] == retained.to_string()));
    assert!(
        panel.iter().all(
            |row| row["id"] != removed.to_string() && row.get("recipient_account_id").is_none()
        )
    );
    let legacy = export["staff_invitations"]
        .as_array()
        .ok_or("legacy invitation export")?;
    assert!(
        legacy
            .iter()
            .all(|row| row["id"] != legacy_removed.to_string())
    );
    Ok(())
}
