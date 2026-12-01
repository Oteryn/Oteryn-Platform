use super::*;
use crate::web::PortalIdentity;
use sqlx::postgres::PgPoolOptions;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

const REASON: &str = "Verified support staffing request";

fn request(key: Uuid) -> InviteRequest<'static> {
    InviteRequest {
        key,
        reason: REASON,
    }
}

struct Fixture {
    root: PgPool,
    schema: String,
    invites: Invites<PortalIdentity>,
    key: DeliveryKey,
    inviter: CheckContext,
    recipient: CheckContext,
    role: Uuid,
}

impl Fixture {
    async fn open() -> TestResult<Self> {
        let url = std::env::var("PORTAL_TEST_DATABASE_URL")?;
        let root = PgPool::connect(&url).await?;
        let schema = format!("staff_invites_{}", Uuid::now_v7().simple());
        oteryn_db::test_support::create_fixture_schema(&root, &schema).await?;
        let search_path = schema.clone();
        let pool = PgPoolOptions::new()
            .after_connect(move |connection, _| {
                let search_path = search_path.clone();
                Box::pin(async move {
                    sqlx::query("SELECT pg_catalog.set_config('search_path',$1,false)")
                        .bind(search_path)
                        .execute(connection)
                        .await?;
                    Ok(())
                })
            })
            .connect(&url)
            .await?;
        oteryn_db::migrate(&pool).await?;

        let inviter = account(&pool, "manager@example.invalid").await?;
        let recipient = account(&pool, "recipient@example.invalid").await?;
        let role = sqlx::query_scalar("SELECT id FROM roles WHERE key='support'")
            .fetch_one(&pool)
            .await?;
        sqlx::query("INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key IN ('platform_admin','support')")
            .bind(inviter.account).execute(&pool).await?;

        let identity = PortalIdentity::configured(pool.clone());
        Ok(Self {
            root,
            schema,
            invites: Invites {
                auth: Authorizer::new(pool.clone(), identity),
                pool,
            },
            key: DeliveryKey::parse(&"ab".repeat(32)).ok_or("test delivery key")?,
            inviter,
            recipient,
            role,
        })
    }

    async fn create(&self) -> TestResult<(Uuid, String)> {
        let id = self
            .invites
            .create(
                self.inviter,
                &self.key,
                " Recipient@Example.Invalid ",
                vec![self.role],
                "en",
                request(Uuid::now_v7()),
            )
            .await?;
        let payload: String = sqlx::query_scalar(
            "SELECT payload::text FROM outbox WHERE kind=$1 AND payload->>'invite'=$2",
        )
        .bind(MAIL_KIND)
        .bind(id.to_string())
        .fetch_one(&self.invites.pool)
        .await?;
        let DeliveryDecision::Send {
            email,
            locale,
            token,
            ..
        } = delivery(&self.invites.pool, &self.key, &payload).await?
        else {
            return Err("invite should be deliverable".into());
        };
        assert_eq!(email, "recipient@example.invalid");
        assert_eq!(locale, "en");
        assert!(!payload.contains(&token), "outbox stores only ciphertext");
        Ok((id, token))
    }

    async fn memberships(&self) -> TestResult<i64> {
        Ok(
            sqlx::query_scalar("SELECT count(*) FROM account_roles WHERE account_id=$1")
                .bind(self.recipient.account)
                .fetch_one(&self.invites.pool)
                .await?,
        )
    }

    async fn actions(&self, id: Uuid) -> TestResult<Vec<(String, Uuid)>> {
        Ok(sqlx::query_as(
            "SELECT action,actor FROM audit_log WHERE target=$1 ORDER BY created_at,id",
        )
        .bind(id.to_string())
        .fetch_all(&self.invites.pool)
        .await?)
    }

    async fn close(self) -> TestResult {
        self.invites.pool.close().await;
        oteryn_db::test_support::drop_fixture_schema(&self.root, &self.schema).await?;
        Ok(())
    }
}

async fn account(pool: &PgPool, email: &str) -> TestResult<CheckContext> {
    let id = Uuid::now_v7();
    sqlx::query("INSERT INTO accounts(id,email,status,email_verified_at,password_hash,locale) VALUES($1,$2,'active',now(),'unused','en')")
        .bind(id).bind(email).execute(pool).await?;
    let mut context = CheckContext::new(id);
    context.mfa_verified = true;
    let proof = crate::test_staff::proof(pool, id).await?;
    sqlx::query("UPDATE web_sessions SET sudo_until=now()+interval '1 hour' WHERE id_hash=$1")
        .bind(proof.session_hash.as_slice())
        .execute(pool)
        .await?;
    context.session_proof = Some(proof);
    Ok(context)
}

#[tokio::test]
async fn success_requires_mfa_and_consumes_once() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let f = Fixture::open().await?;
    let (id, token) = f.create().await?;
    let expiry: bool = sqlx::query_scalar(
        "SELECT expires_at-created_at=interval '48 hours' FROM staff_invites WHERE id=$1",
    )
    .bind(id)
    .fetch_one(&f.invites.pool)
    .await?;
    assert!(expiry);
    assert_eq!(f.memberships().await?, 0);
    let mut without_mfa = f.recipient;
    without_mfa.session_proof = None;
    assert!(matches!(
        f.invites.accept(without_mfa, &token).await,
        Err(Error::Denied)
    ));

    let proof = f.recipient.session_proof.ok_or("missing proof")?;
    // Include a remembered device, pending challenges, and a grant from
    // another session, all bound to the recipient's current credentials.
    let previous_tokens = sqlx::query(
        "INSERT INTO account_mfa_tokens(token_hash,account_id,generation,credential_hash,purpose,expires_at)
         SELECT sha256(convert_to(credential.purpose,'UTF8')),t.account_id,t.generation,t.credential_hash,
                credential.purpose,t.expires_at
         FROM account_mfa_tokens t CROSS JOIN unnest(ARRAY['trusted','challenge','email','grant']) credential(purpose)
         WHERE t.token_hash=$1",
    )
    .bind(proof.grant_hash.as_slice())
    .execute(&f.invites.pool)
    .await?;
    assert_eq!(previous_tokens.rows_affected(), 4);
    let old_csrf: String =
        sqlx::query_scalar("SELECT csrf_token FROM web_sessions WHERE id_hash=$1")
            .bind(proof.session_hash.as_slice())
            .fetch_one(&f.invites.pool)
            .await?;
    // Both requests race the real database mutation. Exactly one can succeed.
    let (first, second) = tokio::join!(
        f.invites.accept(f.recipient, &token),
        f.invites.accept(f.recipient, &token)
    );
    assert!(matches!(
        (first, second),
        (Ok(_), Err(Error::Denied)) | (Err(Error::Denied), Ok(_))
    ));
    let (new_id, new_csrf, same_grant): (Vec<u8>, String, bool) = sqlx::query_as(
        "SELECT id_hash,csrf_token,sha256(convert_to(data->>'mfa_grant','UTF8'))=$2
         FROM web_sessions WHERE account_id=$1",
    )
    .bind(f.recipient.account)
    .bind(proof.grant_hash.as_slice())
    .fetch_one(&f.invites.pool)
    .await?;
    assert!(new_id != proof.session_hash && new_csrf != old_csrf && same_grant);
    let surviving_tokens: Vec<(Vec<u8>, String)> =
        sqlx::query_as("SELECT token_hash,purpose FROM account_mfa_tokens WHERE account_id=$1")
            .bind(f.recipient.account)
            .fetch_all(&f.invites.pool)
            .await?;
    assert_eq!(
        surviving_tokens,
        [(proof.grant_hash.to_vec(), "grant".into())]
    );
    assert!(
        !rbac::durable_session_in(
            &mut *f.invites.pool.acquire().await?,
            f.recipient.account,
            proof
        )
        .await
        .map_err(|_| "durable session lookup failed")?
    );
    assert_eq!(f.memberships().await?, 1);
    assert!(matches!(
        f.invites.accept(f.recipient, &token).await,
        Err(Error::Denied)
    ));
    assert_eq!(
        f.actions(id).await?,
        [
            ("staff.invite.created".into(), f.inviter.account),
            ("staff.invite.accepted".into(), f.recipient.account),
        ]
    );
    f.close().await
}

#[tokio::test]
async fn escalation_is_refused_at_issue_and_after_loss_of_role() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let f = Fixture::open().await?;
    let (admin, other): (Uuid, Uuid) = sqlx::query_as(
        "SELECT a.id,b.id FROM roles a CROSS JOIN roles b WHERE a.key='platform_admin' AND b.key='content_editor'",
    ).fetch_one(&f.invites.pool).await?;
    assert!(matches!(
        f.invites
            .create(
                f.inviter,
                &f.key,
                "recipient@example.invalid",
                vec![other],
                "en",
                request(Uuid::now_v7()),
            )
            .await,
        Err(Error::Denied)
    ));
    let (id, token) = f.create().await?;
    let payload: String =
        sqlx::query_scalar("SELECT payload::text FROM outbox WHERE kind=$1 AND idempotency_key=$2")
            .bind(MAIL_KIND)
            .bind(id.to_string())
            .fetch_one(&f.invites.pool)
            .await?;
    // The inviter retains management access but loses the requested role.
    let manager: Uuid =
        sqlx::query_scalar("INSERT INTO roles(key) VALUES('invite_manager') RETURNING id")
            .fetch_one(&f.invites.pool)
            .await?;
    sqlx::query("INSERT INTO role_permissions(role_id,permission) VALUES($1,'admin.roles.manage'),($1,'admin.roles.grant'),($1,'admin.access')")
        .bind(manager).execute(&f.invites.pool).await?;
    sqlx::query("INSERT INTO account_roles(account_id,role_id) VALUES($1,$2)")
        .bind(f.inviter.account)
        .bind(manager)
        .execute(&f.invites.pool)
        .await?;
    sqlx::query("DELETE FROM account_roles WHERE account_id=$1 AND role_id=$2")
        .bind(f.inviter.account)
        .bind(f.role)
        .execute(&f.invites.pool)
        .await?;
    assert!(matches!(
        delivery(&f.invites.pool, &f.key, &payload).await?,
        DeliveryDecision::AwaitingIssuerAuthority
    ));
    assert!(matches!(
        f.invites.accept(f.recipient, &token).await,
        Err(Error::Denied)
    ));
    // Restoring the requested role while removing management access also
    // leaves the issuer ineligible to delegate it.
    sqlx::query("UPDATE account_roles SET role_id=$2 WHERE account_id=$1 AND role_id=$3")
        .bind(f.inviter.account)
        .bind(f.role)
        .bind(admin)
        .execute(&f.invites.pool)
        .await?;
    assert!(matches!(
        delivery(&f.invites.pool, &f.key, &payload).await?,
        DeliveryDecision::Send { .. }
    ));
    assert!(matches!(
        f.invites
            .create(
                f.inviter,
                &f.key,
                "recipient@example.invalid",
                vec![admin],
                "en",
                request(Uuid::now_v7()),
            )
            .await,
        Err(Error::Denied)
    ));
    sqlx::query(
        "DELETE FROM role_permissions WHERE role_id=$1 AND permission='admin.roles.manage'",
    )
    .bind(manager)
    .execute(&f.invites.pool)
    .await?;
    assert!(matches!(
        delivery(&f.invites.pool, &f.key, &payload).await?,
        DeliveryDecision::AwaitingIssuerAuthority
    ));
    assert_eq!(f.memberships().await?, 0);
    sqlx::query("UPDATE staff_invites SET created_at=now()-interval '49 hours',expires_at=now()-interval '1 hour' WHERE id=$1")
        .bind(id).execute(&f.invites.pool).await?;
    assert!(matches!(
        delivery(&f.invites.pool, &f.key, &payload).await?,
        DeliveryDecision::Closed
    ));
    f.close().await
}

#[tokio::test]
async fn invalid_delivery_mailboxes_cannot_be_issued() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let f = Fixture::open().await?;
    for email in [
        "Team Member <recipient@example.invalid>",
        "staff@[192.0.2.1]",
    ] {
        assert!(matches!(
            f.invites
                .create(
                    f.inviter,
                    &f.key,
                    email,
                    vec![f.role],
                    "en",
                    request(Uuid::now_v7())
                )
                .await,
            Err(Error::InvalidInput)
        ));
    }
    let (invites, jobs): (i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM staff_invites),(SELECT count(*) FROM outbox WHERE kind=$1)",
    )
    .bind(MAIL_KIND)
    .fetch_one(&f.invites.pool)
    .await?;
    assert_eq!((invites, jobs), (0, 0));
    f.close().await
}

#[tokio::test]
async fn expired_revoked_and_wrong_account_are_refused() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let f = Fixture::open().await?;
    let (expired, expired_token) = f.create().await?;
    sqlx::query("UPDATE staff_invites SET created_at=now()-interval '49 hours',expires_at=now()-interval '1 hour' WHERE id=$1")
        .bind(expired).execute(&f.invites.pool).await?;
    assert!(matches!(
        f.invites.accept(f.recipient, &expired_token).await,
        Err(Error::Denied)
    ));

    let (revoked, revoked_token) = f.create().await?;
    f.invites.revoke(f.inviter, revoked, REASON).await?;
    assert!(matches!(
        f.invites.accept(f.recipient, &revoked_token).await,
        Err(Error::Denied)
    ));
    assert_eq!(
        f.actions(revoked).await?,
        [
            ("staff.invite.created".into(), f.inviter.account),
            ("staff.invite.revoked".into(), f.inviter.account),
        ]
    );

    let (wrong, wrong_token) = f.create().await?;
    let wrong_account = account(&f.invites.pool, "other@example.invalid").await?;
    assert!(matches!(
        f.invites.accept(wrong_account, &wrong_token).await,
        Err(Error::Denied)
    ));
    assert_eq!(
        f.actions(wrong).await?,
        [("staff.invite.created".into(), f.inviter.account)]
    );
    assert_eq!(f.memberships().await?, 0);
    f.invites.accept(f.recipient, &wrong_token).await?;
    f.close().await
}

#[tokio::test]
async fn privileged_invite_requires_independent_current_authority() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let f = Fixture::open().await?;
    let pool = &f.invites.pool;
    let platform: Uuid = sqlx::query_scalar("SELECT id FROM roles WHERE key='platform_admin'")
        .fetch_one(pool)
        .await?;
    let id = f
        .invites
        .create(
            f.inviter,
            &f.key,
            "recipient@example.invalid",
            vec![platform],
            "en",
            request(Uuid::now_v7()),
        )
        .await?;
    let payload: String =
        sqlx::query_scalar("SELECT payload::text FROM outbox WHERE kind=$1 AND idempotency_key=$2")
            .bind(MAIL_KIND)
            .bind(id.to_string())
            .fetch_one(pool)
            .await?;
    assert!(matches!(
        delivery(pool, &f.key, &payload).await?,
        DeliveryDecision::AwaitingApproval
    ));
    let job: Delivery = serde_json::from_str(&payload)?;
    let token = f.key.open(&job.ciphertext).ok_or("missing token")?;
    assert!(matches!(
        f.invites.accept(f.recipient, &token).await,
        Err(Error::Denied)
    ));
    assert!(matches!(
        f.invites.approve(f.inviter, id, REASON).await,
        Err(Error::Denied)
    ));
    assert_eq!(f.memberships().await?, 0);

    let second = account(pool, "approver@example.invalid").await?;
    assert!(matches!(
        f.invites.approve(second, id, REASON).await,
        Err(Error::Denied)
    ));
    sqlx::query("INSERT INTO account_roles(account_id,role_id) VALUES($1,$2),($3,$2)")
        .bind(second.account)
        .bind(platform)
        .bind(f.recipient.account)
        .execute(pool)
        .await?;
    assert!(matches!(
        f.invites.approve(f.recipient, id, REASON).await,
        Err(Error::Denied)
    ));
    sqlx::query("DELETE FROM account_roles WHERE account_id=$1")
        .bind(f.recipient.account)
        .execute(pool)
        .await?;
    f.invites.approve(second, id, REASON).await?;
    assert!(matches!(
        delivery(pool, &f.key, &payload).await?,
        DeliveryDecision::Send { .. }
    ));

    sqlx::query("DELETE FROM account_roles WHERE account_id=$1")
        .bind(second.account)
        .execute(pool)
        .await?;
    assert!(matches!(
        f.invites.accept(f.recipient, &token).await,
        Err(Error::Denied)
    ));
    sqlx::query("INSERT INTO account_roles(account_id,role_id) VALUES($1,$2)")
        .bind(second.account)
        .bind(platform)
        .execute(pool)
        .await?;
    f.invites.accept(f.recipient, &token).await?;
    assert_eq!(f.memberships().await?, 1);
    assert_eq!(
        f.actions(id).await?,
        [
            ("staff.invite.created".into(), f.inviter.account),
            ("staff.invite.approved".into(), second.account),
            ("staff.invite.accepted".into(), f.recipient.account),
        ]
    );
    f.close().await
}

#[tokio::test]
async fn issuance_retry_and_visibility_are_scoped_to_the_issuer() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let f = Fixture::open().await?;
    let pool = &f.invites.pool;
    let other = account(pool, "other-manager@example.invalid").await?;
    sqlx::query("INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key='platform_admin'")
        .bind(other.account).execute(pool).await?;
    let request_key = Uuid::now_v7();
    let issue = || {
        f.invites.create(
            f.inviter,
            &f.key,
            "recipient@example.invalid",
            vec![f.role],
            "en",
            request(request_key),
        )
    };
    sqlx::query("UPDATE web_sessions SET sudo_until=NULL WHERE account_id=$1")
        .bind(f.inviter.account)
        .execute(pool)
        .await?;
    assert!(matches!(issue().await, Err(Error::Denied)));
    sqlx::query("UPDATE web_sessions SET sudo_until=now()+interval '1 hour' WHERE account_id=$1")
        .bind(f.inviter.account)
        .execute(pool)
        .await?;
    let (first, retry) = tokio::join!(issue(), issue());
    let id = first?;
    assert_eq!(retry?, id);
    assert!(matches!(
        f.invites
            .create(
                f.inviter,
                &f.key,
                "recipient@example.invalid",
                vec![f.role],
                "pl",
                request(request_key),
            )
            .await,
        Err(Error::InvalidInput)
    ));
    assert!(matches!(
        f.invites.revoke(f.inviter, id, "  ").await,
        Err(Error::InvalidInput)
    ));
    let pending = pending_for(pool, f.inviter.account, None).await?;
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].id, id);
    assert!(pending_for(pool, other.account, None).await?.is_empty());
    assert!(matches!(
        f.invites.revoke(other, id, REASON).await,
        Err(Error::Denied)
    ));
    let jobs: i64 = sqlx::query_scalar("SELECT count(*) FROM outbox WHERE kind=$1")
        .bind(MAIL_KIND)
        .fetch_one(pool)
        .await?;
    assert_eq!(jobs, 1);
    f.invites.revoke(f.inviter, id, REASON).await?;
    let audit: Vec<(String, Option<String>, String, String)> = sqlx::query_as(
        "SELECT action,before->>'status',after->>'status',after->>'reason'
         FROM audit_log WHERE target=$1 ORDER BY created_at,id",
    )
    .bind(id.to_string())
    .fetch_all(pool)
    .await?;
    assert_eq!(
        audit,
        [
            (
                "staff.invite.created".into(),
                None,
                "pending".into(),
                REASON.into()
            ),
            (
                "staff.invite.revoked".into(),
                Some("pending".into()),
                "revoked".into(),
                REASON.into()
            ),
        ]
    );
    assert_eq!(issue().await?, id);
    assert!(pending_for(pool, f.inviter.account, None).await?.is_empty());
    f.close().await
}

#[tokio::test]
async fn redemption_bounds_the_first_invitation_read() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let f = Fixture::open().await?;
    let (_, token) = f.create().await?;
    let mut ddl = f.invites.pool.begin().await?;
    sqlx::query("LOCK TABLE staff_invites IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *ddl)
        .await?;
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(8),
        f.invites.accept(f.recipient, &token),
    )
    .await?;
    assert!(
        matches!(result, Err(Error::Storage(sqlx::Error::Database(error)))
        if matches!(error.code().as_deref(), Some("55P03" | "57014")))
    );
    ddl.rollback().await?;
    assert_eq!(f.memberships().await?, 0);
    f.invites.accept(f.recipient, &token).await?;
    f.close().await
}

#[tokio::test]
async fn pending_invite_follows_role_reclassification() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let f = Fixture::open().await?;
    let (id, token) = f.create().await?;
    let pool = &f.invites.pool;
    let payload: String =
        sqlx::query_scalar("SELECT payload::text FROM outbox WHERE kind=$1 AND idempotency_key=$2")
            .bind(MAIL_KIND)
            .bind(id.to_string())
            .fetch_one(pool)
            .await?;
    assert!(!pending_for(pool, f.inviter.account, None).await?[0].awaiting_approval);
    sqlx::query("INSERT INTO role_permissions(role_id,permission) VALUES($1,'admin.roles.manage'),($1,'admin.roles.grant')")
        .bind(f.role)
        .execute(pool)
        .await?;
    assert!(pending_for(pool, f.inviter.account, None).await?[0].awaiting_approval);
    assert!(matches!(
        delivery(pool, &f.key, &payload).await?,
        DeliveryDecision::AwaitingApproval
    ));
    assert!(matches!(
        f.invites.accept(f.recipient, &token).await,
        Err(Error::Denied)
    ));
    let second = account(pool, "approver@example.invalid").await?;
    sqlx::query("INSERT INTO account_roles(account_id,role_id) VALUES($1,$2)")
        .bind(second.account)
        .bind(f.role)
        .execute(pool)
        .await?;
    f.invites.approve(second, id, REASON).await?;
    assert!(!pending_for(pool, f.inviter.account, None).await?[0].awaiting_approval);
    assert!(matches!(
        delivery(pool, &f.key, &payload).await?,
        DeliveryDecision::Send { .. }
    ));
    f.invites.accept(f.recipient, &token).await?;
    assert_eq!(f.memberships().await?, 1);
    f.close().await
}

#[tokio::test]
async fn stale_approval_blocks_delivery_and_can_be_replaced() -> TestResult {
    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let f = Fixture::open().await?;
    let (id, token) = f.create().await?;
    let pool = &f.invites.pool;
    sqlx::query("INSERT INTO role_permissions(role_id,permission) VALUES($1,'admin.roles.manage'),($1,'admin.roles.grant')")
        .bind(f.role)
        .execute(pool)
        .await?;

    let original = account(pool, "original-approver@example.invalid").await?;
    let replacement = account(pool, "replacement-approver@example.invalid").await?;
    // Both approvers also hold a separate role that keeps their management
    // permissions when the original approver loses the invited support role.
    sqlx::query(
        "INSERT INTO account_roles(account_id,role_id)
         SELECT manager.id,r.id FROM unnest($1::uuid[]) AS manager(id)
         CROSS JOIN roles r WHERE r.key='platform_admin'",
    )
    .bind([original.account, replacement.account].as_slice())
    .execute(pool)
    .await?;
    sqlx::query("INSERT INTO account_roles(account_id,role_id) VALUES($1,$3),($2,$3)")
        .bind(original.account)
        .bind(replacement.account)
        .bind(f.role)
        .execute(pool)
        .await?;
    f.invites.approve(original, id, REASON).await?;
    assert!(matches!(
        f.invites.approve(replacement, id, REASON).await,
        Err(Error::Denied)
    ));

    let payload: String =
        sqlx::query_scalar("SELECT payload::text FROM outbox WHERE kind=$1 AND idempotency_key=$2")
            .bind(MAIL_KIND)
            .bind(id.to_string())
            .fetch_one(pool)
            .await?;
    assert!(!pending_for(pool, f.inviter.account, None).await?[0].awaiting_approval);
    assert!(matches!(
        delivery(pool, &f.key, &payload).await?,
        DeliveryDecision::Send { .. }
    ));

    sqlx::query("DELETE FROM account_roles WHERE account_id=$1 AND role_id=$2")
        .bind(original.account)
        .bind(f.role)
        .execute(pool)
        .await?;
    assert!(pending_for(pool, f.inviter.account, None).await?[0].awaiting_approval);
    assert!(matches!(
        delivery(pool, &f.key, &payload).await?,
        DeliveryDecision::AwaitingApproval
    ));
    assert!(matches!(
        f.invites.accept(f.recipient, &token).await,
        Err(Error::Denied)
    ));
    assert_eq!(f.memberships().await?, 0);

    // The original 48-hour window has only one hour remaining at reapproval.
    let expiry: OffsetDateTime = sqlx::query_scalar(
        "UPDATE staff_invites SET created_at=statement_timestamp()-interval '47 hours',
         expires_at=statement_timestamp()+interval '1 hour' WHERE id=$1 RETURNING expires_at",
    )
    .bind(id)
    .fetch_one(pool)
    .await?;
    sqlx::query("UPDATE outbox SET run_after=$3 WHERE kind=$1 AND idempotency_key=$2")
        .bind(MAIL_KIND)
        .bind(id.to_string())
        .bind(expiry)
        .execute(pool)
        .await?;
    let (first, second) = tokio::join!(
        f.invites.approve(replacement, id, REASON),
        f.invites.approve(replacement, id, REASON),
    );
    assert!(matches!(
        (first, second),
        (Ok(()), Err(Error::Denied)) | (Err(Error::Denied), Ok(()))
    ));

    assert!(!pending_for(pool, f.inviter.account, None).await?[0].awaiting_approval);
    assert!(
        matches!(delivery(pool, &f.key, &payload).await?, DeliveryDecision::Send { expires_at, .. } if expires_at == expiry)
    );
    let ready: bool = sqlx::query_scalar(
        "SELECT state='pending' AND run_after<=clock_timestamp() FROM outbox WHERE kind=$1 AND idempotency_key=$2",
    ).bind(MAIL_KIND).bind(id.to_string()).fetch_one(pool).await?;
    assert!(ready);
    f.invites.accept(f.recipient, &token).await?;
    assert_eq!(f.memberships().await?, 1);
    assert_eq!(
        f.actions(id).await?,
        [
            ("staff.invite.created".into(), f.inviter.account),
            ("staff.invite.approved".into(), original.account),
            ("staff.invite.approved".into(), replacement.account),
            ("staff.invite.accepted".into(), f.recipient.account),
        ],
    );
    f.close().await
}

#[test]
fn invitation_mail_localizes_the_actual_utc_expiry() -> TestResult {
    let expires_at = OffsetDateTime::parse(
        "2026-11-24T14:42:00+02:00",
        &time::format_description::well_known::Rfc3339,
    )?;
    let (_, en) = mail_text("en", expires_at);
    let (_, pl) = mail_text("pl", expires_at);
    assert!(en.starts_with("This invitation expires on "));
    assert!(en.contains("2026-11-24 12:42:00 UTC"));
    assert!(pl.starts_with("Zaproszenie wygasa "));
    assert!(pl.contains("24.11.2026 12:42:00 UTC"));
    assert!(!en.contains("48 hours") && !pl.contains("48 godzin"));
    Ok(())
}

#[tokio::test]
async fn issuance_http_replays_after_redaction_and_erasure() -> TestResult {
    use axum::{
        body::{Body, to_bytes},
        extract::ConnectInfo,
        http::{Request, StatusCode, header},
    };
    use oteryn_db::outbox::Cleanup;
    use oteryn_identity::termination::retention::Retention;
    use tower::ServiceExt;

    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let f = Fixture::open().await?;
    let pool = &f.invites.pool;
    let router = |enabled| {
        web::router_from(pool.clone(), Some(f.key.clone()), &|name| match name {
            "OTERYN_ADMIN_PANEL" => Some(if enabled { "true" } else { "false" }.into()),
            "OTERYN_ADMIN_HOST" => Some("staff.test".into()),
            "OTERYN_MFA_KEY" => Some("19".repeat(32)),
            _ => None,
        })
        .map_err(|error| error.to_string())
    };
    let alternate_role: Uuid =
        sqlx::query_scalar("SELECT id FROM roles WHERE key='platform_admin'")
            .fetch_one(pool)
            .await?;
    let host = "staff.test";
    let peer = ConnectInfo("127.0.0.1:12345".parse::<std::net::SocketAddr>()?);
    for (locale, alternate, restored) in [("en", "pl", false), ("pl", "en", true)] {
        let inviter = if restored {
            let inviter = account(pool, "polish-manager@example.invalid").await?;
            sqlx::query("INSERT INTO account_roles(account_id,role_id) SELECT $1,id FROM roles WHERE key IN ('platform_admin','support')")
                .bind(inviter.account).execute(pool).await?;
            inviter
        } else {
            f.inviter
        };
        let (session, cookie) = crate::test_staff::proof_with_cookie(pool, inviter.account).await?;
        crate::test_staff::recent_password(pool, &cookie).await?;
        let csrf: String =
            sqlx::query_scalar("SELECT csrf_token FROM web_sessions WHERE id_hash=$1")
                .bind(session.session_hash.as_slice())
                .fetch_one(pool)
                .await?;
        let address = format!("unregistered-{locale}@example.invalid");
        let request_key = Uuid::now_v7();
        let post = |enabled, lang: &str, email: &str, role: Uuid, csrf_value: &str| {
            let form = serde_urlencoded::to_string([
                ("email", email.to_owned()),
                ("role", role.to_string()),
                ("request_key", request_key.to_string()),
                ("reason", REASON.to_owned()),
            ]);
            let app = router(enabled);
            let request = Request::post(format!("/admin/staff-invites?lang={lang}"))
                .header(header::HOST, host)
                .header(header::ORIGIN, "https://staff.test")
                .header(header::COOKIE, &cookie)
                .header("x-csrf-token", csrf_value)
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .extension(peer);
            async move {
                let response = app?.oneshot(request.body(Body::from(form?))?).await?;
                Ok::<_, Box<dyn std::error::Error + Send + Sync>>(response)
            }
        };
        assert_eq!(
            post(false, locale, &address, f.role, &csrf).await?.status(),
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            post(true, locale, &address, f.role, "invalid")
                .await?
                .status(),
            StatusCode::FORBIDDEN
        );
        let issued = post(true, locale, &address, f.role, &csrf).await?;
        assert_eq!(issued.status(), StatusCode::SEE_OTHER);
        let location = issued
            .headers()
            .get(header::LOCATION)
            .ok_or("redirect missing")?;
        let (id, payload): (Uuid, String) = sqlx::query_as(
            "SELECT i.id,o.payload::text FROM staff_invites i
             JOIN outbox o ON o.kind=$2 AND o.idempotency_key=i.id::text
             WHERE i.invited_by=$3 AND i.request_key=$1",
        )
        .bind(request_key)
        .bind(MAIL_KIND)
        .bind(inviter.account)
        .fetch_one(pool)
        .await?;
        let DeliveryDecision::Send {
            token,
            locale: delivery_locale,
            ..
        } = delivery(pool, &f.key, &payload).await?
        else {
            return Err("expected live delivery".into());
        };
        assert_eq!(delivery_locale, locale);
        assert_eq!(pending_for(pool, inviter.account, None).await?[0].id, id);
        // The restored row represents an issuance written by the previous binary.
        sqlx::query(
            "UPDATE staff_invites SET created_at=now()-interval '40 days',
             expires_at=now()-interval '38 days',
             request_proof=CASE WHEN $2 THEN NULL ELSE request_proof END WHERE id=$1",
        )
        .bind(id)
        .bind(restored)
        .execute(pool)
        .await?;
        let worker = PgPool::connect_with(
            (*pool.connect_options())
                .clone()
                .options([("search_path", f.schema.as_str())]),
        )
        .await?;
        Retention(worker.clone(), Some(f.key.clone()))
            .clean()
            .await?;
        worker.close().await;
        assert_eq!(
            sqlx::query_scalar::<_, String>("SELECT email FROM staff_invites WHERE id=$1")
                .bind(id)
                .fetch_one(pool)
                .await?,
            "[redacted]"
        );
        for (enabled, status) in [
            (false, StatusCode::NOT_FOUND),
            (true, StatusCode::FORBIDDEN),
        ] {
            let response = router(enabled)?
                .oneshot(
                    Request::get(format!("/{locale}/staff-invite?token={token}"))
                        .extension(peer)
                        .body(Body::empty())?,
                )
                .await?;
            assert_eq!(response.status(), status);
        }
        let list = router(true)?
            .oneshot(
                Request::get(format!("/admin/staff-invites?lang={locale}"))
                    .header(header::HOST, host)
                    .header(header::COOKIE, &cookie)
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(list.status(), StatusCode::OK);
        let html = String::from_utf8(to_bytes(list.into_body(), 100_000).await?.to_vec())?;
        assert!(html.contains(&format!("<html lang=\"{locale}\">")));
        assert!(!html.contains(&address));
        assert!(!html.contains("[redacted]"));
        let detail = router(true)?
            .oneshot(
                Request::get(format!("/admin/staff-invites?lang={locale}&approval={id}"))
                    .header(header::HOST, host)
                    .header(header::COOKIE, &cookie)
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(detail.status(), StatusCode::FORBIDDEN);
        assert!(matches!(
            delivery(pool, &f.key, &payload).await?,
            DeliveryDecision::Closed
        ));

        let retried = post(true, locale, &address, f.role, &csrf).await?;
        assert_eq!(retried.status(), StatusCode::SEE_OTHER);
        assert_eq!(retried.headers().get(header::LOCATION), Some(location));
        for (lang, email, role) in [
            (locale, "changed@example.invalid", f.role),
            (alternate, address.as_str(), f.role),
            (locale, address.as_str(), alternate_role),
        ] {
            assert_eq!(
                post(true, lang, email, role, &csrf).await?.status(),
                StatusCode::BAD_REQUEST
            );
        }

        // An independently verified operator erasure must keep the same key reserved.
        let subject = account(pool, &format!("disposed-{locale}@example.invalid")).await?;
        sqlx::query("UPDATE accounts SET status='closed' WHERE id=$1")
            .bind(subject.account)
            .execute(pool)
            .await?;
        let closure: Uuid = sqlx::query_scalar(
            "INSERT INTO account_terminations(account_id,created_at,scheduled_for,finalized_at,disposed_at)
             VALUES($1,now()-interval '60 days',now()-interval '46 days',now()-interval '39 days',now()-interval '8 days') RETURNING id",
        )
        .bind(subject.account)
        .fetch_one(pool)
        .await?;
        assert!(
            sqlx::query_scalar::<_, bool>("SELECT platform_erase_legacy_staff_invites($1,$2)")
                .bind(closure)
                .bind([id])
                .fetch_one(pool)
                .await?
        );
        let replay = post(true, locale, &address, f.role, &csrf).await?;
        assert_eq!(replay.status(), StatusCode::SEE_OTHER);
        assert_eq!(replay.headers().get(header::LOCATION), Some(location));
        assert_eq!(
            post(true, locale, "changed@example.invalid", f.role, &csrf)
                .await?
                .status(),
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            f.actions(id).await?,
            [("staff.invite.created".into(), inviter.account)]
        );
        let durability: (bool, bool) = sqlx::query_as(
            "SELECT EXISTS(SELECT FROM staff_invites WHERE request_key=$1),
             EXISTS(SELECT FROM outbox WHERE kind=$2 AND idempotency_key=$3)",
        )
        .bind(request_key)
        .bind(MAIL_KIND)
        .bind(id.to_string())
        .fetch_one(pool)
        .await?;
        assert_eq!(durability, (false, false));
        let old_writer = sqlx::query(
            "INSERT INTO staff_invites(id,email,role_ids,invited_by,token_hash,locale,
                                       created_at,expires_at,request_key)
             SELECT id,$1,ARRAY[$2],$3,sha256(uuid_send(id)),$4,now(),now()+interval '48 hours',$5
             FROM (SELECT uuidv7() AS id) candidate",
        )
        .bind(&address)
        .bind(f.role)
        .bind(inviter.account)
        .bind(locale)
        .bind(request_key)
        .execute(pool)
        .await;
        assert!(matches!(
            old_writer,
            Err(sqlx::Error::Database(error)) if error.is_unique_violation()
        ));
    }
    f.close().await
}

#[tokio::test]
async fn later_acceptor_keeps_evidence_after_issuance_owner_disposal() -> TestResult {
    use oteryn_identity::{export, termination::retention::Retention};

    let _guard = oteryn_db::test_support::global_lock_guard().await?;
    let f = Fixture::open().await?;
    let pool = &f.invites.pool;
    let (id, token) = f.create().await?;
    let address = "recipient@example.invalid";
    let closure: Uuid = sqlx::query_scalar(
        "WITH closed AS (
            UPDATE accounts SET email='closed-original@example.invalid',status='closed',
                                email_verified_at=NULL WHERE id=$1 RETURNING id
         )
         INSERT INTO account_terminations(account_id,created_at,scheduled_for,finalized_at,disposal_addresses)
         SELECT id,now()-interval '15 days',now()-interval '1 day',clock_timestamp(),ARRAY[sha256($2::bytea)]
         FROM closed RETURNING id",
    )
    .bind(f.recipient.account)
    .bind(address)
    .fetch_one(pool)
    .await?;
    let acceptor = account(pool, address).await?;
    let foreign = account(pool, "wrong-holder@example.invalid").await?;
    assert!(matches!(
        f.invites.accept(foreign, &token).await,
        Err(Error::Denied)
    ));
    f.invites.accept(acceptor, &token).await?;
    assert!(matches!(
        f.invites.accept(acceptor, &token).await,
        Err(Error::Denied)
    ));
    sqlx::query(
        "UPDATE staff_invites SET created_at=created_at-interval '31 days',
         expires_at=expires_at-interval '31 days',accepted_at=accepted_at-interval '31 days' WHERE id=$1",
    )
    .bind(id)
    .execute(pool)
    .await?;
    sqlx::query(
        "UPDATE account_terminations SET finalized_at=finalized_at-interval '31 days'
         WHERE id=$1",
    )
    .bind(closure)
    .execute(pool)
    .await?;

    let state = || {
        sqlx::query_as::<_, (String, Uuid, bool, bool)>(
            "SELECT i.email,i.accepted_by,
                EXISTS(SELECT FROM outbox o WHERE o.kind=$3 AND o.idempotency_key=i.id::text),
                (SELECT disposed_at IS NOT NULL FROM account_terminations WHERE id=$2)
             FROM staff_invites i WHERE i.id=$1",
        )
        .bind(id)
        .bind(closure)
        .bind(MAIL_KIND)
        .fetch_one(pool)
    };
    let worker = Retention(pool.clone(), Some(f.key.clone()));
    sqlx::raw_sql(
        "CREATE FUNCTION fail_disposal_for_test() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN RAISE EXCEPTION 'disposal audit fixture'; END; $$;
         CREATE TRIGGER fail_disposal_for_test BEFORE INSERT ON audit_log
         FOR EACH ROW WHEN (NEW.action='identity.account_disposed')
         EXECUTE FUNCTION fail_disposal_for_test();",
    )
    .execute(pool)
    .await?;
    assert!(worker.run(10).await.is_err());
    assert_eq!(
        state().await?,
        (address.into(), acceptor.account, true, false)
    );
    sqlx::query("DROP TRIGGER fail_disposal_for_test ON audit_log")
        .execute(pool)
        .await?;
    worker.run(10).await?;
    worker.run(10).await?;
    assert_eq!(
        state().await?,
        ("[redacted]".into(), acceptor.account, false, true)
    );

    let (_, cookie) = crate::test_staff::proof_with_cookie(pool, acceptor.account).await?;
    crate::test_staff::recent_password(pool, &cookie).await?;
    let (_, bearer) = cookie.split_once('=').ok_or("missing browser bearer")?;
    assert!(matches!(
        export::stream_download(pool, &export::ExportConfig { enabled: false }, bearer).await,
        Err(axum::http::StatusCode::NOT_FOUND)
    ));
    let stream = export::stream_download(pool, &export::ExportConfig { enabled: true }, bearer)
        .await
        .map_err(|status| format!("acceptor export: {status}"))?;
    let bytes = axum::body::to_bytes(stream, 10_000_000).await?;
    let exported: serde_json::Value = serde_json::from_slice(&bytes)?;
    assert_eq!(exported["staff_invites"][0]["id"], id.to_string());
    assert!(exported["staff_invites"][0]["email"].is_null());
    assert_eq!(
        f.actions(id).await?,
        [
            ("staff.invite.created".into(), f.inviter.account),
            ("staff.invite.accepted".into(), acceptor.account),
        ]
    );
    f.close().await
}
