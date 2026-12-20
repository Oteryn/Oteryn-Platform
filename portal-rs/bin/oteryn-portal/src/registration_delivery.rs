//! Delivery of registration verification jobs through the existing outbox worker.
//! Delivery is at least once: a crash after SMTP acceptance and before outbox acknowledgement can resend the message.
use crate::worker::{Cleanup, DeliveryFuture, DeliveryOutcome, Handler, HandlerFuture, Registry};
use lettre::{AsyncSmtpTransport, AsyncTransport, Message, Tokio1Executor, message::SinglePart};
use oteryn_admin::{
    rbac::staff::{self, InvitationKey, InvitationMail, InvitationMailError},
    staff_invites,
};
use oteryn_db::outbox::{self, Job};
use oteryn_identity::{reset::DeliveryKey, verify::token_hash};
use oteryn_notify::smtp::AccountMail;
use sqlx::PgPool;
use std::sync::Arc;

const INVITATION_KEY_MISMATCH: &str = "staff invitation signing key does not match";

struct Mailer {
    pool: PgPool,
    smtp: AsyncSmtpTransport<Tokio1Executor>,
    from: lettre::message::Mailbox,
    origin: String,
    login_enabled: bool,
    invitation_key: Option<InvitationKey>,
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
struct MailTransport {
    smtp: AsyncSmtpTransport<Tokio1Executor>,
    from: lettre::message::Mailbox,
    origin: String,
}

fn mail_settings_present() -> bool {
    MAIL_SETTINGS
        .iter()
        .any(|name| std::env::var_os(name).is_some())
}

fn mail_transport() -> Result<Option<MailTransport>, Box<dyn std::error::Error>> {
    if !mail_settings_present() {
        return Ok(None);
    }
    let AccountMail {
        transport: smtp,
        from,
        origin,
    } = AccountMail::configured().map_err(|_| "SMTP configuration invalid")?;
    Ok(Some(MailTransport { smtp, from, origin }))
}

pub fn staff_invite_key(pool: &PgPool) -> Option<DeliveryKey> {
    let panel_enabled = std::env::var("OTERYN_ADMIN_PANEL").as_deref() == Ok("true");
    // The worker also initializes the shared security sender when SMTP is set.
    let smtp_ready = panel_enabled
        && mail_transport().is_ok_and(|transport| transport.is_some())
        && crate::sessions_http::delivery(pool.clone()).is_ok_and(|delivery| delivery.is_some());
    staff_invite_key_from(panel_enabled, smtp_ready, invite_key_env)
}

fn invite_key_env() -> Option<String> {
    std::env::var("OTERYN_RESET_DELIVERY_KEY").ok()
}

fn staff_invite_key_from(
    panel_enabled: bool,
    mail_configured: bool,
    key: impl FnOnce() -> Option<String>,
) -> Option<DeliveryKey> {
    if !panel_enabled || !mail_configured {
        return None;
    }
    key().and_then(|value| DeliveryKey::parse(&value))
}

struct StaffInviteMailer {
    mailer: Arc<Mailer>,
    key: DeliveryKey,
}

impl std::fmt::Debug for StaffInviteMailer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("StaffInviteMailer([redacted])")
    }
}

impl Handler for StaffInviteMailer {
    fn run<'a>(&'a self, job: &'a oteryn_db::outbox::Job) -> HandlerFuture<'a> {
        Box::pin(async move { self.deliver(job).await.map(|_| ()) })
    }

    fn deliver<'a>(&'a self, job: &'a oteryn_db::outbox::Job) -> DeliveryFuture<'a> {
        Box::pin(async move {
            use staff_invites::DeliveryDecision;
            let (email, locale, token, expires_at) =
                match staff_invites::delivery(&self.mailer.pool, &self.key, &job.payload).await? {
                    DeliveryDecision::Send {
                        email,
                        locale,
                        token,
                        expires_at,
                    } => (email, locale, token, expires_at),
                    DeliveryDecision::AwaitingApproval
                    | DeliveryDecision::AwaitingIssuerAuthority
                    | DeliveryDecision::KeyUnavailable => {
                        return Ok(DeliveryOutcome::Deferred(None));
                    }
                    DeliveryDecision::Closed => return Ok(DeliveryOutcome::Complete),
                };
            let (subject, body) = staff_invites::mail_text(&locale, expires_at);
            let message = Message::builder()
                .from(self.mailer.from.clone())
                .to(email
                    .parse()
                    .map_err(|_| "invalid staff invite recipient")?)
                .subject(subject)
                .body(format!(
                    "{body}\n\n{}/{locale}/staff-invite?token={token}",
                    self.mailer.origin
                ))
                .map_err(|_| "invalid staff invite message")?;
            self.mailer.send_invitation(job, message).await
        })
    }
}

#[derive(Debug)]
struct InviteRecovery {
    mailer: Arc<Mailer>,
    staff_key: Option<DeliveryKey>,
}

impl Cleanup for InviteRecovery {
    fn clean(&self) -> HandlerFuture<'_> {
        Box::pin(async move {
            if let Some(key) = &self.staff_key {
                staff_invites::recover_rollback_mail(&self.mailer.pool, key)
                    .await
                    .map_err(|_| "staff invite recovery failed")?;
            }
            if let Some(key) = &self.mailer.invitation_key {
                staff::recover_mail(&self.mailer.pool, key)
                    .await
                    .map_err(|_| "role invitation recovery failed")?;
            }
            Ok(())
        })
    }
}

/// Account-exists notice. The login link appears only when password sign-in exists.
fn account_exists_text(locale: &str, login_enabled: bool, origin: &str) -> (&'static str, String) {
    let (subject, notice, next_step) = match (locale, login_enabled) {
        ("pl", true) => (
            "Konto już istnieje",
            "Ten adres e-mail jest już powiązany z kontem.",
            "Jeśli to Ty próbujesz się zarejestrować, zaloguj się.",
        ),
        ("pl", false) => (
            "Konto już istnieje",
            "Ten adres e-mail jest już powiązany z kontem.",
            "Logowanie hasłem jest obecnie niedostępne. Jeśli to Ty próbujesz się zarejestrować, spróbuj zalogować się później.",
        ),
        (_, true) => (
            "Account already exists",
            "This email address already belongs to an account.",
            "If you tried to register, sign in.",
        ),
        (_, false) => (
            "Account already exists",
            "This email address already belongs to an account.",
            "Password sign-in is currently unavailable. If you tried to register, try signing in later.",
        ),
    };
    let mut body = format!("{notice} {next_step}");
    if login_enabled {
        body.push_str(&format!("\n\n{origin}/{locale}/login"));
    }
    (subject, body)
}

pub fn register(registry: &mut Registry, pool: PgPool) -> Result<(), Box<dyn std::error::Error>> {
    let Some(MailTransport { smtp, from, origin }) = mail_transport()? else {
        return Ok(());
    };
    let panel_enabled = std::env::var("OTERYN_ADMIN_PANEL").as_deref() == Ok("true");
    let mailer = Arc::new(Mailer {
        pool,
        smtp,
        from,
        origin,
        login_enabled: oteryn_identity::login::enabled(),
        invitation_key: panel_enabled.then(InvitationKey::configured).flatten(),
    });
    let staff_key = staff_invite_key_from(panel_enabled, true, invite_key_env);
    if let Some(key) = staff_key.clone() {
        let invite_mailer = Arc::new(StaffInviteMailer {
            mailer: mailer.clone(),
            key,
        });
        registry.register(staff_invites::MAIL_KIND, invite_mailer)?;
    }
    if staff_key.is_some() || mailer.invitation_key.is_some() {
        registry.enable_staff_invite_recovery(Arc::new(InviteRecovery {
            mailer: mailer.clone(),
            staff_key,
        }))?;
    }
    registry.register("email.verify", mailer.clone())?;
    if mailer.invitation_key.is_some() {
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
    async fn send_invitation(
        &self,
        job: &Job,
        message: Message,
    ) -> Result<DeliveryOutcome, String> {
        if !outbox::start_invitation_delivery(&self.pool, job)
            .await
            .map_err(|_| "invitation claim unavailable")?
        {
            return Err("invitation lease lost".into());
        }
        self.smtp
            .send(message)
            .await
            .map_err(|_| "staff invite delivery failed")?;
        Ok(DeliveryOutcome::Complete)
    }

    fn invitation_message(&self, mail: InvitationMail) -> Result<Message, String> {
        Message::builder()
            .from(self.from.clone())
            .to(mail
                .recipient
                .parse()
                .map_err(|_| "invalid invitation recipient")?)
            .subject(mail.subject)
            .singlepart(SinglePart::plain(mail.body))
            .map_err(|_| "invitation message unavailable".into())
    }
    async fn prepare_existing(&self, payload: &ExistingPayload) -> Result<Option<Message>, String> {
        // Legacy jobs lack a recipient snapshot. Pending signup correction can
        // change the address without advancing the primary email change hold.
        let Some(original_email) = payload.email.as_deref() else {
            return Ok(None);
        };
        let account: Option<(String, String)> = sqlx::query_as(
            "SELECT email,locale FROM accounts WHERE id=$1 AND lower(email)=$2 AND status IN ('active','pending_verification','suspended')"
        ).bind(payload.account_id).bind(original_email).fetch_optional(&self.pool).await
            .map_err(|_| "account-exists delivery unavailable")?;
        let Some((email, locale)) = account else {
            return Ok(None);
        };
        if !matches!(payload.locale.as_str(), "en" | "pl")
            || !matches!(locale.as_str(), "en" | "pl")
        {
            return Err("invalid account-exists locale".into());
        }
        let (subject, body) = account_exists_text(&locale, self.login_enabled, &self.origin);
        Message::builder()
            .from(self.from.clone())
            .to(email
                .parse()
                .map_err(|_| "invalid account-exists recipient")?)
            .subject(subject)
            .singlepart(SinglePart::plain(body))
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
            .singlepart(SinglePart::plain(format!(
                "{introduction}\n\n{}/{locale}/verify-email?token={}",
                self.origin, payload.token
            )))
            .map(Some)
            .map_err(|_| "verification message unavailable".into())
    }
}
impl Handler for Mailer {
    fn run<'a>(&'a self, job: &'a oteryn_db::outbox::Job) -> HandlerFuture<'a> {
        Box::pin(async move {
            match self.deliver(job).await? {
                DeliveryOutcome::Complete => Ok(()),
                DeliveryOutcome::Deferred(reason) => {
                    Err(reason.unwrap_or("delivery deferred").into())
                }
                DeliveryOutcome::Rejected(error) => Err(error),
            }
        })
    }

    fn deliver<'a>(&'a self, job: &'a oteryn_db::outbox::Job) -> DeliveryFuture<'a> {
        Box::pin(async move {
            let message = if job.kind == "email.account_exists" {
                let payload = serde_json::from_str(&job.payload)
                    .map_err(|_| "invalid account-exists payload")?;
                self.prepare_existing(&payload).await?
            } else if job.kind == staff::MAIL_JOB {
                let payload: InvitationPayload =
                    serde_json::from_str(&job.payload).map_err(|_| "invalid invitation payload")?;
                let key = self
                    .invitation_key
                    .as_ref()
                    .ok_or("invitation mail configuration unavailable")?;
                match staff::mail(&self.pool, key, payload.invitation, &self.origin).await {
                    Ok(Some(mail)) => Some(self.invitation_message(mail)?),
                    Ok(None) => None,
                    Err(InvitationMailError::KeyMismatch) => {
                        tracing::warn!(id = %job.id, "staff invitation signing key does not match; delivery deferred");
                        return Ok(DeliveryOutcome::Deferred(Some(INVITATION_KEY_MISMATCH)));
                    }
                    Err(InvitationMailError::Database(_)) => {
                        return Err("invitation delivery unavailable".into());
                    }
                }
            } else {
                let payload = serde_json::from_str(&job.payload)
                    .map_err(|_| "invalid verification payload")?;
                self.prepare(&payload).await?
            };
            let Some(message) = message else {
                return Ok(DeliveryOutcome::Complete);
            };
            if job.kind == staff::MAIL_JOB {
                return self.send_invitation(job, message).await;
            }
            self.smtp
                .send(message)
                .await
                .map(|_| DeliveryOutcome::Complete)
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
            assert_eq!(ready(), case == "valid");
            assert_eq!(
                register(&mut registry, pool).is_ok(),
                matches!(case.as_str(), "valid" | "off")
            );
            assert_eq!(registry.handles("email.verify"), case == "valid");
            return Ok(());
        }

        for (case, setting, value) in [
            ("off", "OTERYN_PUBLIC_ORIGIN", "https://portal.test/"),
            (
                "origin-port",
                "OTERYN_PUBLIC_ORIGIN",
                "https://portal.test:0",
            ),
            ("tls", "OTERYN_SMTP_TLS_MODE", "plain"),
            (
                "fragment",
                "OTERYN_PUBLIC_ORIGIN",
                "https://portal.test/#fragment",
            ),
            ("credentials", "OTERYN_SMTP_PASSWORD", ""),
            ("valid", "OTERYN_PUBLIC_ORIGIN", "https://portal.test:8443/"),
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
    async fn r2_mail_admission_requires_the_worker_security_sender()
    -> Result<(), Box<dyn std::error::Error>> {
        use axum::{
            Router,
            body::Body,
            http::{Request, StatusCode},
        };
        use tower::ServiceExt;

        const TEST: &str =
            "registration_delivery::tests::r2_mail_admission_requires_the_worker_security_sender";
        if let Ok(case) = std::env::var("R2_ACCOUNT_MAIL_CASE") {
            let pool =
                sqlx::postgres::PgPoolOptions::new().connect_lazy("postgres://localhost/unused")?;
            let ready_expected = case == "valid";
            let mut registry = Registry::default();
            assert_eq!(
                register(&mut registry, pool.clone()).is_ok(),
                ready_expected
            );
            let mut reset_registry = Registry::default();
            crate::reset_delivery::register(&mut reset_registry, pool)?;
            assert_eq!(
                reset_registry.handles("email.password-reset"),
                ready_expected
            );
            assert_eq!(
                oteryn_identity::reset::DeliveryKey::configured_for_browser().is_some(),
                ready_expected
            );
            let delivery = ready();
            let app = admission(
                Router::new().fallback(|| async { StatusCode::OK }),
                delivery,
                delivery && oteryn_identity::login::enabled(),
            );
            for prefix in ["", "/en", "/pl"] {
                for route in [
                    "/register",
                    "/verify-email/resend",
                    "/verify-email/correct",
                    "/verify-email",
                ] {
                    let response = app
                        .clone()
                        .oneshot(Request::post(format!("{prefix}{route}")).body(Body::empty())?)
                        .await?;
                    let expected = if ready_expected || route == "/verify-email" {
                        StatusCode::OK
                    } else {
                        StatusCode::SERVICE_UNAVAILABLE
                    };
                    assert_eq!(response.status(), expected, "{prefix}{route}");
                }
            }
            return Ok(());
        }
        for case in [
            "valid",
            "missing-sender",
            "malformed-sender",
            "missing-host",
        ] {
            let mut child = std::process::Command::new(std::env::current_exe()?);
            child
                .args(["--exact", TEST])
                .env("R2_ACCOUNT_MAIL_CASE", case)
                .env("OTERYN_SMTP_HOST", "smtp.example.test")
                .env("OTERYN_SMTP_USERNAME", "fixture-user")
                .env("OTERYN_SMTP_PASSWORD", "fixture-password")
                .env("OTERYN_SMTP_FROM", "security@example.test")
                .env("OTERYN_MAIL_FROM", "account@example.test")
                .env("OTERYN_PUBLIC_ORIGIN", "https://portal.example.test")
                .env("OTERYN_ACCOUNT_LOGIN", "true")
                .env("OTERYN_ACCOUNT_PASSWORD_RESET", "true")
                .env("OTERYN_RESET_DELIVERY_KEY", "11".repeat(32))
                .env_remove("OTERYN_SMTP_PORT")
                .env_remove("OTERYN_SMTP_TLS_MODE");
            match case {
                "missing-sender" => {
                    child
                        .env_remove("OTERYN_SMTP_FROM")
                        .env_remove("OTERYN_MAIL_FROM");
                }
                "malformed-sender" => {
                    child.env("OTERYN_SMTP_FROM", "bad");
                }
                "missing-host" => {
                    child.env_remove("OTERYN_SMTP_HOST");
                }
                _ => {}
            }
            assert!(child.status()?.success(), "{case}");
        }
        Ok(())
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
                    |method: Method, uri: axum::http::Uri, Extension(signup): Extension<oteryn_web::register::SignupAvailable>| async move {
                        if method == Method::GET && uri.path().ends_with("/register") && !signup.0 {
                            StatusCode::SERVICE_UNAVAILABLE
                        } else {
                            StatusCode::OK
                        }
                    },
                ),
                delivery,
                login,
            );
            for prefix in ["", "/en", "/pl"] {
                for (method, path, expected) in [
                    ("POST", "/register", signup),
                    ("GET", "/register", signup),
                    ("POST", "/verify-email/correct", correction),
                    ("GET", "/verify-email/correct", correction),
                    ("POST", "/verify-email/resend", correction),
                    ("GET", "/verify-email/resend", correction),
                    ("GET", "/verify-email", StatusCode::OK),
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
            login_enabled: true,
            invitation_key: None,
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
        assert!(raw.contains("MIME-Version: 1.0\r\n"));
        assert!(raw.contains("Content-Type: text/plain; charset=utf-8\r\n"));
        assert!(raw.contains(&format!("/pl/verify-email?token={}", payload.token)));
        assert!(raw.contains("MIME-Version: 1.0"));
        assert!(raw.contains("Content-Type: text/plain; charset=utf-8"));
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
            login_enabled: true,
            invitation_key: None,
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
            login_enabled: true,
            invitation_key: None,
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
        assert!(mailer.prepare_existing(&legacy).await?.is_none());
        // The correction route changes the address without advancing the hold.
        sqlx::query("UPDATE accounts SET email='corrected@example.test',status='pending_verification',email_verified_at=NULL WHERE id=$1")
            .bind(id).execute(&db.pool).await?;
        assert!(mailer.prepare_existing(&legacy).await?.is_none());
        assert!(mailer.prepare_existing(&payload).await?.is_none());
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

pub fn ready() -> bool {
    mail_transport().is_ok_and(|transport| transport.is_some())
}

/// Apply the same startup decision used by navigation. Keep delivery-dependent
/// actions outside browser body/session processing when their consumer is off.
pub fn admission(app: axum::Router, delivery: bool, login: bool) -> axum::Router {
    let onboarding = oteryn_web::register::OnboardingAvailability {
        login,
        verification_delivery: delivery,
    };
    let signup = onboarding.signup();
    app.layer(axum::middleware::from_fn(
        move |request: axum::extract::Request, next: axum::middleware::Next| async move {
            use axum::{
                http::{Method, StatusCode},
                response::IntoResponse,
            };
            let unavailable = || {
                (
                    StatusCode::SERVICE_UNAVAILABLE,
                    [("cache-control", "no-store")],
                )
                    .into_response()
            };
            let path = request.uri().path();
            let registration = matches!(
                path,
                "/register"
                    | "/pl/register"
                    | "/en/register"
                    | "/register/abuse/challenge"
                    | "/pl/register/abuse/challenge"
                    | "/en/register/abuse/challenge"
            );
            let mail_action = !delivery
                && matches!(
                    path,
                    "/verify-email/resend"
                        | "/pl/verify-email/resend"
                        | "/en/verify-email/resend"
                        | "/verify-email/correct"
                        | "/pl/verify-email/correct"
                        | "/en/verify-email/correct"
                );
            if (!signup && registration || mail_action) && request.method() == Method::POST {
                return unavailable();
            }
            if mail_action && matches!(*request.method(), Method::GET | Method::HEAD) {
                // Reads have no side effect: keep a route that is not mounted a 404,
                // and do not offer a form whose submission cannot send mail.
                let response = next.run(request).await;
                return if response.status() == StatusCode::NOT_FOUND {
                    response
                } else {
                    unavailable()
                };
            }
            next.run(request).await
        },
    ))
    .layer(axum::Extension(oteryn_web::verify::DeliveryAvailable(
        delivery,
    )))
    .layer(axum::Extension(oteryn_identity::login::BrowserLogin(login)))
    .layer(axum::Extension(oteryn_web::register::SignupAvailable(
        signup,
    )))
    .layer(axum::Extension(onboarding))
}

#[cfg(test)]
#[test]
fn staff_invite_delivery_requires_panel_mail_and_key() {
    let configured_key = || Some("ab".repeat(32));
    assert!(staff_invite_key_from(false, true, configured_key).is_none());
    assert!(staff_invite_key_from(true, false, configured_key).is_none());
    assert!(staff_invite_key_from(true, true, || None).is_none());
    assert!(staff_invite_key_from(true, true, || Some("invalid".into())).is_none());
    assert!(staff_invite_key_from(true, true, configured_key).is_some());
}

#[cfg(test)]
#[test]
fn account_exists_notice_links_login_only_when_available() {
    let origin = "https://portal.example.test";
    for locale in ["en", "pl"] {
        let (_, enabled) = account_exists_text(locale, true, origin);
        assert!(enabled.ends_with(&format!("\n\n{origin}/{locale}/login")));
        let (_, disabled) = account_exists_text(locale, false, origin);
        assert!(!disabled.contains("/login"), "{disabled}");
        assert!(!disabled.contains(origin), "{disabled}");
    }
    assert!(
        account_exists_text("en", false, origin)
            .1
            .contains("Password sign-in is currently unavailable")
    );
    assert!(
        account_exists_text("pl", false, origin)
            .1
            .contains("Logowanie hasłem jest obecnie niedostępne")
    );
}

#[cfg(test)]
mod admission_tests {
    use axum::{Extension, Router, body::Body, http::Request, http::StatusCode, routing::get};
    use oteryn_web::verify::DeliveryAvailable;
    use tower::ServiceExt;

    fn app(delivery: bool) -> Router {
        let page = |Extension(available): Extension<DeliveryAvailable>| async move {
            if available.0 {
                "delivery"
            } else {
                "no-delivery"
            }
        };
        let mut routes = Router::new();
        for path in [
            "/verify-email/resend",
            "/pl/verify-email/resend",
            "/en/verify-email/correct",
            "/pl/verify-email",
        ] {
            routes = routes.route(path, get(page).post(page));
        }
        super::admission(routes, delivery, true)
    }

    async fn status(app: &Router, method: &str, path: &str) -> StatusCode {
        app.clone()
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(path)
                    .body(Body::empty())
                    .unwrap_or_default(),
            )
            .await
            .map_or(StatusCode::INTERNAL_SERVER_ERROR, |response| {
                response.status()
            })
    }

    #[tokio::test]
    async fn verification_recovery_forms_are_unavailable_without_delivery() {
        let off = app(false);
        for path in [
            "/verify-email/resend",
            "/pl/verify-email/resend",
            "/en/verify-email/correct",
        ] {
            // Forms that can only end in a mail must not be offered either.
            for method in ["GET", "HEAD", "POST"] {
                assert_eq!(
                    status(&off, method, path).await,
                    StatusCode::SERVICE_UNAVAILABLE,
                    "{method} {path}"
                );
            }
        }
        // A correction route this deployment does not mount stays a 404 on reads.
        assert_eq!(
            status(&off, "GET", "/pl/verify-email/correct").await,
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            status(&off, "POST", "/pl/verify-email/correct").await,
            StatusCode::SERVICE_UNAVAILABLE
        );
        // The token link itself still works; it does not send mail.
        assert_eq!(
            status(&off, "GET", "/pl/verify-email").await,
            StatusCode::OK
        );
        assert_eq!(body(&off, "/pl/verify-email").await, "no-delivery");
        let on = app(true);
        for path in ["/pl/verify-email/resend", "/en/verify-email/correct"] {
            assert_eq!(status(&on, "GET", path).await, StatusCode::OK, "{path}");
        }
        assert_eq!(body(&on, "/pl/verify-email").await, "delivery");
    }

    async fn body(app: &Router, path: &str) -> String {
        let Ok(response) = app
            .clone()
            .oneshot(Request::get(path).body(Body::empty()).unwrap_or_default())
            .await;
        let bytes = axum::body::to_bytes(response.into_body(), 1024)
            .await
            .unwrap_or_default();
        String::from_utf8_lossy(&bytes).into_owned()
    }
}
