#![allow(clippy::unwrap_used)]

use super::{Cursor, Filters, store};
use crate::{
    rbac::{Authorizer, CheckContext, MutationAuthorization},
    web::PortalIdentity,
};
use sqlx::{
    AssertSqlSafe, PgPool,
    postgres::{PgConnectOptions, PgPoolOptions},
};
use std::sync::Arc;
use uuid::Uuid;

#[test]
fn validates_filter_fields_and_calendar_range() {
    for raw in [
        "state=done",
        "kind=commerce.refund",
        "from=2026-02-29",
        "from=2026-12-01&to=2026-11-30",
        "from=2026-1-01",
        "recipient=look%20up%40example.test",
        "recipient=example.test",
    ] {
        let mut filters = serde_urlencoded::from_str::<Filters>(raw).unwrap();
        assert!(filters.validate().is_err(), "{raw}");
    }
    let mut valid = serde_urlencoded::from_str::<Filters>(
        "state=failed&kind=notify.news&from=2028-02-29&to=2028-02-29&recipient=Player%40Example.Test",
    )
    .unwrap();
    valid.validate().unwrap();
    assert_eq!(valid.recipient, "player@example.test");
    assert!(serde_urlencoded::from_str::<Filters>("after=invalid").is_err());
}

#[test]
fn localized_filter_round_trips_with_the_admin_language() {
    for lang in ["pl", "en"] {
        let query = format!("lang={lang}&state=failed");
        let mut filters = serde_urlencoded::from_str::<Filters>(&query).unwrap();
        filters.validate().unwrap();
        assert_eq!(filters.query().unwrap(), query);
    }
    assert!(serde_urlencoded::from_str::<Filters>("lang=de").is_err());
    assert!(serde_urlencoded::from_str::<Filters>("lang=pl&unknown=value").is_err());
}

#[tokio::test]
async fn delivery_operations_respect_state_scope_and_batch_size() {
    let Some(_guard) = oteryn_db::test_support::global_lock_guard().await.unwrap() else {
        return;
    };
    let (root, pool, database) = test_database().await;
    let actor: Uuid = sqlx::query_scalar(
        "INSERT INTO accounts(email,password_hash,locale,status,email_verified_at)
         VALUES('operator@example.test','fixture','en','active',now()) RETURNING id",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    let role: Uuid =
        sqlx::query_scalar("INSERT INTO roles(key) VALUES('mail_operator') RETURNING id")
            .fetch_one(&pool)
            .await
            .unwrap();
    sqlx::query("INSERT INTO account_roles(account_id,role_id) VALUES($1,$2)")
        .bind(actor)
        .bind(role)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO role_permissions(role_id,permission) VALUES
        ($1,'admin.access'),($1,'mail.outbox.view'),($1,'mail.outbox.retry'),($1,'mail.outbox.retry_batch')",
    )
    .bind(role)
    .execute(&pool)
    .await
    .unwrap();
    let context = CheckContext {
        account: actor,
        require_staff_mfa: true,
        mfa_verified: true,
        session_proof: Some(crate::test_staff::proof(&pool, actor).await.unwrap()),
    };
    let auth = MutationAuthorization::new(Arc::new(Authorizer::new(
        pool.clone(),
        PortalIdentity::configured_from(pool.clone(), &|_| None),
    )));
    sqlx::query(
        "INSERT INTO outbox(kind,payload,idempotency_key,attempts,last_error,created_at)
         SELECT 'email.account_exists',jsonb_build_object('email','recipient@example.test'), 'fixture-' || n,
             2,'verification delivery failed',now() - make_interval(hours => n)
         FROM generate_series(1,55) n",
    )
    .execute(&pool)
    .await
    .unwrap();
    let pending: Uuid = sqlx::query_scalar(
        "INSERT INTO outbox(kind,payload,idempotency_key) VALUES('email.verify','{}','pending') RETURNING id",
    )
    .fetch_one(&pool)
    .await
    .unwrap();

    let counts = store::counts(&pool).await.unwrap();
    let failed = counts.iter().find(|row| row.state == "failed").unwrap();
    assert_eq!((failed.day, failed.week), (23, 55));
    assert_eq!(
        counts.iter().find(|row| row.state == "sent").unwrap().week,
        0
    );
    let filters = Filters {
        recipient: "recipient@example.test".into(),
        state: "failed".into(),
        ..Filters::default()
    };
    let masked = store::list(&pool, &filters, false).await.unwrap();
    assert_eq!(masked.len(), store::PAGE_SIZE + 1);
    assert!(masked[0].has_recipient);
    assert_eq!(masked[0].recipient, None);
    assert_eq!(
        store::list(&pool, &filters, true).await.unwrap()[0]
            .recipient
            .as_deref(),
        Some("recipient@example.test")
    );
    let last_on_page = &masked[store::PAGE_SIZE - 1];
    let later_page = Filters {
        state: "failed".into(),
        after: Some(Cursor {
            created_at: last_on_page.created_at,
            id: last_on_page.id,
        }),
        ..Filters::default()
    };
    let query = later_page.query().unwrap();
    let later_page: Filters = serde_urlencoded::from_str(&query).unwrap();
    sqlx::query("DELETE FROM outbox WHERE id=$1")
        .bind(last_on_page.id)
        .execute(&pool)
        .await
        .unwrap();
    let older = store::list(&pool, &later_page, false).await.unwrap();
    assert_eq!(older.len(), 15);
    assert_eq!(older[0].id, masked[store::PAGE_SIZE].id);

    assert!(matches!(
        store::apply(
            &pool,
            context,
            &auth,
            store::Action::Cancel(pending, 0),
            Uuid::now_v7()
        )
        .await,
        Err(super::Error::Authorization(crate::rbac::Error::Denied))
    ));
    assert!(matches!(
        store::apply(
            &pool,
            context,
            &auth,
            store::Action::Retry(pending, 0),
            Uuid::now_v7()
        )
        .await,
        Err(super::Error::Conflict)
    ));
    assert!(matches!(
        store::apply(
            &pool,
            context,
            &auth,
            store::Action::RetryKind("commerce.refund"),
            Uuid::now_v7()
        )
        .await,
        Err(super::Error::Invalid)
    ));
    let request_id = Uuid::now_v7();
    let batch = || {
        store::apply(
            &pool,
            context,
            &auth,
            store::Action::RetryKind("email.account_exists"),
            request_id,
        )
    };
    let count = batch().await.unwrap();
    assert_eq!(count, store::BATCH_LIMIT);
    assert_eq!(batch().await.unwrap(), count);
    assert_eq!(
        store::changed(&pool, actor, request_id).await.unwrap(),
        Some(count)
    );
    assert_eq!(
        store::changed(&pool, actor, Uuid::now_v7()).await.unwrap(),
        None
    );
    let audited: (i64, i64) = sqlx::query_as(
        "SELECT count(*), count(DISTINCT request_id) FROM audit_log
         WHERE actor=$1 AND action='mail.outbox.batch_retried' AND after->>'attempts'='2'",
    )
    .bind(actor)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(audited, (i64::from(count), 1));
    let last = store::list(&pool, &filters, false).await.unwrap();
    assert_eq!(last.len(), 4);
    assert!(matches!(
        store::apply(
            &pool,
            context,
            &auth,
            store::Action::Retry(last[0].id, 1),
            Uuid::now_v7()
        )
        .await,
        Err(super::Error::Conflict)
    ));
    assert_eq!(
        store::apply(
            &pool,
            context,
            &auth,
            store::Action::Retry(last[0].id, 2),
            Uuid::now_v7()
        )
        .await
        .unwrap(),
        1
    );

    sqlx::query("INSERT INTO role_permissions(role_id,permission) VALUES($1,'mail.outbox.cancel')")
        .bind(role)
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(
        store::apply(
            &pool,
            context,
            &auth,
            store::Action::Cancel(pending, 0),
            Uuid::now_v7()
        )
        .await
        .unwrap(),
        1
    );
    let state: String = sqlx::query_scalar("SELECT state FROM admin_mail_outbox WHERE id=$1")
        .bind(pending)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(state, "cancelled");
    assert!(matches!(
        store::apply(
            &pool,
            context,
            &auth,
            store::Action::Cancel(pending, 0),
            Uuid::now_v7()
        )
        .await,
        Err(super::Error::Conflict)
    ));

    // The view derives the visible kind from the message template or category.
    sqlx::query(
        "WITH mail AS (
            INSERT INTO email_outbox(account_id,category,recipient,subject,text_body,html_body,
                unsubscribe_url,template_kind,journal_reminder_intent)
            VALUES
              ($1,'forum','reader@example.test','fixture','fixture','fixture',NULL,NULL,NULL),
              ($1,'operational','reader@example.test','fixture','fixture','fixture','fixture',NULL,NULL),
              ($1,'journal_reminder','reader@example.test','fixture','fixture','fixture','fixture',
                'journal-reminder',uuidv7())
            RETURNING id
         )
         INSERT INTO outbox(kind,payload,idempotency_key,last_error)
         SELECT 'notify.email',to_jsonb(id),id::text,'delivery failed' FROM mail",
    )
    .bind(actor)
    .execute(&pool)
    .await
    .unwrap();
    for kind in ["notify.forum", "notify.journal-reminder"] {
        let mut filters = Filters {
            kind: kind.into(),
            ..Filters::default()
        };
        filters.validate().unwrap();
        let jobs = store::list(&pool, &filters, true).await.unwrap();
        assert_eq!(jobs.len(), 1, "{kind}");
        assert_eq!(jobs[0].kind, kind);
        assert_eq!(
            store::apply(
                &pool,
                context,
                &auth,
                store::Action::RetryKind(kind),
                Uuid::now_v7()
            )
            .await
            .unwrap(),
            1,
        );
    }
    assert!(matches!(
        store::apply(
            &pool,
            context,
            &auth,
            store::Action::RetryKind("notify.operational"),
            Uuid::now_v7(),
        )
        .await,
        Err(super::Error::Invalid)
    ));

    // Seed the active bucket in one statement to avoid timing a burst of requests.
    sqlx::query(
        "INSERT INTO web_rate_limits(limiter_name,key_hash,window_start,count)
         SELECT 'mail-outbox-batch',sha256(uuid_send($1)),window_start,5
         FROM (VALUES (date_trunc('minute',now())), (date_trunc('minute',now()) + interval '1 min')) w(window_start)",
    )
    .bind(actor)
    .execute(&pool)
    .await
    .unwrap();
    assert!(matches!(
        store::charge(&pool, actor, store::Quota::Batch).await,
        Err(super::Error::Limited(1..=60))
    ));
    store::charge(&pool, actor, store::Quota::Change)
        .await
        .unwrap();

    drop_database(root, pool, database).await;
}

async fn test_database() -> (PgPool, PgPool, String) {
    let url = std::env::var("PORTAL_TEST_DATABASE_URL").unwrap();
    let root = PgPool::connect(&url).await.unwrap();
    let database = format!("mail_ops_{}", Uuid::now_v7().simple());
    sqlx::query(AssertSqlSafe(format!("CREATE DATABASE {database}")))
        .execute(&root)
        .await
        .unwrap();
    let options: PgConnectOptions = url.parse().unwrap();
    let pool = PgPoolOptions::new()
        .connect_with(options.database(&database))
        .await
        .unwrap();
    oteryn_db::migrate(&pool).await.unwrap();
    (root, pool, database)
}

async fn drop_database(root: PgPool, pool: PgPool, database: String) {
    pool.close().await;
    sqlx::query(AssertSqlSafe(format!("DROP DATABASE {database}")))
        .execute(&root)
        .await
        .unwrap();
}

async fn closed_account(pool: &PgPool) -> (Uuid, Uuid) {
    sqlx::query_as(
        "WITH subject AS (
            INSERT INTO accounts(email,password_hash,locale,status)
            VALUES('terminated+' || uuidv7()::text,'!closed','en','closed') RETURNING id
         )
         INSERT INTO account_terminations(account_id,created_at,scheduled_for,finalized_at)
         SELECT id,now()-interval '60 days',now()-interval '31 days',now()-interval '31 days'
         FROM subject RETURNING account_id,id",
    )
    .fetch_one(pool)
    .await
    .unwrap()
}

#[tokio::test]
async fn retention_waits_for_every_mail_lease_and_prevents_a_new_claim() {
    use oteryn_db::outbox;

    let Some(_guard) = oteryn_db::test_support::global_lock_guard().await.unwrap() else {
        return;
    };
    let (root, pool, database) = test_database().await;
    for kind in [
        "email.verify",
        "email.password-reset",
        "notify.email",
        "notify.operational",
    ] {
        let (account, closure) = closed_account(&pool).await;
        let job_id: Uuid = if kind.starts_with("notify.") {
            sqlx::query_scalar(
                "WITH mail AS (
                    INSERT INTO email_outbox(account_id,category,recipient,subject,text_body,html_body,
                        unsubscribe_url)
                    VALUES($1,$2,'recipient@example.test','fixture','fixture','fixture','fixture')
                    RETURNING id
                 )
                 INSERT INTO outbox(kind,payload,idempotency_key)
                 SELECT 'notify.email',to_jsonb(id),id::text FROM mail RETURNING id",
            )
            .bind(account)
            .bind(if kind == "notify.email" { "news" } else { "operational" })
            .fetch_one(&pool)
            .await
            .unwrap()
        } else {
            sqlx::query_scalar(
                "INSERT INTO outbox(kind,payload,idempotency_key)
                 VALUES($1,jsonb_build_object('account_id',$2::uuid),$2::text) RETURNING id",
            )
            .bind(kind)
            .bind(account)
            .fetch_one(&pool)
            .await
            .unwrap()
        };
        if kind == "notify.operational" {
            sqlx::query(
                "WITH campaign AS (
                    INSERT INTO operational_mail_campaigns(id,author,audience,subject_pl,body_pl,
                        subject_en,body_en)
                    VALUES(uuidv7(),uuidv7(),'all','fixture','fixture','fixture','fixture') RETURNING id
                 )
                 INSERT INTO operational_mail_recipients(campaign_id,account_id,locale,address_digest,
                    verified_at,consent_at,mail_id,job_id)
                 SELECT campaign.id,$1,'en',sha256('fixture'::bytea),now(),now(),mail.id,$2
                 FROM campaign CROSS JOIN email_outbox mail WHERE account_id=$1",
            )
            .bind(account)
            .bind(job_id)
            .execute(&pool)
            .await
            .unwrap();
        }
        let dispose =
            || sqlx::query_scalar::<_, bool>("SELECT platform_dispose_account($1)").bind(closure);
        let mut tx = pool.begin().await.unwrap();
        assert!(dispose().fetch_one(&mut *tx).await.unwrap(), "{kind}");
        assert!(
            outbox::claim(&pool, 1, 60).await.unwrap().is_empty(),
            "{kind}"
        );
        tx.rollback().await.unwrap();

        // A claim transaction can own the row before its lease is visible.
        let mut claiming = pool.begin().await.unwrap();
        sqlx::query("SELECT id FROM outbox WHERE id=$1 FOR UPDATE")
            .bind(job_id)
            .execute(&mut *claiming)
            .await
            .unwrap();
        assert!(!dispose().fetch_one(&pool).await.unwrap(), "{kind}");
        claiming.rollback().await.unwrap();

        let jobs = outbox::claim(&pool, 1, 60).await.unwrap();
        assert_eq!(jobs.len(), 1, "{kind}");
        let job = &jobs[0];
        assert_eq!(job.id, job_id);
        assert!(!dispose().fetch_one(&pool).await.unwrap(), "{kind}");
        assert!(outbox::renew(&pool, job, 60).await.unwrap(), "{kind}");
        assert!(
            outbox::finish(&pool, job, None, false).await.unwrap(),
            "{kind}"
        );
        assert!(dispose().fetch_one(&pool).await.unwrap(), "{kind}");
        assert!(!dispose().fetch_one(&pool).await.unwrap(), "{kind}");
        assert!(
            !sqlx::query_scalar::<_, bool>("SELECT EXISTS (SELECT FROM outbox WHERE id=$1)")
                .bind(job_id)
                .fetch_one(&pool)
                .await
                .unwrap(),
            "{kind}"
        );
    }
    drop_database(root, pool, database).await;
}

#[tokio::test]
async fn sent_verification_mail_resolves_recipient_without_bearer() {
    let Some(_guard) = oteryn_db::test_support::global_lock_guard().await.unwrap() else {
        return;
    };
    let (root, pool, database) = test_database().await;
    let email = "verify-recipient@example.test";
    let account: Uuid = sqlx::query_scalar(
        "INSERT INTO accounts(email,password_hash,locale,status)
         VALUES($1,'fixture','en','pending_verification') RETURNING id",
    )
    .bind(email)
    .fetch_one(&pool)
    .await
    .unwrap();
    let mut tx = pool.begin().await.unwrap();
    oteryn_identity::verify::issue(&mut tx, account, "en")
        .await
        .unwrap();
    tx.commit().await.unwrap();

    let filters = Filters {
        kind: "email.verify".into(),
        ..Filters::default()
    };
    let pending = store::list(&pool, &filters, true).await.unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].recipient.as_deref(), Some(email));
    let jobs = oteryn_db::outbox::claim(&pool, 1, 60).await.unwrap();
    let job = &jobs[0];
    assert_eq!(job.id, pending[0].id);
    assert!(
        oteryn_db::outbox::finish(&pool, job, None, false)
            .await
            .unwrap()
    );

    let payload: (bool, bool) = sqlx::query_as(
        "SELECT o.payload ? 'token', EXISTS (
            SELECT 1 FROM account_email_tokens t
            WHERE t.account_id=$2 AND encode(t.token_hash, 'hex')=o.payload->>'token_sha256'
         ) FROM outbox o WHERE o.id=$1",
    )
    .bind(job.id)
    .bind(account)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(payload, (false, true));

    let sent = Filters {
        kind: "email.verify".into(),
        state: "sent".into(),
        ..Filters::default()
    };
    let rows = store::list(&pool, &sent, true).await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].recipient.as_deref(), Some(email));
    let matching = Filters {
        recipient: email.into(),
        ..sent
    };
    let rows = store::list(&pool, &matching, true).await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].id, job.id);
    let nonmatching = Filters {
        recipient: "other@example.test".into(),
        ..matching
    };
    assert!(
        store::list(&pool, &nonmatching, true)
            .await
            .unwrap()
            .is_empty()
    );
    drop_database(root, pool, database).await;
}

#[tokio::test]
async fn retention_erases_account_exists_recipient_after_delivery() {
    let Some(_guard) = oteryn_db::test_support::global_lock_guard().await.unwrap() else {
        return;
    };
    let (root, pool, database) = test_database().await;
    let (account, closure) = closed_account(&pool).await;
    let job: Uuid = sqlx::query_scalar(
        "INSERT INTO outbox(kind,payload,idempotency_key)
         VALUES('email.account_exists',jsonb_build_object('account_id',$1::uuid,'email',
         'recipient@example.test'),$1::text) RETURNING id",
    )
    .bind(account)
    .fetch_one(&pool)
    .await
    .unwrap();
    let filters = Filters {
        kind: "email.account_exists".into(),
        ..Filters::default()
    };
    let rows = store::list(&pool, &filters, true).await.unwrap();
    assert_eq!(rows[0].recipient.as_deref(), Some("recipient@example.test"));
    let dispose =
        || sqlx::query_scalar::<_, bool>("SELECT platform_dispose_account($1)").bind(closure);
    let jobs = oteryn_db::outbox::claim(&pool, 1, 60).await.unwrap();
    assert_eq!(jobs[0].id, job);
    assert!(!dispose().fetch_one(&pool).await.unwrap());
    assert!(
        oteryn_db::outbox::finish(&pool, &jobs[0], None, false)
            .await
            .unwrap()
    );
    assert!(dispose().fetch_one(&pool).await.unwrap());
    assert!(store::list(&pool, &filters, true).await.unwrap().is_empty());

    // Simulate a closure disposed by the previous migration.
    let (account, closure) = closed_account(&pool).await;
    sqlx::query(
        "INSERT INTO outbox(kind,payload,idempotency_key,state)
         VALUES('email.account_exists',jsonb_build_object('account_id',$1::uuid,'email',
         'recipient@example.test'),$1::text,'done')",
    )
    .bind(account)
    .execute(&pool)
    .await
    .unwrap();
    let disposal_audit = || {
        sqlx::query_scalar::<_, Uuid>(
            "SELECT disposal_audit_id FROM account_terminations WHERE id=$1",
        )
        .bind(closure)
        .fetch_one(&pool)
    };
    assert!(
        sqlx::query_scalar::<_, bool>("SELECT platform_dispose_account_records($1)")
            .bind(closure)
            .fetch_one(&pool)
            .await
            .unwrap()
    );
    let original_audit = disposal_audit().await.unwrap();
    assert_eq!(store::list(&pool, &filters, true).await.unwrap().len(), 1);
    let dispose =
        || sqlx::query_scalar::<_, bool>("SELECT platform_dispose_account($1)").bind(closure);
    assert!(dispose().fetch_one(&pool).await.unwrap());
    assert!(store::list(&pool, &filters, true).await.unwrap().is_empty());
    assert!(!dispose().fetch_one(&pool).await.unwrap());
    assert_eq!(disposal_audit().await.unwrap(), original_audit);
    drop_database(root, pool, database).await;
}

#[tokio::test]
async fn verified_legacy_erasure_targets_only_pre_closure_invitations_and_attempts() {
    let Some(_guard) = oteryn_db::test_support::global_lock_guard().await.unwrap() else {
        return;
    };
    let (root, pool, database) = test_database().await;
    let (_, closure) = closed_account(&pool).await;
    let attempts: Vec<(Uuid, String, Uuid)> = sqlx::query_as(
        "WITH inviter AS (
            INSERT INTO accounts(email,password_hash,locale,status)
            VALUES('inviter@example.test','fixture','en','active') RETURNING id
         ), invitations AS (
            INSERT INTO referral_email_invitations(inviter_id,recipient,kind,created_at)
            SELECT inviter.id,recipient,kind,created_at FROM inviter CROSS JOIN (VALUES
              ('former@example.test','new',now()-interval '32 days'),
              ('former@example.test','returning',now()-interval '29 days'),
              ('unrelated@example.test','new',now()-interval '32 days')
            ) AS mail(recipient,kind,created_at) RETURNING id,inviter_id,recipient,kind
         ), attempts AS (
             INSERT INTO referral_email_attempts(invitation_id,inviter_id)
             SELECT id,inviter_id FROM invitations RETURNING id,invitation_id
         )
         SELECT i.id,i.recipient || ':' || i.kind,a.id
         FROM invitations i JOIN attempts a ON a.invitation_id=i.id ORDER BY 2",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    let [old, later, unrelated]: &[_; 3] = attempts.as_slice().try_into().unwrap();
    assert_eq!(old.1, "former@example.test:new");
    assert_eq!(later.1, "former@example.test:returning");
    assert_eq!(unrelated.1, "unrelated@example.test:new");
    let staff: Uuid = sqlx::query_scalar(
        "INSERT INTO staff_invitations(inviter,email,role_id,locale,token_hash,created_at,expires_at)
         SELECT a.id,'former@example.test',r.id,'en',sha256('fixture'::bytea),
             now()-interval '32 days',now()-interval '31 days'
         FROM accounts a CROSS JOIN roles r
         WHERE a.email='inviter@example.test' AND r.key='platform_admin' RETURNING id",
    ).fetch_one(&pool).await.unwrap();
    assert!(
        sqlx::query_scalar::<_, bool>("SELECT platform_dispose_account($1)")
            .bind(closure)
            .fetch_one(&pool)
            .await
            .unwrap()
    );
    let erase = || {
        sqlx::query_scalar::<_, i64>("SELECT platform_erase_legacy_invitations($1,$2,$3)")
            .bind(closure)
            .bind(vec![old.0, later.0])
            .bind(vec![staff])
    };
    assert_eq!(erase().fetch_one(&pool).await.unwrap(), 2);
    assert_eq!(erase().fetch_one(&pool).await.unwrap(), 0);
    let survivors: Vec<String> = sqlx::query_scalar(
        "SELECT recipient || ':' || kind FROM referral_email_invitations ORDER BY lower(recipient)",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(
        survivors,
        [
            "former@example.test:returning",
            "unrelated@example.test:new"
        ]
    );
    let remaining: Vec<Uuid> =
        sqlx::query_scalar("SELECT id FROM referral_email_attempts ORDER BY id")
            .fetch_all(&pool)
            .await
            .unwrap();
    let mut expected = [later.2, unrelated.2];
    expected.sort();
    assert_eq!(remaining, expected);
    assert!(!sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS (SELECT FROM staff_invitations WHERE id=$1)",
    ).bind(staff).fetch_one(&pool).await.unwrap());
    drop_database(root, pool, database).await;
}

#[tokio::test]
async fn failed_verification_mail_erases_bearer_only_at_terminal_state()
-> Result<(), Box<dyn std::error::Error>> {
    use oteryn_db::outbox::{claim, finish};

    let _guard = oteryn_db::test_support::global_lock_guard()
        .await?
        .ok_or("PostgreSQL required")?;
    let (root, pool, database) = test_database().await;
    let password_hash = oteryn_identity::password::hash("verification test password")?;

    for (scenario, max_attempts) in [("permanent", 3), ("exhausted", 1), ("expired-lease", 1)] {
        let account: Uuid = sqlx::query_scalar(
            "INSERT INTO accounts(email,password_hash,locale,status)
             VALUES($1,$2,'en','pending_verification') RETURNING id",
        )
        .bind(format!("{scenario}@example.test"))
        .bind(&password_hash)
        .fetch_one(&pool)
        .await?;
        let mut tx = pool.begin().await?;
        oteryn_identity::verify::issue(&mut tx, account, "en").await?;
        sqlx::query(
            "UPDATE outbox SET max_attempts=$2
             WHERE kind='email.verify' AND payload->>'account_id'=$1",
        )
        .bind(account.to_string())
        .bind(max_attempts)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;

        let jobs = claim(&pool, 1, 60).await?;
        let [job] = jobs.as_slice() else {
            return Err("expected one verification delivery".into());
        };
        assert_eq!(job.kind, "email.verify");
        let payload = async || {
            sqlx::query_as::<_, (String, bool, bool)>(
                "SELECT o.state, o.payload ? 'token', EXISTS (
                    SELECT 1 FROM account_email_tokens t
                    WHERE t.account_id=$2 AND encode(t.token_hash, 'hex')=o.payload->>'token_sha256'
                 ) FROM outbox o WHERE o.id=$1",
            )
            .bind(job.id)
            .bind(account)
            .fetch_one(&pool)
            .await
        };
        assert_eq!(payload().await?, ("running".into(), true, false));

        if scenario == "expired-lease" {
            sqlx::query("UPDATE outbox SET leased_until=now() WHERE id=$1")
                .bind(job.id)
                .execute(&pool)
                .await?;
            assert!(!finish(&pool, job, None, false).await?);
            assert!(claim(&pool, 1, 60).await?.is_empty());
        } else if scenario == "permanent" {
            assert!(finish(&pool, job, Some("temporary delivery failure"), false).await?);
            assert_eq!(payload().await?, ("pending".into(), true, false));
            sqlx::query("UPDATE outbox SET run_after=now() WHERE id=$1")
                .bind(job.id)
                .execute(&pool)
                .await?;
            let retries = claim(&pool, 1, 60).await?;
            let [retry] = retries.as_slice() else {
                return Err("expected one verification retry".into());
            };
            assert_eq!(retry.id, job.id);
            assert!(finish(&pool, retry, Some("permanent delivery failure"), true).await?);
        } else {
            assert!(finish(&pool, job, Some("final delivery failure"), false).await?);
        }

        assert_eq!(payload().await?, ("dead".into(), false, true), "{scenario}");
    }

    drop_database(root, pool, database).await;
    Ok(())
}

#[test]
fn address_change_summary_has_no_batch_action() {
    assert_eq!(super::state_key("expired"), "mail-expired");
    assert!(super::kind_key("email.change").is_none());
    assert!(
        serde_urlencoded::from_str::<Filters>("kind=email.change")
            .is_ok_and(|mut filters| filters.validate().is_err())
    );
}

#[tokio::test]
async fn delivery_summary_tracks_change_retries_expiry_and_worker_progress()
-> Result<(), Box<dyn std::error::Error>> {
    let _guard = oteryn_db::test_support::global_lock_guard()
        .await?
        .ok_or("PostgreSQL required")?;
    let (root, pool, database) = test_database().await;
    assert_eq!(store::progress(&pool).await?, (false, false));
    sqlx::query("WITH owner AS (
        INSERT INTO accounts(email,password_hash,locale,status)
        VALUES('old@example.test','fixture','en','active') RETURNING id,email
    ), proposal AS (
        INSERT INTO account_email_changes(account_id,kind,old_email,new_email,
            confirmation_hash,revert_hash,immediate,apply_after,expires_at,revert_until)
        SELECT id,'primary',email,'new@example.test',sha256('confirm'::bytea),
            sha256('revert'::bytea),false,now(),now()-interval '1 hour',now()+interval '1 day'
        FROM owner RETURNING id,old_email,new_email
    )
    INSERT INTO account_email_change_mail(change_id,recipient,subject,body,delivery_attempts,created_at)
    SELECT id,unnest(ARRAY[old_email,new_email]),'Notice','Private',3,now()-interval '8 days' FROM proposal")
        .execute(&pool).await?;
    let counts = store::delivery_counts(&pool).await?;
    assert_eq!(
        counts
            .iter()
            .map(|r| (r.kind.as_str(), r.state.as_str(), r.total, r.aged))
            .collect::<Vec<_>>(),
        [
            ("email.change", "expired", 1, 0),
            ("email.change", "failed", 1, 1)
        ]
    );
    sqlx::query("INSERT INTO portal_worker_heartbeat(seen_at) VALUES(now())")
        .execute(&pool)
        .await?;
    sqlx::query("INSERT INTO outbox_schedule_success(kind,completed_at) VALUES('identity.email-change',now())").execute(&pool).await?;
    assert_eq!(store::progress(&pool).await?, (true, true));
    drop_database(root, pool, database).await;
    Ok(())
}
