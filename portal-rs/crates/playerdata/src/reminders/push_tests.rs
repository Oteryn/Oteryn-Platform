use super::*;
use crate::dashboard::{Actor, Result};
use crate::reminders::{Evidence, Kind, Reminders};
use axum::{body::Body, http::Request};
use sha2::{Digest, Sha256};
use std::sync::{
    Mutex,
    atomic::{AtomicBool, Ordering},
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
    sqlx::query("INSERT INTO web_sessions(id_hash,account_id,idle_expires_at,absolute_expires_at,user_agent_summary,csrf_token)
                 VALUES($1,$2,now()+interval '1 hour',now()+interval '1 hour','test',$3)")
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
        exercise(&pool).await?;
        bazaar_push_worker(&pool).await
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
        provider_outcome(StatusCode::FORBIDDEN)?,
        SendOutcome::Rejected
    ));
    Ok(())
}

#[test]
fn push_retry_policy() -> Result<()> {
    for status in [StatusCode::NOT_FOUND, StatusCode::GONE] {
        assert!(matches!(provider_outcome(status)?, SendOutcome::Expired));
    }
    for status in [
        StatusCode::INTERNAL_SERVER_ERROR,
        StatusCode::SERVICE_UNAVAILABLE,
    ] {
        assert!(matches!(provider_outcome(status)?, SendOutcome::Retryable));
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
        let status = self
            .responses
            .lock()
            .map_err(|_| denied())?
            .pop_front()
            .ok_or_else(denied)?;
        self.capture.send(subscription, reference).await?;
        provider_outcome(status)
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
    dispatch_due(&reminders, &sender, &|| Ok(())).await?;
    assert!(sender.capture.0.lock().map_err(|_| denied())?.is_empty());

    let mut consent = subscription(endpoint);
    consent["bazaar"] = true.into();
    assert_eq!(
        request(&app, "POST", &cookie, &csrf, ORIGIN, consent).await?,
        StatusCode::NO_CONTENT
    );
    dispatch_due(&reminders, &sender, &|| Ok(())).await?;
    let (reference, delayed): (Uuid, bool) = sqlx::query_as(
        "SELECT q.intent_id, q.retry_at>clock_timestamp()+interval '20 seconds'
         FROM pd_journal_push_queue q JOIN pd_scoped_reminders r ON r.id=q.intent_id
         WHERE r.account_id=$1 AND q.attempts=1 AND NOT q.claimed",
    )
    .bind(owner)
    .fetch_one(pool)
    .await?;
    assert!(delayed);
    dispatch_due(&reminders, &sender, &|| Ok(())).await?;
    assert_eq!(
        *sender.capture.0.lock().map_err(|_| denied())?,
        [(endpoint.into(), reference)]
    );
    sqlx::query("UPDATE pd_journal_push_queue SET retry_at=clock_timestamp() WHERE intent_id=$1")
        .bind(reference)
        .execute(pool)
        .await?;
    dispatch_due(&reminders, &sender, &|| Ok(())).await?;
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
        request(&app, "POST", &cookie, &csrf, ORIGIN, subscription(endpoint)).await?,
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
        .push_back(StatusCode::BAD_GATEWAY);
    dispatch_due(&reminders, &sender, &|| Ok(())).await?;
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
    dispatch_due(&reminders, &sender, &|| Ok(())).await?;
    assert_eq!(sender.capture.0.lock().map_err(|_| denied())?.len(), 3);
    assert_eq!(
        request(&app, "POST", &cookie, &csrf, ORIGIN, subscription(endpoint)).await?,
        StatusCode::NO_CONTENT
    );
    sqlx::query(
        "INSERT INTO bazaar_listings(id,owner,kind,form,currency,price,accept_offers,state,ends_at)
         VALUES(uuidv7(),$1,'item','auction','coins',100,false,'active',clock_timestamp()+interval '2 minutes')",
    )
    .bind(owner)
    .execute(pool)
    .await?;
    dispatch_due(&reminders, &sender, &|| Ok(())).await?;
    dispatch_due(&reminders, &sender, &|| Ok(())).await?;
    assert_eq!(sender.capture.0.lock().map_err(|_| denied())?.len(), 4);

    // A terminal rejection must leave the next job in the same worker tick deliverable.
    let (other, other_cookie, other_csrf) = account(pool, 'e').await?;
    let other_endpoint = "https://fcm.googleapis.com/fcm/send/bazaar-gold";
    assert_eq!(
        request(&app, "POST", &other_cookie, &other_csrf, ORIGIN, {
            let mut consent = subscription(other_endpoint);
            consent["bazaar"] = true.into();
            consent
        })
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
    sender
        .responses
        .lock()
        .map_err(|_| denied())?
        .extend([StatusCode::FORBIDDEN, StatusCode::CREATED]);
    dispatch_due(&reminders, &sender, &|| Ok(())).await?;
    let sent = sender.capture.0.lock().map_err(|_| denied())?.clone();
    assert_eq!(sent.len(), 6);
    for (expected_endpoint, listing) in [
        (endpoint, gold_listings[0]),
        (other_endpoint, gold_listings[1]),
    ] {
        let (_, reference) = sent[4..]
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
            Ok(())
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
    dispatch_due(&reminders, &sender, &|| Ok(())).await?;
    assert_eq!(sender.capture.0.lock().map_err(|_| denied())?.len(), 14);

    let listing: Uuid = sqlx::query_scalar(
        "INSERT INTO bazaar_listings(id,owner,kind,form,currency,price,accept_offers,state,ends_at)
         VALUES(uuidv7(),$1,'item','auction','coins',100,false,'active',clock_timestamp()+interval '2 minutes')
         RETURNING id",
    )
    .bind(owner)
    .fetch_one(pool)
    .await?;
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
        sqlx::query("UPDATE bazaar_listings SET ends_at=clock_timestamp() WHERE id=$1")
            .bind(listing)
            .execute(pool)
            .await?;
        lock.commit().await?;
        Ok::<(), Box<dyn std::error::Error + Send + Sync>>(())
    };
    let (dispatch, expiry) = tokio::join!(
        dispatch_due(&reminders, &sender, &|| Ok(())),
        expire_during_lock_wait,
    );
    expiry?;
    dispatch?;
    assert_eq!(sender.capture.0.lock().map_err(|_| denied())?.len(), 14);

    Ok(())
}
