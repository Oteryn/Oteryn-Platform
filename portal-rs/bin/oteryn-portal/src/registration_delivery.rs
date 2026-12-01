//! Delivery of registration verification jobs through the existing outbox worker.
//! Delivery is at least once: a crash after SMTP acceptance and before outbox acknowledgement can resend the message.
use crate::worker::{Handler, HandlerFuture, Registry};
use lettre::{AsyncSmtpTransport, AsyncTransport, Message, Tokio1Executor};
use oteryn_admin::rbac::staff::{self, InvitationKey};
use oteryn_identity::verify::token_hash;
use sqlx::PgPool;
use std::sync::Arc;

struct Mailer {
    pool: PgPool,
    smtp: AsyncSmtpTransport<Tokio1Executor>,
    from: lettre::message::Mailbox,
    origin: String,
}
impl std::fmt::Debug for Mailer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("RegistrationMailer([redacted])")
    }
}
/// Mail settings whose presence means delivery is expected. With none of them
/// registration delivery is off: serve refuses registration and the worker
/// keeps queued verification jobs as a disabled consumer. Any partial set is a
/// configuration error that refuses startup.
const MAIL_SETTINGS: [&str; 7] = [
    "OTERYN_SMTP_HOST",
    "OTERYN_SMTP_PORT",
    "OTERYN_SMTP_TLS_MODE",
    "OTERYN_SMTP_USERNAME",
    "OTERYN_SMTP_PASSWORD",
    "OTERYN_SMTP_FROM",
    "OTERYN_MAIL_FROM",
];
fn mail_configured() -> bool {
    MAIL_SETTINGS
        .iter()
        .any(|name| std::env::var_os(name).is_some())
}
pub fn register(registry: &mut Registry, pool: PgPool) -> Result<(), Box<dyn std::error::Error>> {
    if !mail_configured() {
        return Ok(());
    }
    let host =
        std::env::var("OTERYN_SMTP_HOST").map_err(|_| "registration SMTP host is required")?;
    let origin = std::env::var("OTERYN_PUBLIC_ORIGIN")?;
    let uri: axum::http::Uri = origin.parse()?;
    if uri.scheme_str() != Some("https")
        || uri.authority().is_none()
        || uri.path() != "/"
        || uri.query().is_some()
    {
        return Err("registration mail origin must be an HTTPS origin".into());
    }
    let smtp = oteryn_notify::smtp::transport(
        &host,
        std::env::var("OTERYN_SMTP_USERNAME")?,
        std::env::var("OTERYN_SMTP_PASSWORD")?,
    )
    .map_err(|_| "SMTP configuration invalid")?;
    let mailer = Arc::new(Mailer {
        pool,
        smtp,
        from: std::env::var("OTERYN_MAIL_FROM")?.parse()?,
        origin: origin.trim_end_matches('/').into(),
    });
    registry.register("email.verify", mailer.clone())?;
    if oteryn_admin::web::PanelConfig::configured()?.admin_panel
        && InvitationKey::configured().is_some()
    {
        registry.register(staff::MAIL_JOB, mailer.clone())?;
    }
    registry.register("email.account_exists", mailer)?;
    Ok(())
}
#[derive(serde::Deserialize)]
struct Payload {
    account_id: uuid::Uuid,
    locale: String,
    token: String,
}
#[derive(serde::Deserialize)]
struct ExistingPayload {
    account_id: uuid::Uuid,
    locale: String,
    email: Option<String>,
}
#[derive(serde::Deserialize)]
struct InvitationPayload {
    invitation: uuid::Uuid,
}

impl Mailer {
    async fn prepare_invitation(
        &self,
        payload: InvitationPayload,
    ) -> Result<Option<Message>, String> {
        let key = InvitationKey::configured().ok_or("invitation mail configuration unavailable")?;
        let mail = staff::mail(&self.pool, &key, payload.invitation, &self.origin)
            .await
            .map_err(|_| "invitation delivery unavailable")?;
        mail.map(|mail| {
            Message::builder()
                .from(self.from.clone())
                .to(mail
                    .recipient
                    .parse()
                    .map_err(|_| "invalid invitation recipient")?)
                .subject(mail.subject)
                .body(mail.body)
                .map_err(|_| "invitation message unavailable".into())
        })
        .transpose()
    }
    async fn prepare_existing(&self, payload: &ExistingPayload) -> Result<Option<Message>, String> {
        // Primary email changes permanently advance the hold from its initial -infinity.
        // A legacy payload has no address to match once that has happened.
        let account: Option<(String, String)> = sqlx::query_as(
            "SELECT email,locale FROM accounts WHERE id=$1 AND (lower(email)=$2 OR ($2::text IS NULL AND email_change_blocked_until='-infinity')) AND status IN ('active','pending_verification','suspended')"
        ).bind(payload.account_id).bind(&payload.email).fetch_optional(&self.pool).await
            .map_err(|_| "account-exists delivery unavailable")?;
        let Some((email, locale)) = account else {
            return Ok(None);
        };
        if !matches!(payload.locale.as_str(), "en" | "pl")
            || !matches!(locale.as_str(), "en" | "pl")
        {
            return Err("invalid account-exists locale".into());
        }
        let (subject, body) = if locale == "pl" {
            (
                "Konto już istnieje",
                "Ten adres e-mail jest już powiązany z kontem. Jeśli to Ty próbujesz się zarejestrować, zaloguj się lub odzyskaj hasło.",
            )
        } else {
            (
                "Account already exists",
                "This email address already belongs to an account. If you tried to register, sign in or reset your password.",
            )
        };
        Message::builder()
            .from(self.from.clone())
            .to(email
                .parse()
                .map_err(|_| "invalid account-exists recipient")?)
            .subject(subject)
            .body(format!("{body}\n\n{}/{locale}/login", self.origin))
            .map(Some)
            .map_err(|_| "account-exists message unavailable".into())
    }
    async fn prepare(&self, payload: &Payload) -> Result<Option<Message>, String> {
        if payload.token.len() != 64 || !payload.token.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err("invalid verification payload".into());
        }
        // Recheck the exact account/token pair at delivery time. Replaced, used and
        // expired links must not be mailed; locale comes from the owning account.
        let account: Option<(String, String)> = sqlx::query_as(
            "SELECT a.email,a.locale FROM accounts a JOIN account_email_tokens t ON t.account_id=a.id WHERE a.id=$1 AND a.status='pending_verification' AND a.email_verified_at IS NULL AND t.purpose='verify_email' AND t.token_hash=$2 AND t.used_at IS NULL AND t.expires_at>clock_timestamp()",
        )
        .bind(payload.account_id)
        .bind(token_hash(&payload.token))
        .fetch_optional(&self.pool)
        .await
        .map_err(|_| "verification delivery unavailable")?;
        let Some((email, locale)) = account else {
            return Ok(None);
        };
        if locale != payload.locale || !matches!(locale.as_str(), "en" | "pl") {
            return Err("invalid verification locale".into());
        }
        let (subject, introduction) = if locale == "pl" {
            ("Potwierdź adres e-mail", "Potwierdź swój adres e-mail:")
        } else {
            ("Verify your email address", "Verify your email address:")
        };
        Message::builder()
            .from(self.from.clone())
            .to(email
                .parse()
                .map_err(|_| "invalid verification recipient")?)
            .subject(subject)
            .body(format!(
                "{introduction}\n\n{}/{locale}/verify-email?token={}",
                self.origin, payload.token
            ))
            .map(Some)
            .map_err(|_| "verification message unavailable".into())
    }
}
impl Handler for Mailer {
    fn run<'a>(&'a self, job: &'a oteryn_db::outbox::Job) -> HandlerFuture<'a> {
        Box::pin(async move {
            let message = if job.kind == "email.account_exists" {
                let payload = serde_json::from_str(&job.payload)
                    .map_err(|_| "invalid account-exists payload")?;
                self.prepare_existing(&payload).await?
            } else if job.kind == staff::MAIL_JOB {
                let payload =
                    serde_json::from_str(&job.payload).map_err(|_| "invalid invitation payload")?;
                self.prepare_invitation(payload).await?
            } else {
                let payload = serde_json::from_str(&job.payload)
                    .map_err(|_| "invalid verification payload")?;
                self.prepare(&payload).await?
            };
            let Some(message) = message else {
                return Ok(());
            };
            self.smtp
                .send(message)
                .await
                .map(|_| ())
                .map_err(|_| "outbox mail delivery failed".into())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::reset_http::tests::db;

    #[tokio::test]
    async fn unavailable_delivery_blocks_resend_aliases() -> Result<(), Box<dyn std::error::Error>>
    {
        use axum::{
            Router,
            body::Body,
            http::{Request, StatusCode},
        };
        use tower::ServiceExt;

        let app =
            admission_with_readiness(Router::new().fallback(|| async { StatusCode::OK }), false);
        for path in [
            "/verify-email/resend",
            "/en/verify-email/resend",
            "/pl/verify-email/resend",
        ] {
            let response = app
                .clone()
                .oneshot(Request::post(path).body(Body::empty())?)
                .await?;
            assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE, "{path}");
        }
        Ok(())
    }

    #[tokio::test]
    async fn verification_delivery_checks_token_owner_freshness_and_locale()
    -> Result<(), Box<dyn std::error::Error>> {
        let Some(db) = db::Database::open().await? else {
            return Ok(());
        };
        let id: uuid::Uuid = sqlx::query_scalar("INSERT INTO accounts(email,password_hash,locale,status) VALUES ('verify@example.test','unused','pl','pending_verification') RETURNING id")
            .fetch_one(&db.pool).await?;
        let mut tx = db.pool.begin().await?;
        oteryn_identity::verify::issue(&mut tx, id, "pl").await?;
        tx.commit().await?;
        let payload: String =
            sqlx::query_scalar("SELECT payload::text FROM outbox WHERE kind='email.verify'")
                .fetch_one(&db.pool)
                .await?;
        let mut payload: Payload = serde_json::from_str(&payload)?;
        let mailer = Mailer {
            pool: db.pool.clone(),
            smtp: AsyncSmtpTransport::<Tokio1Executor>::builder_dangerous("127.0.0.1").build(),
            from: "portal@example.test".parse()?,
            origin: "https://portal.example.test".into(),
        };
        let raw = String::from_utf8(
            mailer
                .prepare(&payload)
                .await?
                .ok_or("missing mail")?
                .formatted(),
        )?
        .replace("=\r\n", "")
        .replace("=3D", "=");
        assert!(raw.contains(&format!("/pl/verify-email?token={}", payload.token)));
        payload.locale = "en".into();
        assert!(mailer.prepare(&payload).await.is_err());
        payload.locale = "pl".into();
        payload.account_id = uuid::Uuid::now_v7();
        assert!(mailer.prepare(&payload).await?.is_none());
        payload.account_id = id;
        sqlx::query("UPDATE account_email_tokens SET expires_at=now()-interval '1 second'")
            .execute(&db.pool)
            .await?;
        assert!(mailer.prepare(&payload).await?.is_none());
        sqlx::query(
            "UPDATE account_email_tokens SET expires_at=now()+interval '1 hour',used_at=now()",
        )
        .execute(&db.pool)
        .await?;
        assert!(mailer.prepare(&payload).await?.is_none());
        payload.token = "invalid".into();
        assert!(mailer.prepare(&payload).await.is_err());
        db.close().await
    }
}

#[cfg(test)]
mod account_exists_tests {
    use super::*;

    #[tokio::test]
    async fn account_exists_claim_drops_disposed_recipient()
    -> Result<(), Box<dyn std::error::Error>> {
        let db = crate::reset_http::tests::db::Database::open()
            .await?
            .ok_or("PORTAL_TEST_DATABASE_URL required")?;
        let disposed = uuid::Uuid::now_v7();
        let closed = uuid::Uuid::now_v7();
        sqlx::query(
            "INSERT INTO accounts(id,email,password_hash,locale,status)
             VALUES ($1,'terminated+' || $1::uuid::text,'!closed','en','closed'),
                    ($2,'terminated+' || $2::uuid::text,'!closed','en','closed')",
        )
        .bind(disposed)
        .bind(closed)
        .execute(&db.pool)
        .await?;
        let closure: uuid::Uuid = sqlx::query_scalar(
            "INSERT INTO account_terminations(account_id,created_at,scheduled_for,finalized_at)
             VALUES ($1,now()-interval '32 days',now()-interval '31 days',now()-interval '31 days')
             RETURNING id",
        )
        .bind(disposed)
        .fetch_one(&db.pool)
        .await?;
        assert!(
            sqlx::query_scalar::<_, bool>("SELECT platform_dispose_account($1)")
                .bind(closure)
                .fetch_one(&db.pool)
                .await?
        );
        // Simulate a leftover job from before the disposal sweep covered it.
        for (owner, address) in [
            (disposed, "disposed@example.test"),
            (closed, "closed@example.test"),
        ] {
            sqlx::query(
                "INSERT INTO outbox(kind,payload,idempotency_key)
                 VALUES ('email.account_exists',
                         jsonb_build_object('account_id',$1::uuid,'locale','en','email',$2::text),
                         $1::uuid::text)",
            )
            .bind(owner)
            .bind(address)
            .execute(&db.pool)
            .await?;
        }
        let mailer = Mailer {
            pool: db.pool.clone(),
            smtp: AsyncSmtpTransport::<Tokio1Executor>::builder_dangerous("127.0.0.1").build(),
            from: "portal@example.test".parse()?,
            origin: "https://portal.example.test".into(),
        };
        let mut registry = Registry::default();
        registry.register("email.account_exists", Arc::new(mailer))?;
        assert_eq!(registry.batch(&db.pool).await?, 2);
        let retained: Vec<(String, String, String)> = sqlx::query_as(
            "SELECT payload->>'account_id',payload->>'email',state FROM outbox
             WHERE kind='email.account_exists' ORDER BY payload->>'email'",
        )
        .fetch_all(&db.pool)
        .await?;
        assert_eq!(
            retained,
            [(
                closed.to_string(),
                "closed@example.test".into(),
                "done".into()
            )]
        );
        db.close().await
    }

    #[tokio::test]
    async fn account_exists_delivery_revalidates_current_address_and_account_state()
    -> Result<(), Box<dyn std::error::Error>> {
        let started = std::time::Instant::now();
        let db = crate::reset_http::tests::db::Database::open()
            .await?
            .ok_or("PORTAL_TEST_DATABASE_URL required")?;
        let id: uuid::Uuid = sqlx::query_scalar("INSERT INTO accounts(email,password_hash,locale,status,email_verified_at) VALUES('existing@example.test','unused','en','active',now()) RETURNING id")
            .fetch_one(&db.pool).await?;
        let mailer = Mailer {
            pool: db.pool.clone(),
            smtp: AsyncSmtpTransport::<Tokio1Executor>::builder_dangerous("127.0.0.1").build(),
            from: "portal@example.test".parse()?,
            origin: "https://portal.example.test".into(),
        };
        let payload = ExistingPayload {
            account_id: id,
            locale: "en".into(),
            email: Some("existing@example.test".into()),
        };
        assert!(mailer.prepare_existing(&payload).await?.is_some());
        // Pending jobs created by the reviewed base carry only account ID/locale.
        let legacy: ExistingPayload =
            serde_json::from_value(serde_json::json!({"account_id": id, "locale": "en"}))?;
        assert!(mailer.prepare_existing(&legacy).await?.is_some());
        sqlx::query("UPDATE accounts SET email='changed@example.test',email_change_blocked_until=now()-interval '1 day' WHERE id=$1")
            .bind(id)
            .execute(&db.pool)
            .await?;
        assert!(mailer.prepare_existing(&payload).await?.is_none());
        assert!(
            mailer.prepare_existing(&legacy).await?.is_none(),
            "legacy notice targets replacement address"
        );
        sqlx::query(
            "UPDATE accounts SET email='existing@example.test',status='closed' WHERE id=$1",
        )
        .bind(id)
        .execute(&db.pool)
        .await?;
        assert!(mailer.prepare_existing(&payload).await?.is_none());
        assert!(mailer.prepare_existing(&legacy).await?.is_none());
        db.close().await?;
        eprintln!(
            "PG account_exists_delivery_revalidates_current_address_and_account_state {:.3}s",
            started.elapsed().as_secs_f64()
        );
        Ok(())
    }
}

/// Freeze delivery readiness at startup, before registration body/session work.
/// Serve and worker use the identical validated configuration.
pub fn admission(app: axum::Router, pool: PgPool) -> axum::Router {
    let ready = mail_configured() && register(&mut Registry::default(), pool).is_ok();
    admission_with_readiness(app, ready)
}
fn admission_with_readiness(app: axum::Router, ready: bool) -> axum::Router {
    app.layer(axum::middleware::from_fn(
        move |request: axum::extract::Request, next: axum::middleware::Next| async move {
            use axum::{
                http::{Method, StatusCode},
                response::IntoResponse,
            };
            if !ready
                && request.method() == Method::POST
                && matches!(
                    request.uri().path(),
                    "/register"
                        | "/pl/register"
                        | "/en/register"
                        | "/verify-email/resend"
                        | "/pl/verify-email/resend"
                        | "/en/verify-email/resend"
                )
            {
                return (
                    StatusCode::SERVICE_UNAVAILABLE,
                    [("cache-control", "no-store")],
                )
                    .into_response();
            }
            next.run(request).await
        },
    ))
}

#[cfg(test)]
#[tokio::test]
async fn postgres_worker_pauses_invitation_lease_and_resumes_after_panel_restart()
-> Result<(), Box<dyn std::error::Error>> {
    const SCHEMA: &str = "INVITATION_WORKER_TEST_SCHEMA";
    let url = std::env::var("PORTAL_TEST_DATABASE_URL")?;
    if let Ok(schema) = std::env::var(SCHEMA) {
        let pool = sqlx::postgres::PgPoolOptions::new()
            .after_connect(move |conn, _| {
                let schema = schema.clone();
                Box::pin(async move {
                    sqlx::query("SELECT set_config('search_path',$1,false)")
                        .bind(schema)
                        .execute(conn)
                        .await?;
                    Ok(())
                })
            })
            .connect(&url)
            .await?;
        let registry = crate::worker::configured(pool.clone()).await?;
        registry.batch(&pool).await?;
        pool.close().await;
        return Ok(());
    }
    let db = crate::reset_http::tests::db::Database::open()
        .await?
        .ok_or("PostgreSQL required")?;
    let pool = &db.pool;
    let schema: String = sqlx::query_scalar("SELECT current_schema()")
        .fetch_one(pool)
        .await?;
    let invite = uuid::Uuid::now_v7();
    let account = uuid::Uuid::now_v7();
    sqlx::query(
        "INSERT INTO outbox(kind,payload,idempotency_key,state,attempts,leased_until)
         VALUES ($1,jsonb_build_object('invitation',$2::uuid),'invite','running',1,now()-interval '1 second'),
                ('email.verify',jsonb_build_object('account_id',$3::uuid,'locale','en','token',repeat('0',64)),
                 'verification','pending',0,NULL),
                ('email.staff-invite',jsonb_build_object('invitation',$2::uuid),'rollback','pending',0,NULL)",
    ).bind(staff::MAIL_JOB).bind(invite).bind(account).execute(pool).await?;
    for (panel, expected) in [
        ("false", ("running", 1)),
        ("true", ("done", 2)),
        ("true", ("done", 2)),
    ] {
        let result = std::process::Command::new(std::env::current_exe()?)
            .args([
                "postgres_worker_pauses_invitation_lease_and_resumes_after_panel_restart",
                "--nocapture",
            ])
            .env(SCHEMA, &schema)
            .env("OTERYN_ADMIN_PANEL", panel)
            .env("OTERYN_ADMIN_HOST", "staff.example.test")
            .env("OTERYN_PUBLIC_ORIGIN", "https://portal.example.test")
            .env("OTERYN_MFA_KEY", "07".repeat(32))
            .env("OTERYN_SMTP_HOST", "smtp.example.test")
            .env("OTERYN_SMTP_PORT", "587")
            .env("OTERYN_SMTP_TLS_MODE", "starttls")
            .env("OTERYN_SMTP_USERNAME", "fixture")
            .env("OTERYN_SMTP_PASSWORD", "fixture")
            .env("OTERYN_SMTP_FROM", "portal@example.test")
            .env("OTERYN_MAIL_FROM", "portal@example.test")
            .status()?;
        assert!(result.success(), "panel={panel}");
        let jobs: Vec<(String, String, i32)> = sqlx::query_as(
            "SELECT idempotency_key,state,attempts FROM outbox ORDER BY idempotency_key",
        )
        .fetch_all(pool)
        .await?;
        assert_eq!(
            jobs,
            [
                ("invite".into(), expected.0.into(), expected.1),
                ("rollback".into(), "pending".into(), 0),
                ("verification".into(), "done".into(), 1),
            ]
        );
    }
    db.close().await
}
