use super::*;
use crate::dashboard::{Actor, Result};
use crate::reminders::{Evidence, Kind, Reminders};
use axum::{body::Body, http::Request};
use sha2::{Digest, Sha256};
use std::sync::{
    Mutex,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};
use tower::ServiceExt;

const PATH: &str = "/en/account/journal/reminders";
const ORIGIN: &str = "https://portal.example";
const ENDPOINT: &str = "https://fcm.googleapis.com/fcm/send/test-browser";
const PUBLIC_KEY: &str =
    "BGsX0fLhLEJH-Lzm5WOkQPJ3A32BLeszoPShOUXYmMKWT-NC4v4af5uO5-tKfA-eFivOM1drMV7Oy7ZAaDe_UfU";

#[derive(Debug)]
struct EvidenceSource {
    fresh: AtomicBool,
    consent: AtomicBool,
}
impl Authority for EvidenceSource {
    fn revalidate(&self, intent: &Intent, now: i64) -> Result<Option<Evidence>> {
        let current = self.fresh.load(Ordering::SeqCst);
        Ok(Some(Evidence {
            observed_at_ms: if current { now } else { now - 10_001 },
            clock_uncertainty_ms: 0,
            current_cut: None,
            baseline_complete: true,
            active_account: true,
            channel_opt_in: self.consent.load(Ordering::SeqCst),
            source_due_at_ms: Some(intent.due_at_ms),
            premium_commercial_agrees: true,
            stamina_minutes: None,
        }))
    }
}

#[derive(Default)]
struct Capture(Mutex<Vec<(String, Uuid)>>);
#[async_trait::async_trait]
impl Transport for Capture {
    async fn send(&self, subscription: &Subscription, reference: Uuid) -> Result<SendOutcome> {
        self.0
            .lock()
            .map_err(|_| denied())?
            .push((subscription.endpoint.clone(), reference));
        Ok(SendOutcome::Sent)
    }
}

async fn account(pool: &PgPool, digit: char) -> Result<(Uuid, String, String)> {
    let owner = Uuid::now_v7();
    let cookie = digit.to_string().repeat(64);
    let csrf = "c".repeat(64);
    sqlx::query(
        "INSERT INTO accounts(id,email,status,email_verified_at,password_hash,locale)
                 VALUES($1,$2,'active',now(),'unused','en')",
    )
    .bind(owner)
    .bind(format!("{owner}@example.test"))
    .execute(pool)
    .await?;
    sqlx::query("INSERT INTO web_sessions(id_hash,account_id,idle_expires_at,absolute_expires_at,user_agent_summary,csrf_token,authorization_generation)
                 SELECT $1,id,now()+interval '1 hour',now()+interval '1 hour','test',$3,native_security_generation FROM accounts WHERE id=$2")
        .bind(Sha256::digest(cookie.as_bytes()).to_vec())
        .bind(owner)
        .bind(&csrf)
        .execute(pool).await?;
    Ok((owner, format!("{}={cookie}", session::COOKIE_NAME), csrf))
}

fn subscription(endpoint: &str) -> serde_json::Value {
    serde_json::json!({
        "endpoint": endpoint,
        "keys": {"p256dh": PUBLIC_KEY, "auth": "AAAAAAAAAAAAAAAAAAAAAA"},
        "expirationTime": null,
    })
}

fn bazaar_subscription(endpoint: &str) -> serde_json::Value {
    let mut body = subscription(endpoint);
    body["bazaar"] = true.into();
    body
}

async fn request(
    app: &Router,
    method: &str,
    cookie: &str,
    csrf: &str,
    origin: &str,
    body: serde_json::Value,
) -> Result<StatusCode> {
    Ok(app
        .clone()
        .oneshot(
            Request::builder()
                .method(method)
                .uri(PATH)
                .header("cookie", cookie)
                .header("x-csrf-token", csrf)
                .header("origin", origin)
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))?,
        )
        .await?
        .status())
}

#[tokio::test]
async fn postgres_browser_consent_and_reference_only_delivery() -> Result<()> {
    let Ok(url) = std::env::var("PORTAL_TEST_DATABASE_URL") else {
        eprintln!("PostgreSQL push test skipped: PORTAL_TEST_DATABASE_URL unset");
        return Ok(());
    };
    let schema = format!("push_{}", Uuid::now_v7().simple());
    let admin = PgPool::connect(&url).await?;
    sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
        .execute(&admin)
        .await?;
    let search_path = schema.clone();
    let pool = sqlx::postgres::PgPoolOptions::new()
        .after_connect(move |conn, _| {
            let search_path = search_path.clone();
            Box::pin(async move {
                sqlx::query("SELECT set_config('search_path',$1,false)")
                    .bind(search_path)
                    .execute(conn)
                    .await?;
                Ok(())
            })
        })
        .connect(&url)
        .await?;
    let result = async {
        oteryn_db::migrate(&pool).await?;
        push_rollback_retains_the_applied_migration(&pool).await?;
        exercise(&pool).await?;
        bazaar_push_worker(&pool).await?;
        bazaar_push_requires_explicit_consent(&pool).await?;
        bazaar_push_rechecks_authority(&pool).await?;
        bazaar_push_checks_deadline_after_account_lock(&pool).await?;
        bazaar_push_matches_trade_lock_order(&pool).await?;
        push_claim_follows_account_disposal_order(&pool).await?;
        bazaar_email_claim_follows_account_disposal_order(&pool).await?;
        bazaar_push_enrollment_during_schedule(&pool).await?;
        push_batch_survives_post_claim_failures(&pool).await?;
        bazaar_push_waits_for_restriction(&pool).await
    }
    .await;
    pool.close().await;
    sqlx::query(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
        .execute(&admin)
        .await?;
    result
}

async fn exercise(pool: &PgPool) -> Result<()> {
    let flags = Flags {
        reminders: true,
        web_push: true,
        ..Flags::default()
    };
    let (owner, cookie, csrf) = account(pool, 'a').await?;
    let (_, other, other_csrf) = account(pool, 'b').await?;
    let disabled = browser_router(
        pool.clone(),
        Flags::default(),
        ORIGIN,
        Some(PUBLIC_KEY.into()),
    );
    let app = browser_router(pool.clone(), flags, ORIGIN, Some(PUBLIC_KEY.into()));
    let body = subscription(ENDPOINT);
    let undeliverable = browser_router(pool.clone(), flags, ORIGIN, None);
    let response = undeliverable
        .clone()
        .oneshot(
            Request::get(PATH)
                .header(header::COOKIE, &cookie)
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let html = String::from_utf8(
        axum::body::to_bytes(response.into_body(), 16384)
            .await?
            .to_vec(),
    )?;
    assert!(!html.contains("id=\"push-enable\""));
    assert!(html.contains("Browser reminder delivery is unavailable."));
    assert_eq!(
        request(&undeliverable, "POST", &cookie, &csrf, ORIGIN, body.clone()).await?,
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(
        request(&undeliverable, "POST", &cookie, "", ORIGIN, body.clone()).await?,
        StatusCode::FORBIDDEN
    );
    let count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM pd_journal_push_subscriptions WHERE account_id=$1",
    )
    .bind(owner)
    .fetch_one(pool)
    .await?;
    assert_eq!(count, 0);
    assert_eq!(
        request(&disabled, "GET", &cookie, &csrf, ORIGIN, body.clone()).await?,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        request(&app, "GET", &cookie, &csrf, ORIGIN, body.clone()).await?,
        StatusCode::OK
    );
    assert_eq!(
        request(&app, "POST", "", "", ORIGIN, body.clone()).await?,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        request(&app, "POST", &cookie, "", ORIGIN, body.clone()).await?,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        request(
            &app,
            "POST",
            &cookie,
            &csrf,
            "https://other.example",
            body.clone()
        )
        .await?,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        request(
            &app,
            "POST",
            &cookie,
            &csrf,
            ORIGIN,
            subscription("https://fcm.googleapis.com@other.example/")
        )
        .await?,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        request(&app, "POST", &cookie, &csrf, ORIGIN, body.clone()).await?,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        request(&app, "POST", &other, &other_csrf, ORIGIN, body.clone()).await?,
        StatusCode::FORBIDDEN
    );
    let revoke = serde_json::json!({"endpoint": ENDPOINT});
    assert_eq!(
        request(&app, "DELETE", &other, &other_csrf, ORIGIN, revoke.clone()).await?,
        StatusCode::FORBIDDEN
    );

    let reminders = Reminders {
        pool: pool.clone(),
        flags,
    };
    let authority = EvidenceSource {
        fresh: AtomicBool::new(true),
        consent: AtomicBool::new(true),
    };
    let capture = Capture::default();
    let actor = Actor {
        account: owner,
        active: true,
        staff_access: false,
    };
    let mut intent = Intent {
        owner,
        character: None,
        cut: None,
        kind: Kind::Premium,
        entity: "private-premium".into(),
        channel: Channel::WebPush,
        due_at_ms: 1,
    };
    let now = now_ms()?;
    let id = reminders.schedule(actor, &intent, &authority, now).await?;
    assert!(
        reminders
            .dispatch(id, &intent, &authority, &PushDelivery, now)
            .await?
    );
    assert!(
        !reminders
            .dispatch(id, &intent, &authority, &PushDelivery, now)
            .await?
    );
    let (left, right) = tokio::join!(
        deliver_next(&reminders, &authority, &capture),
        deliver_next(&reminders, &authority, &capture),
    );
    assert_eq!(u8::from(left?) + u8::from(right?), 1);
    assert_eq!(
        *capture.0.lock().map_err(|_| denied())?,
        [(ENDPOINT.into(), id)]
    );

    // Even an enqueue replay after the transport attempt keeps the original claim.
    let mut retry = pool.begin().await?;
    PushDelivery.enqueue(&mut retry, id, &intent).await?;
    retry.commit().await?;
    assert!(!deliver_next(&reminders, &authority, &capture).await?);

    for state in ["stale", "consent", "expired", "revoked"] {
        intent.entity = state.into();
        let id = reminders.schedule(actor, &intent, &authority, now).await?;
        assert!(
            reminders
                .dispatch(id, &intent, &authority, &PushDelivery, now)
                .await?
        );
        match state {
            "stale" => authority.fresh.store(false, Ordering::SeqCst),
            "consent" => authority.consent.store(false, Ordering::SeqCst),
            "expired" => {
                sqlx::query(
                    "UPDATE pd_journal_push_subscriptions SET expires_at_ms=1 WHERE account_id=$1",
                )
                .bind(owner)
                .execute(pool)
                .await?;
            }
            _ => {
                assert_eq!(
                    request(
                        &undeliverable,
                        "DELETE",
                        &cookie,
                        &csrf,
                        ORIGIN,
                        revoke.clone()
                    )
                    .await?,
                    StatusCode::NO_CONTENT
                );
                assert_eq!(
                    request(&app, "POST", &cookie, &csrf, ORIGIN, body.clone()).await?,
                    StatusCode::NO_CONTENT
                );
            }
        }
        assert!(!deliver_next(&reminders, &authority, &capture).await?);
        assert_eq!(capture.0.lock().map_err(|_| denied())?.len(), 1);
        authority.fresh.store(true, Ordering::SeqCst);
        authority.consent.store(true, Ordering::SeqCst);
        assert_eq!(
            request(&app, "POST", &cookie, &csrf, ORIGIN, body.clone()).await?,
            StatusCode::NO_CONTENT
        );
    }
    Ok(())
}

#[tokio::test]
async fn provider_request_encrypts_only_the_reference() -> Result<()> {
    use http_body_util::BodyExt;

    let (vapid, _) = ece::generate_keypair_and_auth_secret()?;
    let vapid = p256::SecretKey::from_slice(vapid.raw_components()?.private_key())?;
    let vapid =
        VapidKey::from_base64(&URL_SAFE_NO_PAD.encode(vapid.to_bytes())).ok_or_else(denied)?;
    let (receiver, auth) = ece::generate_keypair_and_auth_secret()?;
    let subscription = Subscription {
        endpoint: ENDPOINT.into(),
        keys: Keys {
            p256dh: URL_SAFE_NO_PAD.encode(receiver.pub_as_raw()?),
            auth: URL_SAFE_NO_PAD.encode(auth),
        },
        expires_at_ms: None,
        bazaar: false,
    };
    let reference = Uuid::now_v7();
    let request = push_request(&vapid, ORIGIN, &subscription, reference)?;
    assert_eq!(request.uri(), ENDPOINT);
    assert_eq!(request.method(), "POST");
    assert_eq!(request.headers()["ttl"], "0");
    assert_eq!(request.headers()[header::CONTENT_ENCODING], "aes128gcm");
    assert!(request.headers()[header::AUTHORIZATION].is_sensitive());
    assert!(
        request.headers()[header::AUTHORIZATION]
            .to_str()?
            .starts_with("vapid t=")
    );
    let bytes = request.into_body().collect().await?.to_bytes();
    let payload = ece::decrypt(&receiver.raw_components()?, &auth, &bytes)?;
    assert_eq!(payload, reference.to_string().as_bytes());
    Ok(())
}

#[test]
fn vapid_authorization_is_a_verifiable_es256_jwt_for_the_endpoint_origin() -> Result<()> {
    use p256::ecdsa::{Signature, VerifyingKey, signature::Verifier};

    let secret = p256::SecretKey::from_slice(&[7u8; 32])?;
    let key =
        VapidKey::from_base64(&URL_SAFE_NO_PAD.encode(secret.to_bytes())).ok_or_else(denied)?;
    let now = 1_800_000_000;
    let value = key
        .authorization(ENDPOINT, ORIGIN, now)
        .ok_or_else(denied)?;
    let (token, public) = value
        .strip_prefix("vapid t=")
        .and_then(|rest| rest.split_once(", k="))
        .ok_or_else(denied)?;
    let public = URL_SAFE_NO_PAD.decode(public)?;
    // The advertised key is the uncompressed SEC1 point of the configured secret.
    assert_eq!(
        public,
        p256::PublicKey::from_sec1_bytes(&public)?
            .to_sec1_bytes()
            .to_vec()
    );
    assert_eq!(
        p256::PublicKey::from_sec1_bytes(&public)?,
        secret.public_key()
    );
    assert_eq!((public.len(), public[0]), (65, 4));
    let (signed, signature) = token.rsplit_once('.').ok_or_else(denied)?;
    let signature = Signature::from_slice(&URL_SAFE_NO_PAD.decode(signature)?)?;
    VerifyingKey::from_sec1_bytes(&public)?.verify(signed.as_bytes(), &signature)?;
    let (head, claims) = signed.split_once('.').ok_or_else(denied)?;
    let head: serde_json::Value = serde_json::from_slice(&URL_SAFE_NO_PAD.decode(head)?)?;
    assert_eq!(head["alg"], "ES256");
    assert_eq!(head["typ"], "JWT");
    let claims: serde_json::Value = serde_json::from_slice(&URL_SAFE_NO_PAD.decode(claims)?)?;
    assert_eq!(claims["aud"], "https://fcm.googleapis.com");
    assert_eq!(claims["sub"], ORIGIN);
    let exp = claims["exp"].as_u64().ok_or_else(denied)?;
    assert!(exp > now && exp <= now + 24 * 60 * 60);
    // A tampered claim set no longer verifies.
    let forged = signed.replacen('.', ".e30", 1);
    assert!(
        VerifyingKey::from_sec1_bytes(&public)?
            .verify(forged.as_bytes(), &signature)
            .is_err()
    );
    Ok(())
}

#[test]
fn push_terminal_provider_rejection_is_a_delivery_outcome() -> Result<()> {
    assert!(matches!(
        outcome(StatusCode::FORBIDDEN),
        SendOutcome::Rejected
    ));
    Ok(())
}

#[test]
fn push_retry_policy() -> Result<()> {
    for status in [StatusCode::NOT_FOUND, StatusCode::GONE] {
        assert!(matches!(outcome(status), SendOutcome::Expired));
    }
    for status in [
        StatusCode::INTERNAL_SERVER_ERROR,
        StatusCode::SERVICE_UNAVAILABLE,
    ] {
        assert!(matches!(
            outcome(status),
            SendOutcome::Retryable {
                retry_after_seconds: 0
            }
        ));
    }
    assert_eq!(
        (0..=5).map(retry_delay_seconds).collect::<Vec<_>>(),
        [None, Some(30), Some(60), Some(120), Some(240), None]
    );
    Ok(())
}

struct FixtureSender {
    responses: Mutex<std::collections::VecDeque<StatusCode>>,
    capture: Capture,
}

#[async_trait::async_trait]
impl Transport for FixtureSender {
    async fn send(&self, subscription: &Subscription, reference: Uuid) -> Result<SendOutcome> {
        // Record every attempt, including unexpected sends after the scripted responses run out.
        self.capture.send(subscription, reference).await?;
        let status = self
            .responses
            .lock()
            .map_err(|_| denied())?
            .pop_front()
            .ok_or_else(denied)?;
        Ok(outcome(status))
    }
}

async fn bazaar_push_worker(pool: &PgPool) -> Result<()> {
    let flags = Flags {
        reminders: true,
        web_push: true,
        ..Flags::default()
    };
    let (owner, cookie, csrf) = account(pool, 'd').await?;
    let app = browser_router(pool.clone(), flags, ORIGIN, Some(PUBLIC_KEY.into()));
    let endpoint = "https://fcm.googleapis.com/fcm/send/bazaar-test";
    assert_eq!(
        request(&app, "POST", &cookie, &csrf, ORIGIN, subscription(endpoint)).await?,
        StatusCode::NO_CONTENT
    );
    let reminders = Reminders {
        pool: pool.clone(),
        flags,
    };
    let sender = FixtureSender {
        responses: Mutex::new([StatusCode::SERVICE_UNAVAILABLE, StatusCode::GONE].into()),
        capture: Capture::default(),
    };
    sqlx::query(
        "INSERT INTO bazaar_listings(id,owner,kind,form,currency,price,accept_offers,state,ends_at)
         VALUES(uuidv7(),$1,'item','auction','coins',100,false,'active',clock_timestamp()+interval '4 minutes'),
               (uuidv7(),$1,'item','auction','coins',100,false,'active',clock_timestamp()+interval '6 minutes')",
    )
    .bind(owner)
    .execute(pool)
    .await?;

    assert!(
        dispatch_due(&reminders, &sender, &|| Err(denied()))
            .await
            .is_err()
    );
    dispatch_due(&reminders, &sender, &|| Ok(true)).await?;
    assert!(sender.capture.0.lock().map_err(|_| denied())?.is_empty());

    assert_eq!(
        request(
            &app,
            "POST",
            &cookie,
            &csrf,
            ORIGIN,
            bazaar_subscription(endpoint)
        )
        .await?,
        StatusCode::NO_CONTENT
    );
    dispatch_due(&reminders, &sender, &|| Ok(true)).await?;
    let (reference, delayed): (Uuid, bool) = sqlx::query_as(
        "SELECT q.intent_id, q.retry_at>clock_timestamp()+interval '20 seconds'
         FROM pd_journal_push_queue q JOIN pd_scoped_reminders r ON r.id=q.intent_id
         WHERE r.account_id=$1 AND q.attempts=1 AND NOT q.claimed",
    )
    .bind(owner)
    .fetch_one(pool)
    .await?;
    assert!(delayed);
    dispatch_due(&reminders, &sender, &|| Ok(true)).await?;
    assert_eq!(
        *sender.capture.0.lock().map_err(|_| denied())?,
        [(endpoint.into(), reference)]
    );
    sqlx::query("UPDATE pd_journal_push_queue SET retry_at=clock_timestamp() WHERE intent_id=$1")
        .bind(reference)
        .execute(pool)
        .await?;
    dispatch_due(&reminders, &sender, &|| Ok(true)).await?;
    assert_eq!(
        *sender.capture.0.lock().map_err(|_| denied())?,
        [(endpoint.into(), reference), (endpoint.into(), reference)]
    );
    let subscriptions: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM pd_journal_push_subscriptions WHERE account_id=$1",
    )
    .bind(owner)
    .fetch_one(pool)
    .await?;
    assert_eq!(subscriptions, 0);

    assert_eq!(
        request(
            &app,
            "POST",
            &cookie,
            &csrf,
            ORIGIN,
            bazaar_subscription(endpoint)
        )
        .await?,
        StatusCode::NO_CONTENT
    );
    sqlx::query(
        "INSERT INTO bazaar_listings(id,owner,kind,form,currency,price,accept_offers,state,ends_at)
         VALUES(uuidv7(),$1,'item','auction','coins',100,false,'active',clock_timestamp()+interval '3 minutes')",
    ).bind(owner).execute(pool).await?;
    sender
        .responses
        .lock()
        .map_err(|_| denied())?
        .push_back(StatusCode::SERVICE_UNAVAILABLE);
    dispatch_due(&reminders, &sender, &|| Ok(true)).await?;
    assert_eq!(sender.capture.0.lock().map_err(|_| denied())?.len(), 3);
    assert_eq!(
        request(
            &app,
            "DELETE",
            &cookie,
            &csrf,
            ORIGIN,
            serde_json::json!({"endpoint": endpoint})
        )
        .await?,
        StatusCode::NO_CONTENT
    );
    sqlx::query(
        "UPDATE pd_journal_push_queue q SET retry_at=clock_timestamp()
         FROM pd_scoped_reminders r WHERE r.id=q.intent_id AND r.account_id=$1 AND NOT q.claimed",
    )
    .bind(owner)
    .execute(pool)
    .await?;
    sender
        .responses
        .lock()
        .map_err(|_| denied())?
        .push_back(StatusCode::CREATED);
    dispatch_due(&reminders, &sender, &|| Ok(true)).await?;
    assert_eq!(sender.capture.0.lock().map_err(|_| denied())?.len(), 3);
    assert_eq!(
        request(
            &app,
            "POST",
            &cookie,
            &csrf,
            ORIGIN,
            bazaar_subscription(endpoint)
        )
        .await?,
        StatusCode::NO_CONTENT
    );
    sqlx::query(
        "INSERT INTO bazaar_listings(id,owner,kind,form,currency,price,accept_offers,state,ends_at)
         VALUES(uuidv7(),$1,'item','auction','coins',100,false,'active',clock_timestamp()+interval '2 minutes')",
    )
    .bind(owner)
    .execute(pool)
    .await?;
    dispatch_due(&reminders, &sender, &|| Ok(true)).await?;
    dispatch_due(&reminders, &sender, &|| Ok(true)).await?;
    assert_eq!(sender.capture.0.lock().map_err(|_| denied())?.len(), 4);

    // A terminal rejection must leave the next job in the same worker tick deliverable.
    let (other, other_cookie, other_csrf) = account(pool, 'e').await?;
    let other_endpoint = "https://fcm.googleapis.com/fcm/send/bazaar-gold";
    assert_eq!(
        request(
            &app,
            "POST",
            &other_cookie,
            &other_csrf,
            ORIGIN,
            bazaar_subscription(other_endpoint)
        )
        .await?,
        StatusCode::NO_CONTENT
    );
    let gold_listings: Vec<Uuid> = sqlx::query_scalar(
        "INSERT INTO bazaar_listings(id,owner,kind,form,currency,price,accept_offers,state,ends_at)
         VALUES(uuidv7(),$1,'item','auction','gold',100,false,'active',clock_timestamp()+interval '3 minutes'),
               (uuidv7(),$2,'character','auction','gold',100,false,'active',clock_timestamp()+interval '4 minutes')
         RETURNING id",
    )
    .bind(owner)
    .bind(other)
    .fetch_all(pool)
    .await?;
    let pair = RejectOne {
        rejected_endpoint: endpoint,
        rejected: tokio::sync::Notify::new(),
        capture: Capture::default(),
    };
    dispatch_due(&reminders, &pair, &|| Ok(true)).await?;
    let sent = pair.capture.0.lock().map_err(|_| denied())?.clone();
    assert_eq!(
        sender.capture.0.lock().map_err(|_| denied())?.len() + sent.len(),
        6
    );
    assert_eq!(sent[0].0, endpoint);
    assert_eq!(sent[1].0, other_endpoint);
    for (expected_endpoint, listing) in [
        (endpoint, gold_listings[0]),
        (other_endpoint, gold_listings[1]),
    ] {
        let (_, reference) = sent
            .iter()
            .find(|(endpoint, _)| endpoint == expected_endpoint)
            .ok_or_else(denied)?;
        let entity: String =
            sqlx::query_scalar("SELECT entity_key FROM pd_scoped_reminders WHERE id=$1")
                .bind(reference)
                .fetch_one(pool)
                .await?;
        assert!(entity.starts_with(&format!("bazaar/{listing}/")));
    }

    sender.capture.0.lock().map_err(|_| denied())?.extend(sent);

    sqlx::query(
        "INSERT INTO bazaar_listings(id,owner,kind,form,currency,price,accept_offers,state,ends_at)
         SELECT uuidv7(),$1,'item','auction','coins',100,false,'active',
                statement_timestamp()+interval '2 minutes'
         FROM generate_series(1,8)",
    )
    .bind(owner)
    .execute(pool)
    .await?;
    let authority_checks = std::sync::atomic::AtomicUsize::new(0);
    assert!(
        dispatch_due(&reminders, &sender, &|| {
            if authority_checks.fetch_add(1, std::sync::atomic::Ordering::Relaxed) >= 2 {
                return Err(denied());
            }
            Ok(true)
        })
        .await
        .is_err()
    );
    assert_eq!(sender.capture.0.lock().map_err(|_| denied())?.len(), 6);
    sender
        .responses
        .lock()
        .map_err(|_| denied())?
        .extend([StatusCode::CREATED; 8]);
    dispatch_due(&reminders, &sender, &|| Ok(true)).await?;
    assert_eq!(sender.capture.0.lock().map_err(|_| denied())?.len(), 14);

    let listing = auction(pool, owner, 2).await?;
    reminders.schedule_bazaar(Channel::WebPush).await?;
    let mut lock = pool.begin().await?;
    sqlx::query("SELECT id FROM accounts WHERE id=$1 FOR NO KEY UPDATE")
        .bind(owner)
        .execute(&mut *lock)
        .await?;
    let expire_during_lock_wait = async {
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                let waiting: bool = sqlx::query_scalar(
                    "SELECT EXISTS(SELECT FROM pg_stat_activity
                     WHERE wait_event_type='Lock' AND query=$1)",
                )
                .bind("SELECT id FROM accounts WHERE id=$1 FOR NO KEY UPDATE")
                .fetch_one(pool)
                .await?;
                if waiting {
                    return Ok::<(), sqlx::Error>(());
                }
                tokio::task::yield_now().await;
            }
        })
        .await??;
        sqlx::query("SELECT pg_sleep_until(ends_at+interval '10 milliseconds') FROM bazaar_listings WHERE id=$1")
            .bind(listing)
            .execute(&mut *lock)
            .await?;
        lock.commit().await?;
        Ok::<(), Box<dyn std::error::Error + Send + Sync>>(())
    };
    let (dispatch, expiry) = tokio::join!(
        dispatch_due(&reminders, &sender, &|| Ok(true)),
        expire_during_lock_wait,
    );
    expiry?;
    dispatch?;
    assert_eq!(sender.capture.0.lock().map_err(|_| denied())?.len(), 14);

    // Exercise scheduling and delivery separately so either filter can fail.
    let coin_character: Uuid = sqlx::query_scalar(
        "INSERT INTO bazaar_listings(id,owner,kind,form,currency,price,accept_offers,state,ends_at)
         VALUES(uuidv7(),$1,'character','auction','coins',100,false,'active',clock_timestamp()+interval '4 minutes')
         RETURNING id",
    ).bind(other).fetch_one(pool).await?;
    assert_eq!(reminders.schedule_bazaar(Channel::WebPush).await?, 1);
    let capture = Capture::default();
    assert_eq!(
        deliver_one(&reminders, Source::Bazaar(&|| Ok(true)), &capture).await?,
        Some(true)
    );
    let sent = capture.0.lock().map_err(|_| denied())?.clone();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].0, other_endpoint);
    let entity: String =
        sqlx::query_scalar("SELECT entity_key FROM pd_scoped_reminders WHERE id=$1")
            .bind(sent[0].1)
            .fetch_one(pool)
            .await?;
    assert!(entity.starts_with(&format!("bazaar/{coin_character}/")));
    Ok(())
}

struct RejectOne<'a> {
    rejected_endpoint: &'a str,
    rejected: tokio::sync::Notify,
    capture: Capture,
}

#[async_trait::async_trait]
impl Transport for RejectOne<'_> {
    async fn send(&self, subscription: &Subscription, reference: Uuid) -> Result<SendOutcome> {
        if subscription.endpoint == self.rejected_endpoint {
            self.capture.send(subscription, reference).await?;
            self.rejected.notify_one();
            Ok(outcome(StatusCode::FORBIDDEN))
        } else {
            tokio::time::timeout(Duration::from_secs(2), self.rejected.notified()).await?;
            self.capture.send(subscription, reference).await
        }
    }
}

const PUSH_RETRY_MIGRATION: i64 = 20261207205000;

#[test]
fn push_migration_advances_deploy_schema_id() -> Result<()> {
    let mut migrations = oteryn_db::MIGRATOR.iter();
    let push = migrations
        .find(|migration| migration.description == "t79 push retries")
        .ok_or_else(denied)?;
    assert_eq!(push.version, PUSH_RETRY_MIGRATION);
    assert!(push.version > 20261207200250);
    Ok(())
}

async fn push_rollback_retains_the_applied_migration(pool: &PgPool) -> Result<()> {
    use sqlx::migrate::{MigrateError, Migrator};
    let plain_revert = Migrator {
        migrations: oteryn_db::MIGRATOR
            .iter()
            .filter(|migration| migration.version != PUSH_RETRY_MIGRATION)
            .cloned()
            .collect::<Vec<_>>()
            .into(),
        locking: false,
        ..Migrator::DEFAULT
    };
    assert!(matches!(
        plain_revert.run(pool).await,
        Err(MigrateError::VersionMissing(PUSH_RETRY_MIGRATION))
    ));
    oteryn_db::migrate(pool).await?;
    Ok(())
}

fn outcome(status: StatusCode) -> SendOutcome {
    provider_outcome(status, &HeaderMap::new(), SystemTime::UNIX_EPOCH)
}

#[test]
fn push_retry_after_and_ambiguous_gateways() {
    let mut headers = HeaderMap::new();
    let now = SystemTime::UNIX_EPOCH + Duration::from_millis(1_500);
    for (header, expected) in [
        ("120", 120),
        ("Thu, 01 Jan 1970 00:02:01 GMT", 120),
        ("Thu, 01 Jan 1970 00:00:01 GMT", 0),
        ("+120", 0),
        ("invalid", 0),
        ("18446744073709551616", u64::MAX),
    ] {
        headers.insert(header::RETRY_AFTER, HeaderValue::from_static(header));
        for status in [
            StatusCode::TOO_MANY_REQUESTS,
            StatusCode::SERVICE_UNAVAILABLE,
        ] {
            assert!(matches!(
                provider_outcome(status, &headers, now),
                SendOutcome::Retryable { retry_after_seconds } if retry_after_seconds == expected
            ));
        }
    }
    for status in [StatusCode::BAD_GATEWAY, StatusCode::GATEWAY_TIMEOUT] {
        assert!(matches!(outcome(status), SendOutcome::Rejected));
    }
}

#[tokio::test]
async fn push_tick_has_burst_capacity_and_continues_after_errors() {
    let attempts = AtomicUsize::new(0);
    let delivered = AtomicUsize::new(0);
    for tick in 0..5 {
        let failures = drain_tick(
            || async {
                let claim = attempts.fetch_add(1, Ordering::SeqCst);
                tokio::task::yield_now().await;
                match claim {
                    0..=2 => Err(denied()),
                    3..=302 => {
                        delivered.fetch_add(1, Ordering::SeqCst);
                        Ok(Some(true))
                    }
                    _ => Ok(None),
                }
            },
            || true,
        )
        .await;
        assert_eq!(failures, if tick == 0 { 3 } else { 0 });
    }
    assert_eq!(delivered.load(Ordering::SeqCst), 300);
}

#[tokio::test]
async fn push_tick_finishes_in_flight_claims_after_admission_closes() {
    let started = AtomicUsize::new(0);
    let completed = AtomicUsize::new(0);
    let failures = drain_tick(
        || async {
            started.fetch_add(1, Ordering::SeqCst);
            tokio::task::yield_now().await;
            completed.fetch_add(1, Ordering::SeqCst);
            Ok(Some(true))
        },
        || started.load(Ordering::SeqCst) < 4,
    )
    .await;
    assert_eq!(failures, 0);
    assert_eq!(started.load(Ordering::SeqCst), 4);
    assert_eq!(completed.load(Ordering::SeqCst), 4);
}

fn bazaar_reminders(pool: &PgPool) -> Reminders {
    Reminders {
        pool: pool.clone(),
        flags: Flags {
            reminders: true,
            web_push: true,
            ..Flags::default()
        },
    }
}

async fn enroll(pool: &PgPool, digit: char) -> Result<(Uuid, Router, String, String, String)> {
    let (owner, cookie, csrf) = account(pool, digit).await?;
    let endpoint = format!("{ENDPOINT}-{digit}");
    let app = browser_router(
        pool.clone(),
        bazaar_reminders(pool).flags,
        ORIGIN,
        Some(PUBLIC_KEY.into()),
    );
    assert_eq!(
        request(
            &app,
            "POST",
            &cookie,
            &csrf,
            ORIGIN,
            bazaar_subscription(&endpoint)
        )
        .await?,
        StatusCode::NO_CONTENT
    );
    Ok((owner, app, cookie, csrf, endpoint))
}

async fn auction(pool: &PgPool, owner: Uuid, seconds: i32) -> Result<Uuid> {
    Ok(sqlx::query_scalar(
        "INSERT INTO bazaar_listings(id,owner,kind,form,currency,price,accept_offers,state,ends_at)
         VALUES(uuidv7(),$1,'item','auction','coins',100,false,'active',
                clock_timestamp()+make_interval(secs=>$2)) RETURNING id",
    )
    .bind(owner)
    .bind(f64::from(seconds))
    .fetch_one(pool)
    .await?)
}

async fn bazaar_push_requires_explicit_consent(pool: &PgPool) -> Result<()> {
    let reminders = bazaar_reminders(pool);
    let (owner, app, cookie, csrf, endpoint) = enroll(pool, 'f').await?;
    let actor = Actor {
        account: owner,
        active: true,
        staff_access: false,
    };
    assert!(
        reminders
            .preference(actor, owner, Kind::Bazaar, Channel::WebPush)
            .await?
    );

    // A subscription from before explicit category enrollment has no preference.
    sqlx::query("DELETE FROM pd_journal_reminder_preferences WHERE account_id=$1")
        .bind(owner)
        .execute(pool)
        .await?;
    auction(pool, owner, 180).await?;
    assert_eq!(reminders.schedule_bazaar(Channel::WebPush).await?, 0);

    for remove_after_queueing in [true, false] {
        assert_eq!(
            request(
                &app,
                "POST",
                &cookie,
                &csrf,
                ORIGIN,
                bazaar_subscription(&endpoint)
            )
            .await?,
            StatusCode::NO_CONTENT
        );
        assert_eq!(reminders.schedule_bazaar(Channel::WebPush).await?, 1);
        if remove_after_queueing {
            sqlx::query("DELETE FROM pd_journal_reminder_preferences WHERE account_id=$1")
                .bind(owner)
                .execute(pool)
                .await?;
        }
        let capture = Capture::default();
        if !remove_after_queueing {
            let authority = EvidenceSource {
                fresh: true.into(),
                consent: true.into(),
            };
            assert!(!deliver_next(&reminders, &authority, &capture).await?);
            assert!(capture.0.lock().map_err(|_| denied())?.is_empty());
        }
        assert_eq!(
            deliver_one(&reminders, Source::Bazaar(&|| Ok(true)), &capture).await?,
            Some(!remove_after_queueing)
        );
        assert_eq!(
            capture.0.lock().map_err(|_| denied())?.len(),
            usize::from(!remove_after_queueing)
        );
        if remove_after_queueing {
            auction(pool, owner, 181).await?;
        }
    }
    assert_eq!(
        request(
            &app,
            "DELETE",
            &cookie,
            &csrf,
            ORIGIN,
            serde_json::json!({"endpoint": endpoint})
        )
        .await?,
        StatusCode::NO_CONTENT
    );
    assert!(
        !reminders
            .preference(actor, owner, Kind::Bazaar, Channel::WebPush)
            .await?
    );
    Ok(())
}

async fn bazaar_push_rechecks_authority(pool: &PgPool) -> Result<()> {
    let reminders = bazaar_reminders(pool);
    let (owner, ..) = enroll(pool, '1').await?;
    auction(pool, owner, 150).await?;
    let capture = Capture::default();
    dispatch_due(&reminders, &capture, &|| Ok(false)).await?;
    // With the fence stale, scheduling never created a claim.
    assert_eq!(reminders.schedule_bazaar(Channel::WebPush).await?, 1);
    let checks = AtomicUsize::new(0);
    let source = Source::Bazaar(&|| Ok(checks.fetch_add(1, Ordering::SeqCst) == 0));
    assert_eq!(deliver_one(&reminders, source, &capture).await?, None);
    assert!(capture.0.lock().map_err(|_| denied())?.is_empty());
    assert_eq!(
        deliver_one(&reminders, Source::Bazaar(&|| Ok(true)), &capture).await?,
        Some(true)
    );
    Ok(())
}

async fn wait_for_claim_lock(pool: &PgPool, blocker: i32) -> Result<()> {
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let waiting: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM pg_stat_activity
                                WHERE datname=current_database() AND $1=ANY(pg_blocking_pids(pid)))",
            ).bind(blocker).fetch_one(pool).await?;
            if waiting {
                break Ok::<_, Box<dyn std::error::Error + Send + Sync>>(());
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }).await??;
    Ok(())
}

async fn bazaar_push_checks_deadline_after_account_lock(pool: &PgPool) -> Result<()> {
    let reminders = bazaar_reminders(pool);
    let (owner, ..) = enroll(pool, '2').await?;
    let mut blocker_tx = pool.begin().await?;
    let blocker: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *blocker_tx)
        .await?;
    sqlx::query("SELECT id FROM accounts WHERE id=$1 FOR SHARE")
        .bind(owner)
        .execute(&mut *blocker_tx)
        .await?;
    auction(pool, owner, 2).await?;
    assert_eq!(reminders.schedule_bazaar(Channel::WebPush).await?, 1);
    let capture = Capture::default();
    let release = async {
        wait_for_claim_lock(pool, blocker).await?;
        sqlx::query("SELECT pg_sleep_until(max(ends_at)+interval '10 milliseconds') FROM bazaar_listings WHERE owner=$1")
            .bind(owner).execute(&mut *blocker_tx).await?;
        blocker_tx.commit().await?;
        Ok::<_, Box<dyn std::error::Error + Send + Sync>>(())
    };
    let ((), sent) = tokio::try_join!(
        release,
        deliver_one(&reminders, Source::Bazaar(&|| Ok(true)), &capture)
    )?;
    assert_eq!(sent, Some(false));
    assert!(capture.0.lock().map_err(|_| denied())?.is_empty());
    Ok(())
}

async fn bazaar_push_matches_trade_lock_order(pool: &PgPool) -> Result<()> {
    let (owner, ..) = enroll(pool, '8').await?;
    let listing = auction(pool, owner, 180).await?;
    let reminders = bazaar_reminders(pool);
    assert_eq!(reminders.schedule_bazaar(Channel::WebPush).await?, 1);

    let mut trade = pool.begin().await?;
    let blocker: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *trade)
        .await?;
    oteryn_bazaar::moderation::lock_listing_policy(&mut trade).await?;
    sqlx::query("SELECT id FROM bazaar_listings WHERE id=$1 FOR UPDATE")
        .bind(listing)
        .execute(&mut *trade)
        .await?;
    let complete_trade = async {
        wait_for_claim_lock(pool, blocker).await?;
        // Bid/cancel lock the listing first, then the parties FOR SHARE.
        // NOWAIT turns the inverted lock order into an immediate failure.
        sqlx::query("SELECT id FROM accounts WHERE id=$1 FOR SHARE NOWAIT")
            .bind(owner)
            .execute(&mut *trade)
            .await?;
        trade.commit().await?;
        Ok::<_, Box<dyn std::error::Error + Send + Sync>>(())
    };
    let capture = Capture::default();
    let ((), sent) = tokio::try_join!(
        complete_trade,
        deliver_one(&reminders, Source::Bazaar(&|| Ok(true)), &capture),
    )?;
    assert_eq!(sent, Some(true));
    assert_eq!(capture.0.lock().map_err(|_| denied())?.len(), 1);
    Ok(())
}

async fn push_claim_follows_account_disposal_order(pool: &PgPool) -> Result<()> {
    let (owner, ..) = enroll(pool, '9').await?;
    auction(pool, owner, 180).await?;
    let reminders = bazaar_reminders(pool);
    assert_eq!(reminders.schedule_bazaar(Channel::WebPush).await?, 1);

    let mut disposal = pool.begin().await?;
    let blocker: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *disposal)
        .await?;
    sqlx::query("SELECT id FROM accounts WHERE id=$1 FOR UPDATE")
        .bind(owner)
        .execute(&mut *disposal)
        .await?;
    let complete_disposal = async {
        wait_for_claim_lock(pool, blocker).await?;
        sqlx::query(
            "SELECT q.intent_id FROM pd_journal_push_queue q JOIN pd_scoped_reminders r ON r.id=q.intent_id
             WHERE r.account_id=$1 FOR UPDATE OF q NOWAIT",
        )
        .bind(owner)
        .execute(&mut *disposal)
        .await?;
        disposal.commit().await?;
        Ok::<_, Box<dyn std::error::Error + Send + Sync>>(())
    };
    let capture = Capture::default();
    let ((), sent) = tokio::try_join!(
        complete_disposal,
        deliver_one(&reminders, Source::Bazaar(&|| Ok(true)), &capture),
    )?;
    assert_eq!(sent, Some(true));
    assert_eq!(capture.0.lock().map_err(|_| denied())?.len(), 1);
    Ok(())
}

async fn bazaar_email_claim_follows_account_disposal_order(pool: &PgPool) -> Result<()> {
    let (owner, ..) = account(pool, '0').await?;
    auction(pool, owner, 180).await?;
    let mut reminders = bazaar_reminders(pool);
    reminders.flags.email = true;
    reminders
        .set_preference(
            Actor {
                account: owner,
                active: true,
                staff_access: false,
            },
            owner,
            Kind::Bazaar,
            Channel::Email,
            true,
        )
        .await?;
    assert_eq!(reminders.schedule_bazaar_reminders().await?, 1);
    let jobs = oteryn_db::outbox::claim(pool, 1, 60).await?;
    assert_eq!(jobs.len(), 1);

    let mut disposal = pool.begin().await?;
    let blocker: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *disposal)
        .await?;
    sqlx::query("SELECT id FROM accounts WHERE id=$1 FOR UPDATE")
        .bind(owner)
        .execute(&mut *disposal)
        .await?;
    let complete_disposal = async {
        wait_for_claim_lock(pool, blocker).await?;
        sqlx::query("SELECT id FROM pd_scoped_reminders WHERE account_id=$1 FOR UPDATE NOWAIT")
            .bind(owner)
            .execute(&mut *disposal)
            .await?;
        disposal.commit().await?;
        Ok::<_, Box<dyn std::error::Error + Send + Sync>>(())
    };
    let capture = oteryn_notify::CaptureSender::default();
    let ((), sent) = tokio::try_join!(
        complete_disposal,
        reminders.dispatch_bazaar_reminder(&jobs[0], &capture),
    )?;
    assert!(sent);
    assert_eq!(capture.emails.lock().map_err(|_| denied())?.len(), 1);
    assert!(oteryn_db::outbox::finish(pool, &jobs[0], None, false).await?);
    Ok(())
}

async fn bazaar_push_enrollment_during_schedule(pool: &PgPool) -> Result<()> {
    let (owner, cookie, csrf) = account(pool, 'c').await?;
    auction(pool, owner, 180).await?;
    let reminders = bazaar_reminders(pool);
    let app = browser_router(
        pool.clone(),
        reminders.flags,
        ORIGIN,
        Some(PUBLIC_KEY.into()),
    );

    // The pass starts against the old state. Its candidate statement runs
    // after a separate browser transaction has committed enrollment.
    let mut pass = pool.begin().await?;
    oteryn_db::mutation_budget(&mut pass).await?;
    let started: time::OffsetDateTime = sqlx::query_scalar("SELECT transaction_timestamp()")
        .fetch_one(&mut *pass)
        .await?;
    assert_eq!(
        request(
            &app,
            "POST",
            &cookie,
            &csrf,
            ORIGIN,
            bazaar_subscription(&format!("{ENDPOINT}-race"))
        )
        .await?,
        StatusCode::NO_CONTENT,
    );
    let consented: time::OffsetDateTime = sqlx::query_scalar(
        "SELECT updated_at FROM pd_journal_reminder_preferences WHERE account_id=$1",
    )
    .bind(owner)
    .fetch_one(pool)
    .await?;
    assert!(consented > started);
    assert_eq!(
        Reminders::schedule_bazaar_in(&mut pass, Channel::WebPush).await?,
        1
    );
    pass.commit().await?;
    assert_eq!(reminders.schedule_bazaar(Channel::WebPush).await?, 0);

    let capture = Capture::default();
    assert_eq!(
        deliver_one(&reminders, Source::Bazaar(&|| Ok(true)), &capture).await?,
        Some(true)
    );
    assert_eq!(capture.0.lock().map_err(|_| denied())?.len(), 1);
    Ok(())
}

async fn bazaar_push_waits_for_restriction(pool: &PgPool) -> Result<()> {
    let reminders = bazaar_reminders(pool);
    let (owner, ..) = enroll(pool, '3').await?;
    auction(pool, owner, 180).await?;
    assert_eq!(reminders.schedule_bazaar(Channel::WebPush).await?, 1);
    let mut staff = pool.begin().await?;
    let blocker: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *staff)
        .await?;
    sqlx::query("SELECT pg_advisory_xact_lock(64002)")
        .execute(&mut *staff)
        .await?;
    let capture = Capture::default();
    let restrict = async {
        wait_for_claim_lock(pool, blocker).await?;
        sqlx::query(
            "INSERT INTO bazaar_item_restrictions
                (id,world_id,family,production_key,revision_ref,minimum_value,denied,actor,reason)
             VALUES(uuidv7(),uuidv7(),'item','fixture','fixture',1,true,$1,'test restriction')",
        )
        .bind(owner)
        .execute(&mut *staff)
        .await?;
        staff.commit().await?;
        Ok::<_, Box<dyn std::error::Error + Send + Sync>>(())
    };
    let ((), sent) = tokio::try_join!(
        restrict,
        deliver_one(&reminders, Source::Bazaar(&|| Ok(true)), &capture)
    )?;
    assert_eq!(sent, Some(false));
    assert!(capture.0.lock().map_err(|_| denied())?.is_empty());
    Ok(())
}

struct FailingHandoffs {
    error: String,
    retry: String,
    expire: String,
    capture: Capture,
}

#[async_trait::async_trait]
impl Transport for FailingHandoffs {
    async fn send(&self, subscription: &Subscription, reference: Uuid) -> Result<SendOutcome> {
        self.capture.send(subscription, reference).await?;
        match &subscription.endpoint {
            endpoint if endpoint == &self.error => Err(denied()),
            endpoint if endpoint == &self.retry => Ok(outcome(StatusCode::SERVICE_UNAVAILABLE)),
            endpoint if endpoint == &self.expire => Ok(SendOutcome::Expired),
            _ => Ok(SendOutcome::Sent),
        }
    }
}

async fn push_batch_survives_post_claim_failures(pool: &PgPool) -> Result<()> {
    let reminders = bazaar_reminders(pool);
    let (error, _, _, _, error_endpoint) = enroll(pool, '4').await?;
    let (retry, _, _, _, retry_endpoint) = enroll(pool, '5').await?;
    let (expire, _, _, _, expire_endpoint) = enroll(pool, '6').await?;
    let (unrelated, ..) = enroll(pool, '7').await?;
    for (owner, seconds) in [(error, 100), (retry, 120), (expire, 150), (unrelated, 180)] {
        auction(pool, owner, seconds).await?;
    }
    // Inject errors specifically in post-claim updates. The initial claim
    // updates and the remaining independent provider handoffs stay available.
    sqlx::raw_sql(
        "CREATE FUNCTION refuse_push_update() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN RAISE EXCEPTION 'fixture post-claim error'; END $$;
         CREATE TRIGGER refuse_push_retry BEFORE UPDATE ON pd_journal_push_queue
             FOR EACH ROW WHEN (OLD.claimed AND NOT NEW.claimed) EXECUTE FUNCTION refuse_push_update();
         CREATE TRIGGER refuse_push_expiry BEFORE DELETE ON pd_journal_push_subscriptions
             FOR EACH ROW EXECUTE FUNCTION refuse_push_update();",
    )
    .execute(pool)
    .await?;
    let sender = FailingHandoffs {
        error: error_endpoint,
        retry: retry_endpoint,
        expire: expire_endpoint,
        capture: Capture::default(),
    };
    dispatch_due(&reminders, &sender, &|| Ok(true)).await?;
    assert_eq!(sender.capture.0.lock().map_err(|_| denied())?.len(), 4);
    dispatch_due(&reminders, &sender, &|| Ok(true)).await?;
    assert_eq!(sender.capture.0.lock().map_err(|_| denied())?.len(), 4);
    let terminal: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM pd_journal_push_queue q JOIN pd_scoped_reminders r ON r.id=q.intent_id
         WHERE r.account_id=ANY($1) AND q.attempts=1 AND q.claimed",
    ).bind(&[error, retry, expire, unrelated][..]).fetch_one(pool).await?;
    assert_eq!(terminal, 4);
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn push_tick_drains_same_deadline_burst_with_slow_provider() {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(300);
    let next = AtomicUsize::new(0);
    let completed = AtomicUsize::new(0);
    // Model a single deployed worker with a full 30-second batch cycle.
    while tokio::time::Instant::now() < deadline {
        let tick = tokio::time::Instant::now();
        let failures = drain_tick(
            || async {
                if next.fetch_add(1, Ordering::Relaxed) >= 300 {
                    return Ok(None);
                }
                tokio::time::sleep(Duration::from_millis(4800)).await;
                if tokio::time::Instant::now() < deadline {
                    completed.fetch_add(1, Ordering::Relaxed);
                }
                Ok(Some(true))
            },
            || tokio::time::Instant::now() < tick + CLAIM_WINDOW,
        )
        .await;
        assert_eq!(failures, 0);
        tokio::time::sleep_until(tick + Duration::from_secs(30)).await;
    }
    assert_eq!(completed.load(Ordering::Relaxed), 300);
}
