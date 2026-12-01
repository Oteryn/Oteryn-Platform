//! Delivery of registration verification jobs through the existing outbox worker.
//! Delivery is at least once: a crash after SMTP acceptance and before outbox acknowledgement can resend the message.
use crate::worker::{Handler, HandlerFuture, Registry};
use lettre::{AsyncSmtpTransport, AsyncTransport, Message, Tokio1Executor};
use oteryn_admin::rbac::staff::{self, InvitationKey, delivery::MailConfig};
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
pub fn register(registry: &mut Registry, pool: PgPool) -> Result<(), Box<dyn std::error::Error>> {
    let Some(MailConfig { smtp, from, origin }) = MailConfig::from_env()? else {
        return Ok(());
    };
    let mailer = Arc::new(Mailer {
        pool,
        smtp,
        from,
        origin,
    });
    registry.register("email.verify", mailer.clone())?;
    if InvitationKey::configured().is_some() {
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
    async fn registration_worker_admits_only_valid_mail_configuration()
    -> Result<(), Box<dyn std::error::Error>> {
        const CASE: &str = "TEST_REGISTRATION_WORKER_MAIL_CASE";
        if let Ok(case) = std::env::var(CASE) {
            let pool = sqlx::postgres::PgPoolOptions::new()
                .connect_lazy("postgres://unused@127.0.0.1:1/unused")?;
            let mut registry = Registry::default();
            assert_eq!(ready(pool.clone()), case == "valid");
            assert_eq!(
                register(&mut registry, pool.clone()).is_ok(),
                matches!(case.as_str(), "valid" | "off")
            );
            if case == "valid" {
                // A second registration collides only if the first call installed a consumer.
                assert!(register(&mut registry, pool).is_err());
            }
            return Ok(());
        }

        for (case, setting, value) in [
            ("off", "OTERYN_PUBLIC_ORIGIN", "https://portal.test/"),
            ("tls", "OTERYN_SMTP_TLS_MODE", "plain"),
            (
                "fragment",
                "OTERYN_PUBLIC_ORIGIN",
                "https://portal.test/#fragment",
            ),
            ("credentials", "OTERYN_SMTP_PASSWORD", ""),
            ("valid", "OTERYN_PUBLIC_ORIGIN", "https://portal.test/"),
        ] {
            let mut command = std::process::Command::new(std::env::current_exe()?);
            command
                .args(["--exact", "registration_delivery::tests::registration_worker_admits_only_valid_mail_configuration", "--nocapture"])
                .env(CASE, case)
                .env_remove("OTERYN_SMTP_FROM")
                .env_remove("OTERYN_SMTP_TLS_MODE")
                .env_remove("OTERYN_SMTP_PORT")
                .env_remove("OTERYN_SMTP_HOST")
                .env_remove("OTERYN_SMTP_USERNAME")
                .env_remove("OTERYN_SMTP_PASSWORD")
                .env_remove("OTERYN_MAIL_FROM")
                .env("OTERYN_PUBLIC_ORIGIN", "https://portal.test/")
                .env("OTERYN_MFA_KEY", "ab".repeat(32));
            if case != "off" {
                command.envs([
                    ("OTERYN_SMTP_HOST", "smtp.example.test"),
                    ("OTERYN_SMTP_USERNAME", "test-user"),
                    ("OTERYN_SMTP_PASSWORD", "test-password"),
                    ("OTERYN_MAIL_FROM", "portal@example.test"),
                ]);
            }
            let status = command.env(setting, value).status()?;
            assert!(status.success(), "registration worker mail case {case}");
        }
        Ok(())
    }

    #[tokio::test]
    async fn registration_worker_reclaims_expired_invitation_job_after_restart()
    -> Result<(), Box<dyn std::error::Error>> {
        const CHILD: &str = "TEST_REGISTRATION_WORKER_RESTART";
        if std::env::var_os(CHILD).is_none() {
            let status = std::process::Command::new(std::env::current_exe()?)
                .args(["--exact", "registration_delivery::tests::registration_worker_reclaims_expired_invitation_job_after_restart", "--nocapture"])
                .env(CHILD, "1")
                .env("OTERYN_PUBLIC_ORIGIN", "https://portal.test/")
                .env("OTERYN_SMTP_HOST", "smtp.example.test")
                .env("OTERYN_SMTP_USERNAME", "test-user")
                .env("OTERYN_SMTP_PASSWORD", "test-password")
                .env("OTERYN_SMTP_TLS_MODE", "starttls")
                .env_remove("OTERYN_SMTP_PORT")
                .env("OTERYN_MAIL_FROM", "portal@example.test")
                .env("OTERYN_MFA_KEY", "ab".repeat(32))
                .status()?;
            assert!(status.success());
            return Ok(());
        }
        let db = db::Database::open()
            .await?
            .ok_or("PORTAL_TEST_DATABASE_URL required")?;
        let inviter: uuid::Uuid = sqlx::query_scalar(
            "INSERT INTO accounts(email,password_hash,locale,status)
             VALUES ('inviter@example.test','unused','pl','active') RETURNING id",
        )
        .fetch_one(&db.pool)
        .await?;

        // Restore the durable state left by a previous worker's abandoned lease.
        let id = uuid::Uuid::parse_str("019ad000-0000-7000-8000-000000000001")?;
        // Hash of the v1 token for this ID and the fixture's MFA key.
        sqlx::query(
            "INSERT INTO staff_invitations(id,inviter,email,role_id,locale,token_hash,created_at,expires_at)
             SELECT $1,$2,'recipient@example.test',id,'pl',
                    decode('0f079ad481821941717427d26a1dbebc705871ecb7c963091fea632b3023088c','hex'),
                    now()-interval '2 days',now()+interval '1 day'
             FROM roles WHERE key='support'",
        ).bind(id).bind(inviter).execute(&db.pool).await?;
        let key = InvitationKey::configured().ok_or("fixture invitation key missing")?;
        let mail = staff::mail(&db.pool, &key, id, "https://portal.test")
            .await?
            .ok_or("missing live fixture invitation")?;
        assert!(
            mail.body
                .contains("https://portal.test/pl/staff-invitation?token=")
        );
        sqlx::query("UPDATE staff_invitations SET expires_at=now()-interval '1 day' WHERE id=$1")
            .bind(id)
            .execute(&db.pool)
            .await?;
        sqlx::query(
            "INSERT INTO outbox(kind,payload,idempotency_key,state,attempts,leased_until)
             VALUES ($1,jsonb_build_object('invitation',$2::uuid),$2::uuid::text,'running',1,now()-interval '1 minute')",
        ).bind(staff::MAIL_JOB).bind(id).execute(&db.pool).await?;
        let mut registry = Registry::default();
        register(&mut registry, db.pool.clone())?;
        assert_eq!(registry.batch(&db.pool).await?, 1);
        assert_eq!(registry.batch(&db.pool).await?, 0);
        let result: (String, i32) = sqlx::query_as(
            "SELECT state,attempts FROM outbox WHERE kind=$1 AND idempotency_key=$2",
        )
        .bind(staff::MAIL_JOB)
        .bind(id.to_string())
        .fetch_one(&db.pool)
        .await?;
        assert_eq!(result, ("done".into(), 2));
        db.close().await
    }

    #[tokio::test]
    async fn unavailable_delivery_blocks_resend_aliases() -> Result<(), Box<dyn std::error::Error>>
    {
        use axum::{
            Router,
            body::Body,
            http::{Request, StatusCode},
        };
        use tower::ServiceExt;

        let app = admission(
            Router::new().fallback(|| async { StatusCode::OK }),
            false,
            false,
        );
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
    async fn signup_requires_login_and_correction_requires_delivery()
    -> Result<(), Box<dyn std::error::Error>> {
        use axum::{
            Extension, Router,
            body::Body,
            http::{Method, Request, StatusCode},
        };
        use tower::ServiceExt;
        for (delivery, login, signup, correction) in [
            (true, true, StatusCode::OK, StatusCode::OK),
            (true, false, StatusCode::SERVICE_UNAVAILABLE, StatusCode::OK),
            (
                false,
                true,
                StatusCode::SERVICE_UNAVAILABLE,
                StatusCode::SERVICE_UNAVAILABLE,
            ),
        ] {
            let app = admission(
                Router::new().fallback(
                    |method: Method, Extension(signup): Extension<oteryn_web::register::SignupAvailable>| async move {
                        if method == Method::GET && !signup.0 {
                            StatusCode::SERVICE_UNAVAILABLE
                        } else {
                            StatusCode::OK
                        }
                    },
                ),
                delivery,
                delivery && login,
            );
            for prefix in ["", "/en", "/pl"] {
                for (method, path, expected) in [
                    ("POST", "/register", signup),
                    ("GET", "/register", signup),
                    ("POST", "/verify-email/correct", correction),
                    ("POST", "/verify-email", StatusCode::OK),
                ] {
                    let result = app
                        .clone()
                        .oneshot(
                            Request::builder()
                                .method(method)
                                .uri(format!("{prefix}{path}"))
                                .body(Body::empty())?,
                        )
                        .await?;
                    assert_eq!(result.status(), expected, "{method} {prefix}{path}");
                }
            }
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

pub fn ready(pool: PgPool) -> bool {
    MailConfig::configured() && register(&mut Registry::default(), pool).is_ok()
}

/// Apply the same startup decision used by navigation. Keep delivery-dependent
/// writes outside browser body/session processing when their consumer is off.
pub fn admission(app: axum::Router, delivery: bool, signup: bool) -> axum::Router {
    app.layer(axum::middleware::from_fn(
        move |request: axum::extract::Request, next: axum::middleware::Next| async move {
            use axum::{
                http::{Method, StatusCode},
                response::IntoResponse,
            };
            let path = request.uri().path();
            let registration = matches!(path, "/register" | "/pl/register" | "/en/register");
            if request.method() == Method::POST
                && ((!signup && registration)
                    || (!delivery
                        && matches!(
                            path,
                            "/verify-email/resend"
                                | "/pl/verify-email/resend"
                                | "/en/verify-email/resend"
                                | "/verify-email/correct"
                                | "/pl/verify-email/correct"
                                | "/en/verify-email/correct"
                        )))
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
    .layer(axum::Extension(oteryn_web::register::SignupAvailable(
        signup,
    )))
}
