use crate::news_endpoint::{InvalidLink, NewsEndpoint, NotServing, Unavailable};
use askama::Template;
use hmac::{Hmac, KeyInit, Mac};
use lettre::{
    AsyncSmtpTransport, AsyncTransport, Message, Tokio1Executor,
    message::{MultiPart, header},
};
use oteryn_db::outbox::{self, OffsetDateTime, PgPool, Postgres, Transaction, Uuid};
use std::{
    future::Future,
    pin::Pin,
    sync::{Arc, Mutex},
    time::Duration,
};

pub type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;
pub type NotifyFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T>> + Send + 'a>>;
pub const EMAIL_JOB: &str = "notify.email";
fn invalid() -> Box<dyn std::error::Error + Send + Sync> {
    "notification refused or invalid input".into()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Category {
    Security,
    News,
    Support,
    Forum,
    Operational,
    JournalReminder,
}
impl Category {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Security => "security",
            Self::News => "news",
            Self::Support => "support",
            Self::Forum => "forum",
            Self::Operational => "operational",
            Self::JournalReminder => "journal_reminder",
        }
    }
    fn parse(s: &str) -> Result<Self> {
        match s {
            "security" => Ok(Self::Security),
            "news" => Ok(Self::News),
            "support" => Ok(Self::Support),
            "forum" => Ok(Self::Forum),
            "operational" => Ok(Self::Operational),
            "journal_reminder" => Ok(Self::JournalReminder),
            _ => Err(invalid()),
        }
    }

    fn email_only(self) -> bool {
        matches!(self, Self::Operational | Self::JournalReminder)
    }
}
#[derive(Debug, Clone, Copy)]
pub enum Locale {
    Pl,
    En,
}
#[derive(Debug, Clone)]
pub struct Account {
    pub email: String,
    pub locale: Locale,
}
/// Return None for unknown, inactive, unverified or ambiguous account state.
pub trait AccountState: std::fmt::Debug + Send + Sync {
    fn recipient(&self, account: Uuid, _category: Category) -> NotifyFuture<'_, Option<Account>> {
        self.active_verified(account)
    }
    fn active_verified(&self, account: Uuid) -> NotifyFuture<'_, Option<Account>>;
    /// Check the feature flags and current authority for this account and intent
    /// on every delivery attempt. The default keeps reminder delivery disabled.
    /// Return false for missing or stale evidence, and an error for a retriable failure.
    fn journal_reminder_eligible(&self, _account: Uuid, _intent: Uuid) -> NotifyFuture<'_, bool> {
        Box::pin(async { Ok(false) })
    }
    /// Pool-backed adapters must override this to use the caller's transaction.
    /// The default is for adapters whose state is already available in memory.
    fn active_verified_in<'a>(
        &'a self,
        _tx: &'a mut Transaction<'_, Postgres>,
        account: Uuid,
    ) -> NotifyFuture<'a, Option<Account>> {
        self.active_verified(account)
    }
}
#[derive(Debug)]
pub struct DenyAccounts;
impl AccountState for DenyAccounts {
    fn active_verified(&self, _: Uuid) -> NotifyFuture<'_, Option<Account>> {
        Box::pin(async { Ok(None) })
    }
}
#[derive(Debug, Clone)]
pub enum EmailTemplate {
    NewDevice { device: String },
    PasswordChanged,
    RecoveryKeyConfirmed,
    TotpConfirmed,
    News { title: String, body: String },
    Newsletter { title: String, body: String },
    Support { body: String },
    JournalReminder { intent: Uuid },
}
#[derive(Debug, Clone)]
pub struct Rendered {
    pub subject: String,
    pub text: String,
    pub html: String,
}
#[derive(Template)]
#[template(
    source = "<!doctype html><html lang=\"{{ lang }}\"><body><h1>{{ subject }}</h1>{% if let Some((label, url)) = footer %}<p>{% for line in body.lines() %}{% if !loop.first %}<br>{% endif %}{{ line }}{% endfor %}</p><p><a href=\"{{ url }}\">{{ label }}</a></p>{% else %}<p>{{ body }}</p>{% endif %}</body></html>",
    ext = "html"
)]
struct Html<'a> {
    lang: &'a str,
    subject: &'a str,
    body: &'a str,
    footer: Option<(&'a str, &'a str)>,
}
#[derive(Template)]
#[template(source = "{{ subject }}\n\n{{ body }}\n", ext = "txt")]
struct Text<'a> {
    subject: &'a str,
    body: &'a str,
}
impl EmailTemplate {
    fn kind(&self) -> &'static str {
        match self {
            Self::NewDevice { .. } => "new-device",
            Self::PasswordChanged => "password-changed",
            Self::RecoveryKeyConfirmed => "recovery-key-confirmed",
            Self::TotpConfirmed => "totp-confirmed",
            Self::News { .. } | Self::Newsletter { .. } => "news",
            Self::Support { .. } => "support",
            Self::JournalReminder { .. } => "journal-reminder",
        }
    }
    pub fn category(&self) -> Category {
        match self {
            Self::NewDevice { .. }
            | Self::PasswordChanged
            | Self::RecoveryKeyConfirmed
            | Self::TotpConfirmed => Category::Security,
            Self::News { .. } | Self::Newsletter { .. } => Category::News,
            Self::Support { .. } => Category::Support,
            Self::JournalReminder { .. } => Category::JournalReminder,
        }
    }
    pub fn render(&self, locale: Locale) -> Result<Rendered> {
        self.render_for_delivery(locale, None)
    }

    fn render_for_delivery(&self, locale: Locale, unsubscribe: Option<&str>) -> Result<Rendered> {
        let tr = |key| translate(locale, key);
        let (subject, body) = match self {
            Self::NewDevice { device } => (
                tr("new-device")?,
                format!("{}: {device}", tr("device-login")?),
            ),
            Self::PasswordChanged => (tr("password-changed")?, tr("password-body")?),
            Self::RecoveryKeyConfirmed => (
                tr("recovery-key-confirmed")?,
                tr("recovery-key-confirmed-body")?,
            ),
            Self::TotpConfirmed => (tr("totp-confirmed")?, tr("totp-confirmed-body")?),
            Self::News { title, body } | Self::Newsletter { title, body } => {
                (title.clone(), body.clone())
            }
            Self::Support { body } => (tr("support")?, body.clone()),
            Self::JournalReminder { .. } => match locale {
                Locale::Pl => (
                    "Przypomnienie z dziennika Oteryn".into(),
                    "Zaloguj się do portalu Oteryn, aby sprawdzić przypomnienie.".into(),
                ),
                Locale::En => (
                    "Oteryn journal reminder".into(),
                    "Sign in to the Oteryn portal to view your reminder.".into(),
                ),
            },
        };
        let label = if matches!(self, Self::Newsletter { .. }) {
            unsubscribe
                .map(|_| tr("newsletter-unsubscribe"))
                .transpose()?
        } else {
            None
        };
        Rendered::message(locale, subject, body, label.as_deref().zip(unsubscribe))
    }
}
impl Rendered {
    pub(crate) fn message(
        locale: Locale,
        subject: String,
        body: String,
        footer: Option<(&str, &str)>,
    ) -> Result<Self> {
        if subject.trim().is_empty()
            || subject.len() > 200
            || subject.contains(['\r', '\n'])
            || body.trim().is_empty()
            || body.len() > 16384
        {
            return Err(invalid());
        }
        let html = Html {
            lang: match locale {
                Locale::Pl => "pl",
                Locale::En => "en",
            },
            subject: &subject,
            body: &body,
            footer,
        }
        .render()?;
        let text_body = match footer {
            Some((label, url)) => format!("{body}\n\n{label}: {url}"),
            None => body,
        };
        let text = Text {
            subject: &subject,
            body: &text_body,
        }
        .render()?;
        Ok(Self {
            subject,
            text,
            html,
        })
    }
}
/// HMAC key must contain at least 32 random bytes. Tokens are purpose-bound and expire.
#[derive(Clone)]
pub struct Unsubscribe {
    key: Vec<u8>,
    base: String,
}
impl std::fmt::Debug for Unsubscribe {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Unsubscribe { redacted }")
    }
}
impl Unsubscribe {
    pub fn new(key: Vec<u8>, base: String) -> Result<Self> {
        if key.len() < 32
            || !base.starts_with("https://")
            || base.contains(['\r', '\n', '?', '#', '<', '>', ' '])
        {
            return Err(invalid());
        }
        Ok(Self { key, base })
    }
    pub fn configured() -> Result<Self> {
        let key = std::env::var("OTERYN_NOTIFY_UNSUBSCRIBE_KEY")?.into_bytes();
        let base = std::env::var("OTERYN_NOTIFY_UNSUBSCRIBE_URL")?;
        Self::for_portal(key, base)
    }

    /// The configured signer, or `None` when either variable is unset. A set
    /// but unusable value is an error, so a process can refuse to start
    /// instead of silently dropping its unsubscribe routes and newsletters.
    pub fn configured_if_set() -> Result<Option<Self>> {
        Self::if_set(
            std::env::var("OTERYN_NOTIFY_UNSUBSCRIBE_KEY").ok(),
            std::env::var("OTERYN_NOTIFY_UNSUBSCRIBE_URL").ok(),
        )
    }

    fn if_set(key: Option<String>, base: Option<String>) -> Result<Option<Self>> {
        match (key, base) {
            (Some(key), Some(base)) => Self::for_portal(key.into_bytes(), base).map(Some),
            _ => Ok(None),
        }
    }

    /// A signer whose base is a portal unsubscribe route the worker can verify.
    pub fn for_portal(key: Vec<u8>, base: String) -> Result<Self> {
        Self::route_base(&base)?;
        Self::new(key, base)
    }

    pub fn operational_ready(&self) -> bool {
        self.operational_base(Locale::En).is_ok()
    }

    pub(crate) fn operational_base(&self, locale: Locale) -> Result<url::Url> {
        let mut base = Self::route_base(&self.base)?;
        base.set_path(match locale {
            Locale::Pl => "/pl/unsubscribe",
            Locale::En => "/en/unsubscribe",
        });
        Ok(base)
    }

    pub(crate) fn route_base(value: &str) -> Result<url::Url> {
        let (authority, path) = value
            .strip_prefix("https://")
            .and_then(|url| url.split_once('/'))
            .ok_or_else(invalid)?;
        if authority.is_empty()
            || authority.contains(['@', '?', '#'])
            || value.chars().any(char::is_control)
            || value.contains(['<', '>', ' ', '\\'])
            || !matches!(path, "unsubscribe" | "en/unsubscribe" | "pl/unsubscribe")
        {
            return Err(invalid());
        }
        let base = url::Url::parse(value)?;
        if base.host().is_none() {
            return Err(invalid());
        }
        Ok(base)
    }

    fn news_link(&self, account: Uuid, locale: Locale, now: i64) -> Result<String> {
        let base = self.operational_base(locale)?;
        let token = self.token(account, Category::News, now + 30 * 86_400)?;
        Ok(format!("{base}?token={token}"))
    }

    pub fn token(&self, account: Uuid, category: Category, expires: i64) -> Result<String> {
        if category == Category::Security {
            return Err(invalid());
        }
        let payload = format!("unsubscribe:{account}:{}:{expires}", category.as_str());
        let mut mac = Hmac::<sha2::Sha256>::new_from_slice(&self.key)?;
        mac.update(payload.as_bytes());
        Ok(format!(
            "{payload}:{}",
            hex::encode(mac.finalize().into_bytes())
        ))
    }

    pub fn link(&self, account: Uuid, category: Category, now: i64) -> Result<String> {
        let token = self.token(account, category, now + 30 * 86_400)?;
        Ok(format!("{}?token={token}", self.base))
    }

    pub fn verify(&self, token: &str, now: i64) -> Result<(Uuid, Category)> {
        if token.len() > 256 {
            return Err(invalid());
        }
        let (payload, signature) = token.rsplit_once(':').ok_or_else(invalid)?;
        let mut mac = Hmac::<sha2::Sha256>::new_from_slice(&self.key)?;
        mac.update(payload.as_bytes());
        mac.verify_slice(&hex::decode(signature)?)?;
        Self::parse_payload(payload, now)
    }

    fn parse_payload(payload: &str, now: i64) -> Result<(Uuid, Category)> {
        let parts: Vec<_> = payload.split(':').collect();
        if parts.len() != 4 || parts[0] != "unsubscribe" || parts[3].parse::<i64>()? <= now {
            return Err(invalid());
        }
        let category = Category::parse(parts[2])?;
        if category == Category::Security {
            return Err(invalid());
        }
        Ok((Uuid::parse_str(parts[1])?, category))
    }
}

/// How the worker checks a stored News unsubscribe link before SMTP.
#[derive(Clone, Copy)]
enum NewsVerifier<'a> {
    /// Verify the signature with this process's signer.
    Local(&'a Unsubscribe),
    /// Ask the serving portal to verify the link over HTTPS.
    Serving(Option<&'a NewsEndpoint>),
}

impl NewsVerifier<'_> {
    async fn accepts(self, link: Option<&str>, account: Uuid, now: i64) -> Result<bool> {
        let Some((base, token)) = link.and_then(|link| link.split_once("?token=")) else {
            return Ok(false);
        };
        let Ok(base) = Unsubscribe::route_base(base) else {
            return Ok(false);
        };
        if base.path() == "/unsubscribe" || token.len() > 256 {
            return Ok(false);
        }
        let Some((payload, signature)) = token.rsplit_once(':') else {
            return Ok(false);
        };
        if signature.len() != 64
            || !signature.bytes().all(|b| b.is_ascii_hexdigit())
            || !matches!(Unsubscribe::parse_payload(payload, now), Ok(target) if target == (account, Category::News))
        {
            return Ok(false);
        }
        match self {
            Self::Local(signer) => Ok(base.origin()
                == Unsubscribe::route_base(&signer.base)?.origin()
                && signer.verify(token, now).is_ok()),
            Self::Serving(endpoint) => {
                let endpoint = endpoint.ok_or(Unavailable)?;
                if base.origin() != endpoint.base.origin() {
                    return Ok(false);
                }
                endpoint.check(base, token).await?;
                Ok(true)
            }
        }
    }
}

#[derive(Debug, Clone)]
pub struct Email {
    pub id: Uuid,
    pub recipient: String,
    pub subject: String,
    pub text: String,
    pub html: String,
    pub unsubscribe: Option<String>,
}
pub trait EmailSender: std::fmt::Debug + Send + Sync {
    fn send<'a>(&'a self, email: &'a Email) -> NotifyFuture<'a, ()>;
}
#[derive(Debug, Default)]
pub struct CaptureSender {
    pub emails: Mutex<Vec<Email>>,
}
impl EmailSender for CaptureSender {
    fn send<'a>(&'a self, email: &'a Email) -> NotifyFuture<'a, ()> {
        Box::pin(async move {
            self.emails
                .lock()
                .map_err(|_| invalid())?
                .push(email.clone());
            Ok(())
        })
    }
}
pub struct SmtpSender {
    transport: AsyncSmtpTransport<Tokio1Executor>,
    from: String,
}
impl From<crate::smtp::AccountMail> for SmtpSender {
    fn from(mail: crate::smtp::AccountMail) -> Self {
        Self {
            transport: mail.transport,
            from: mail.from.to_string(),
        }
    }
}
impl SmtpSender {
    /// Uses the portal mail sender when the dedicated SMTP sender is unset.
    pub fn configured() -> Result<Self> {
        Self::configured_from_lookup(|key| std::env::var(key), None)
    }

    /// Uses the portal mail sender when the notification sender override is unset.
    pub fn configured_with_portal_sender() -> Result<Self> {
        Self::configured_from_lookup(|key| std::env::var(key), Some("OTERYN_MAIL_FROM"))
    }

    fn configured_from_lookup(
        get: impl Fn(&str) -> std::result::Result<String, std::env::VarError>,
        fallback: Option<&str>,
    ) -> Result<Self> {
        Self::new(
            &get("OTERYN_SMTP_HOST")?,
            get("OTERYN_SMTP_USERNAME")?,
            get("OTERYN_SMTP_PASSWORD")?,
            match (get("OTERYN_SMTP_FROM"), fallback) {
                (Err(std::env::VarError::NotPresent), Some(fallback)) => get(fallback)?,
                (sender, _) => sender?,
            },
        )
    }

    /// Uses the shared TLS/port policy with certificate validation.
    pub fn new(host: &str, username: String, password: String, from: String) -> Result<Self> {
        let _: lettre::message::Mailbox = from.parse()?;
        Ok(Self {
            transport: crate::smtp::transport(host, username, password)?,
            from,
        })
    }
}
impl EmailSender for SmtpSender {
    fn send<'a>(&'a self, email: &'a Email) -> NotifyFuture<'a, ()> {
        Box::pin(async move {
            self.transport
                .send(smtp_message(&self.from, email)?)
                .await?;
            Ok(())
        })
    }
}
#[derive(Debug)]
pub struct Notifications {
    pub pool: PgPool,
    pub accounts: Arc<dyn AccountState>,
    pub unsubscribe: Unsubscribe,
}
impl Notifications {
    async fn account(&self, id: Uuid) -> Result<Account> {
        self.accounts.active_verified(id).await?.ok_or_else(invalid)
    }
    async fn account_in(&self, tx: &mut Transaction<'_, Postgres>, id: Uuid) -> Result<Account> {
        self.accounts
            .active_verified_in(tx, id)
            .await?
            .ok_or_else(invalid)
    }
    /// Missing optional preferences mean email off. Portal is on for categories that support it.
    pub async fn preference(&self, account: Uuid, category: Category) -> Result<(bool, bool)> {
        self.account(account).await?;
        if category == Category::Security {
            return Ok((true, true));
        }
        let value = outbox::query_as("SELECT email_enabled,portal_enabled FROM account_notification_prefs WHERE account_id=$1 AND category=$2")
            .bind(account).bind(category.as_str()).fetch_optional(&self.pool).await?;
        Ok(value.unwrap_or((false, !category.email_only())))
    }
    pub async fn preferences(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        account: Uuid,
        category: Category,
        email: bool,
        portal: bool,
    ) -> Result<()> {
        self.account_in(tx, account).await?;
        if category == Category::Security && (!email || !portal) {
            return Err(invalid());
        }
        if category.email_only() && portal {
            return Err(invalid());
        }
        outbox::query("INSERT INTO account_notification_prefs(account_id,category,email_enabled,portal_enabled) VALUES($1,$2,$3,$4) ON CONFLICT(account_id,category) DO UPDATE SET email_enabled=$3,portal_enabled=$4,updated_at=clock_timestamp() WHERE (account_notification_prefs.email_enabled,account_notification_prefs.portal_enabled) IS DISTINCT FROM ($3,$4)")
            .bind(account).bind(category.as_str()).bind(email).bind(portal).execute(&mut **tx).await?;
        Ok(())
    }
    /// Caller owns commit/rollback. Retry with the returned ID, never a second enqueue.
    /// Journal reminders carry an opaque intent ID. They deduplicate by account and
    /// intent, returning None on replay, and keep journal details in the signed-in portal.
    pub async fn enqueue(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        account: Uuid,
        template: &EmailTemplate,
    ) -> Result<Option<Uuid>> {
        let reminder = match template {
            EmailTemplate::JournalReminder { intent } if intent.is_nil() => return Err(invalid()),
            EmailTemplate::JournalReminder { intent } => Some(*intent),
            _ => None,
        };
        let state = self.account_in(tx, account).await?;
        let _: lettre::message::Mailbox = state.email.parse()?;
        let category = template.category();
        let pref: Option<(bool,bool)> = outbox::query_as("SELECT email_enabled,portal_enabled FROM account_notification_prefs WHERE account_id=$1 AND category=$2").bind(account).bind(category.as_str()).fetch_optional(&mut **tx).await?;
        let (email, portal) = if category == Category::Security {
            (true, true)
        } else {
            pref.unwrap_or((false, !category.email_only()))
        };
        let email_only =
            category.email_only() || matches!(template, EmailTemplate::Newsletter { .. });
        if email_only && !email {
            return Ok(None);
        }
        let now = OffsetDateTime::now_utc();
        let unsubscribe = match (email, category) {
            (false, _) | (true, Category::Security) => None,
            (true, Category::News) => Some(self.unsubscribe.news_link(
                account,
                state.locale,
                now.unix_timestamp(),
            )?),
            (true, category) => Some(self.unsubscribe.link(
                account,
                category,
                now.unix_timestamp(),
            )?),
        };
        let rendered = template.render_for_delivery(state.locale, unsubscribe.as_deref())?;
        if portal && !email_only {
            outbox::query(
                "INSERT INTO notifications(account_id,category,subject,body) VALUES($1,$2,$3,$4)",
            )
            .bind(account)
            .bind(category.as_str())
            .bind(&rendered.subject)
            .bind(&rendered.text)
            .execute(&mut **tx)
            .await?;
        }
        if !email {
            return Ok(None);
        }
        let id: Option<Uuid> = outbox::query_scalar(
            "INSERT INTO email_outbox
                 (account_id,category,recipient,subject,text_body,html_body,unsubscribe_url,template_kind,journal_reminder_intent)
             VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9)
             ON CONFLICT (account_id,journal_reminder_intent) WHERE journal_reminder_intent IS NOT NULL DO NOTHING
             RETURNING id",
        )
        .bind(account)
        .bind(category.as_str())
        .bind(state.email)
        .bind(rendered.subject)
        .bind(rendered.text)
        .bind(rendered.html)
        .bind(unsubscribe)
        .bind(template.kind())
        .bind(reminder)
        .fetch_optional(&mut **tx)
        .await?;
        let Some(id) = id else {
            return Ok(None);
        };
        outbox::enqueue(
            tx,
            EMAIL_JOB,
            &serde_json::to_string(&id.to_string())?,
            &id.to_string(),
            now,
            5,
        )
        .await?;
        Ok(Some(id))
    }
    /// HTTP adapters must invoke only for a confirmed browser POST or a one-click POST.
    pub async fn unsubscribe(&self, tx: &mut Transaction<'_, Postgres>, token: &str) -> Result<()> {
        let (account, category) = self
            .unsubscribe
            .verify(token, OffsetDateTime::now_utc().unix_timestamp())?;
        // The signed link authorizes withdrawal of existing consent even when
        // the account cannot sign in.
        outbox::query(
            "UPDATE account_notification_prefs SET email_enabled=false,updated_at=clock_timestamp()
             WHERE account_id=$1 AND category=$2 AND email_enabled",
        )
        .bind(account)
        .bind(category.as_str())
        .execute(&mut **tx)
        .await?;
        Ok(())
    }
    pub async fn list(
        &self,
        account: Uuid,
        unread_only: bool,
        limit: i64,
    ) -> Result<Vec<Notification>> {
        Self::list_for(
            &self.pool,
            self.accounts.as_ref(),
            account,
            unread_only,
            limit,
        )
        .await
    }

    /// Read portal notifications without configuring email delivery or unsubscribe links.
    pub async fn list_for(
        pool: &PgPool,
        accounts: &dyn AccountState,
        account: Uuid,
        unread_only: bool,
        limit: i64,
    ) -> Result<Vec<Notification>> {
        accounts
            .active_verified(account)
            .await?
            .ok_or_else(invalid)?;
        if !(1..=100).contains(&limit) {
            return Err(invalid());
        }
        let rows: Vec<(Uuid,String,String,Option<OffsetDateTime>)> = outbox::query_as("SELECT id,subject,body,read_at FROM notifications WHERE account_id=$1 AND (NOT $2 OR read_at IS NULL) ORDER BY created_at DESC,id DESC LIMIT $3").bind(account).bind(unread_only).bind(limit).fetch_all(pool).await?;
        Ok(rows
            .into_iter()
            .map(|(id, subject, body, read_at)| Notification {
                id,
                subject,
                body,
                read_at,
            })
            .collect())
    }
    pub async fn mark_read(&self, account: Uuid, id: Uuid, read: bool) -> Result<bool> {
        self.account(account).await?;
        Ok(outbox::query("UPDATE notifications SET read_at=CASE WHEN $3 THEN now() ELSE NULL END,updated_at=now() WHERE id=$1 AND account_id=$2").bind(id).bind(account).bind(read).execute(&self.pool).await?.rows_affected()==1)
    }
    async fn suppress_reminder(&self, id: Uuid) -> Result<()> {
        outbox::query(
            "UPDATE email_outbox SET journal_reminder_suppressed_at=now(),updated_at=now()
             WHERE id=$1 AND journal_reminder_suppressed_at IS NULL AND delivered_at IS NULL",
        )
        .bind(id)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Called by a lease-renewing worker. SMTP is at least once after a process crash.
    pub async fn deliver(&self, job: &outbox::Job, sender: &dyn EmailSender) -> Result<()> {
        self.deliver_checked(job, sender, NewsVerifier::Local(&self.unsubscribe))
            .await
    }

    async fn deliver_checked(
        &self,
        job: &outbox::Job,
        sender: &dyn EmailSender,
        news: NewsVerifier<'_>,
    ) -> Result<()> {
        if job.kind != EMAIL_JOB {
            return Err(invalid());
        }
        let id = Uuid::parse_str(&serde_json::from_str::<String>(&job.payload)?)?;
        type EmailRow = (
            Uuid,
            String,
            String,
            String,
            String,
            String,
            Option<String>,
            bool,
            Option<Uuid>,
        );
        let (account, category, recipient, subject, text, html, unsubscribe, finished, reminder): EmailRow =
            outbox::query_as(
                "SELECT account_id,category,recipient,subject,text_body,html_body,unsubscribe_url,
                        delivered_at IS NOT NULL OR journal_reminder_suppressed_at IS NOT NULL,
                        journal_reminder_intent
                 FROM email_outbox WHERE id=$1",
            )
            .bind(id)
            .fetch_one(&self.pool)
            .await?;
        if finished {
            return Ok(());
        }
        let category = Category::parse(&category)?;
        let email = Email {
            id,
            recipient,
            subject,
            text,
            html,
            unsubscribe,
        };
        if category == Category::Operational {
            return crate::operational::deliver(&self.pool, job.id, account, &email, sender).await;
        }
        if let Some(intent) = reminder
            && !self
                .accounts
                .journal_reminder_eligible(account, intent)
                .await?
        {
            return self.suppress_reminder(id).await;
        }
        let state = self.accounts.recipient(account, category).await;
        let (tx, enabled) = if category == Category::Security {
            (
                None,
                crate::money_events::payment_delivery(&self.pool, id).await?,
            )
        } else {
            // Keep the consent lock through SMTP so withdrawal and dispatch
            // cannot pass each other. Forum also locks the thread subscription.
            let mut tx = self.pool.begin().await?;
            oteryn_db::mutation_budget(&mut tx).await?;
            let enabled = if category == Category::Forum {
                crate::forum::deliverable(&mut tx, id).await?
            } else {
                let enabled: Option<bool> = outbox::query_scalar(
                    "SELECT email_enabled FROM account_notification_prefs
                     WHERE account_id=$1 AND category=$2 FOR SHARE",
                )
                .bind(account)
                .bind(category.as_str())
                .fetch_optional(&mut *tx)
                .await?;
                enabled == Some(true)
            };
            (Some(tx), enabled)
        };
        if category == Category::Forum && !enabled {
            return Ok(());
        }
        let state = state?.ok_or_else(invalid)?;
        if state.email != email.recipient {
            return Err(invalid());
        }
        if !enabled {
            drop(tx);
            if reminder.is_some() {
                return self.suppress_reminder(id).await;
            }
            return Ok(());
        }
        // The consent row stays share-locked while the serving portal checks
        // the link, so a withdrawal cannot pass the check and the dispatch.
        if category == Category::News
            && !news
                .accepts(
                    email.unsubscribe.as_deref(),
                    account,
                    OffsetDateTime::now_utc().unix_timestamp(),
                )
                .await?
        {
            return match news {
                NewsVerifier::Local(_) => Ok(()),
                NewsVerifier::Serving(_) => Err(InvalidLink.into()),
            };
        }
        let delivered = outbox::query(
            "UPDATE email_outbox SET delivered_at=statement_timestamp(),updated_at=statement_timestamp()
             WHERE id=$1",
        )
        .bind(id);
        if let Some(mut tx) = tx {
            tokio::time::timeout(Duration::from_secs(10), sender.send(&email)).await??;
            delivered.execute(&mut *tx).await?;
            tx.commit().await?;
        } else {
            sender.send(&email).await?;
            delivered.execute(&self.pool).await?;
        }
        Ok(())
    }
}
#[derive(Debug)]
pub struct Notification {
    pub id: Uuid,
    pub subject: String,
    pub body: String,
    pub read_at: Option<OffsetDateTime>,
}

/// Adapter state for worker registration, with an explicit account-state provider.
#[derive(Debug)]
pub struct Delivery {
    notifications: Notifications,
    pub sender: Arc<dyn EmailSender>,
    news_endpoint: Option<NewsEndpoint>,
}

/// How long after enqueueing a News email may wait for the serving portal's
/// unsubscribe probe without using its attempts.
pub const NEWS_DEFERRAL_HOURS: i32 = 24;

/// What the worker does with a claimed email job after a delivery attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dispatch {
    /// Sent, or finished without sending.
    Complete,
    /// The serving portal does not answer the unsubscribe probe yet; within
    /// [`NEWS_DEFERRAL_HOURS`] of enqueueing, keep the job queued without
    /// using an attempt.
    Deferred,
    /// The serving portal still does not answer the probe after
    /// [`NEWS_DEFERRAL_HOURS`]; the attempt counts under the normal retry limit.
    Unserved,
    /// The stored News link can never be honoured; stop retrying.
    Rejected,
}

impl Delivery {
    /// `unsubscribe_url` is the configured portal unsubscribe route. Without
    /// one, News emails stay queued under the normal retry limit; a set but
    /// unusable one is a configuration error.
    pub fn new(
        notifications: Notifications,
        sender: Arc<dyn EmailSender>,
        unsubscribe_url: Option<&str>,
    ) -> Result<Self> {
        Ok(Self {
            notifications,
            sender,
            news_endpoint: unsubscribe_url.map(NewsEndpoint::new).transpose()?,
        })
    }

    pub async fn deliver(&self, job: &outbox::Job) -> Result<Dispatch> {
        match self
            .notifications
            .deliver_checked(
                job,
                self.sender.as_ref(),
                NewsVerifier::Serving(self.news_endpoint.as_ref()),
            )
            .await
        {
            Ok(()) => Ok(Dispatch::Complete),
            Err(error) if error.is::<NotServing>() => {
                // Deferral is for a rollout window, not a portal that never
                // mounts the route: past it the job uses its attempts.
                let fresh: bool = outbox::query_scalar(
                    "SELECT created_at>clock_timestamp()-make_interval(hours=>$2) FROM outbox WHERE id=$1",
                )
                .bind(job.id)
                .bind(NEWS_DEFERRAL_HOURS)
                .fetch_one(&self.notifications.pool)
                .await?;
                Ok(if fresh {
                    Dispatch::Deferred
                } else {
                    Dispatch::Unserved
                })
            }
            Err(error) if error.is::<InvalidLink>() => Ok(Dispatch::Rejected),
            Err(error) => Err(error),
        }
    }
}

pub(crate) fn translate(locale: Locale, key: &str) -> Result<String> {
    translate_with_args(locale, key, None)
}

pub(crate) fn translate_with_args(
    locale: Locale,
    key: &str,
    args: Option<&fluent_bundle::FluentArgs<'_>>,
) -> Result<String> {
    use fluent_bundle::{FluentBundle, FluentResource};
    let (language, source) = match locale {
        Locale::Pl => ("pl", include_str!("../locales/pl.ftl")),
        Locale::En => ("en", include_str!("../locales/en.ftl")),
    };
    let mut bundle = FluentBundle::new(vec![language.parse::<unic_langid::LanguageIdentifier>()?]);
    let resource = FluentResource::try_new(source.to_owned()).map_err(|_| invalid())?;
    bundle.add_resource(resource).map_err(|_| invalid())?;
    let message = bundle
        .get_message(key)
        .and_then(|m| m.value())
        .ok_or_else(invalid)?;
    let mut errors = Vec::new();
    let value = bundle
        .format_pattern(message, args, &mut errors)
        .into_owned();
    if !errors.is_empty() {
        return Err(invalid());
    }
    Ok(value)
}

impl std::fmt::Debug for SmtpSender {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SmtpSender { redacted }")
    }
}

fn smtp_message(from: &str, email: &Email) -> Result<Message> {
    let mut builder = Message::builder()
        .from(from.parse()?)
        .to(email.recipient.parse()?)
        .subject(&email.subject)
        .message_id(Some(format!("<{}@notify.oteryn.invalid>", email.id)));
    if let Some(url) = &email.unsubscribe {
        builder = builder
            .raw_header(header::HeaderValue::new(
                header::HeaderName::new_from_ascii_str("List-Unsubscribe"),
                format!("<{url}>"),
            ))
            .raw_header(header::HeaderValue::new(
                header::HeaderName::new_from_ascii_str("List-Unsubscribe-Post"),
                "List-Unsubscribe=One-Click".into(),
            ));
    }
    Ok(builder.multipart(MultiPart::alternative_plain_html(
        email.text.clone(),
        email.html.clone(),
    ))?)
}
#[cfg(test)]
mod tests {
    use super::*;

    fn configured_smtp_sender(
        smtp_from: Option<&str>,
        mail_from: Option<&str>,
    ) -> Result<SmtpSender> {
        SmtpSender::configured_from_lookup(
            |key| {
                match key {
                    "OTERYN_SMTP_HOST" => Some("smtp.example.invalid"),
                    "OTERYN_SMTP_USERNAME" | "OTERYN_SMTP_PASSWORD" => Some("fixture"),
                    "OTERYN_SMTP_FROM" => smtp_from,
                    "OTERYN_MAIL_FROM" => mail_from,
                    _ => None,
                }
                .map(str::to_owned)
                .ok_or(std::env::VarError::NotPresent)
            },
            Some("OTERYN_MAIL_FROM"),
        )
    }

    #[test]
    fn smtp_sender_uses_portal_mail_sender_when_override_is_absent() -> Result<()> {
        let mail_from = "portal@example.invalid";
        let smtp_from = "notifications@example.invalid";
        assert_eq!(
            configured_smtp_sender(None, Some(mail_from))?.from,
            mail_from
        );
        assert_eq!(
            configured_smtp_sender(Some(smtp_from), Some(mail_from))?.from,
            smtp_from
        );
        Ok(())
    }

    #[test]
    fn smtp_sender_refuses_missing_or_invalid_sender() {
        assert!(configured_smtp_sender(None, None).is_err());
        assert!(configured_smtp_sender(None, Some("invalid address")).is_err());
        for invalid in ["", "invalid address"] {
            assert!(configured_smtp_sender(Some(invalid), Some("portal@example.invalid")).is_err());
        }
    }

    #[test]
    fn newsletter_formats_both_parts() -> Result<()> {
        let template = EmailTemplate::Newsletter {
            title: "Newsletter".into(),
            body: "Line one\nLine <two>".into(),
        };
        let link = "https://portal.example.invalid/en/unsubscribe?token=fixture";
        for (locale, language, label) in [
            (Locale::Pl, "pl", "Wypisz się z newslettera"),
            (Locale::En, "en", "Unsubscribe from the newsletter"),
        ] {
            let rendered = template.render_for_delivery(locale, Some(link))?;
            assert!(rendered.text.contains(&format!("{label}: {link}")));
            assert!(rendered.html.contains(&format!("lang=\"{language}\"")));
            assert!(
                rendered
                    .html
                    .contains(&format!("<a href=\"{link}\">{label}</a>"))
            );
            assert!(rendered.html.contains("Line one<br>Line "));
            assert!(!rendered.html.contains("<two>"));
        }
        Ok(())
    }

    #[test]
    fn smtp_sender_uses_portal_sender_only_when_override_is_absent() -> Result<()> {
        use std::env::VarError;

        let configured = |override_sender: Option<&str>, portal_sender: Option<&str>, fallback| {
            SmtpSender::configured_from_lookup(
                |key| {
                    match key {
                        "OTERYN_SMTP_HOST" => Some("smtp.example.test"),
                        "OTERYN_SMTP_USERNAME" | "OTERYN_SMTP_PASSWORD" => Some("fixture"),
                        "OTERYN_SMTP_FROM" => override_sender,
                        "OTERYN_MAIL_FROM" => portal_sender,
                        _ => None,
                    }
                    .map(str::to_owned)
                    .ok_or(VarError::NotPresent)
                },
                fallback,
            )
        };
        let fallback = Some("OTERYN_MAIL_FROM");
        let portal = "portal@example.test";
        let override_sender = "security@example.test";
        assert_eq!(configured(None, Some(portal), fallback)?.from, portal);
        assert_eq!(
            configured(Some(override_sender), Some(portal), fallback)?.from,
            override_sender
        );
        assert_eq!(
            configured(Some(override_sender), None, fallback)?.from,
            override_sender
        );
        assert!(configured(None, Some(portal), None).is_err());
        assert!(configured(None, None, fallback).is_err());
        assert!(configured(None, Some("invalid sender"), fallback).is_err());
        for invalid in ["", "invalid sender"] {
            assert!(configured(Some(invalid), Some(portal), fallback).is_err());
        }
        Ok(())
    }

    #[test]
    fn smtp_headers_and_multipart() -> Result<()> {
        let mut email = Email {
            id: Uuid::now_v7(),
            recipient: "recipient@example.invalid".into(),
            subject: "News".into(),
            text: "Hello".into(),
            html: "<p>Hello</p>".into(),
            unsubscribe: Some("https://portal.example.invalid/unsubscribe?token=signed".into()),
        };
        let raw = String::from_utf8(smtp_message("sender@example.invalid", &email)?.formatted())?;
        assert!(raw.contains("List-Unsubscribe: <https://"));
        assert!(raw.contains("List-Unsubscribe-Post: List-Unsubscribe=One-Click"));
        assert!(raw.contains("multipart/alternative"));
        assert!(raw.contains("text/plain"));
        assert!(raw.contains("text/html"));
        email.unsubscribe = None;
        let raw = String::from_utf8(smtp_message("sender@example.invalid", &email)?.formatted())?;
        assert!(!raw.contains("List-Unsubscribe"));
        email.recipient = "invalid address".into();
        assert!(smtp_message("sender@example.invalid", &email).is_err());
        Ok(())
    }
}

#[cfg(test)]
mod reminder_tests {
    use super::*;

    #[derive(Debug)]
    struct ReminderAccounts(Option<(Uuid, Uuid)>);

    impl AccountState for ReminderAccounts {
        fn active_verified(&self, _: Uuid) -> NotifyFuture<'_, Option<Account>> {
            Box::pin(async {
                Ok(Some(Account {
                    email: "reader@example.invalid".into(),
                    locale: Locale::En,
                }))
            })
        }

        fn journal_reminder_eligible(&self, account: Uuid, intent: Uuid) -> NotifyFuture<'_, bool> {
            Box::pin(async move { Ok(self.0 == Some((account, intent))) })
        }
    }

    async fn enqueue(service: &Notifications, account: Uuid, intent: Uuid) -> Result<Option<Uuid>> {
        let mut tx = service.pool.begin().await?;
        let id = service
            .enqueue(&mut tx, account, &EmailTemplate::JournalReminder { intent })
            .await?;
        tx.commit().await?;
        Ok(id)
    }

    async fn exercise(pool: PgPool) -> Result<()> {
        let (account, eligible, stale, opted_out) = (
            Uuid::now_v7(),
            Uuid::now_v7(),
            Uuid::now_v7(),
            Uuid::now_v7(),
        );
        let service = Notifications {
            pool,
            accounts: Arc::new(ReminderAccounts(Some((account, eligible)))),
            unsubscribe: Unsubscribe::new(
                vec![42; 32],
                "https://portal.example.invalid/unsubscribe".into(),
            )?,
        };

        let mut tx = service.pool.begin().await?;
        for category in [Category::News, Category::Support] {
            service
                .preferences(&mut tx, account, category, true, false)
                .await?;
        }
        tx.commit().await?;
        assert_eq!(
            service
                .preference(account, Category::JournalReminder)
                .await?,
            (false, false)
        );
        assert!(enqueue(&service, account, eligible).await?.is_none());
        assert_eq!(outbox::counts(&service.pool).await?.pending, 0);

        let mut tx = service.pool.begin().await?;
        assert!(
            service
                .preferences(&mut tx, account, Category::JournalReminder, true, true)
                .await
                .is_err()
        );
        service
            .preferences(&mut tx, account, Category::JournalReminder, true, false)
            .await?;
        for category in [Category::News, Category::Support] {
            service
                .preferences(&mut tx, account, category, false, false)
                .await?;
        }
        assert!(
            service
                .enqueue(
                    &mut tx,
                    account,
                    &EmailTemplate::JournalReminder {
                        intent: Uuid::nil()
                    }
                )
                .await
                .is_err()
        );
        tx.commit().await?;

        let mut tx = service.pool.begin().await?;
        assert!(
            service
                .enqueue(
                    &mut tx,
                    account,
                    &EmailTemplate::JournalReminder { intent: eligible }
                )
                .await?
                .is_some()
        );
        tx.rollback().await?;
        assert_eq!(outbox::counts(&service.pool).await?.pending, 0);

        let (first, second) = tokio::join!(
            enqueue(&service, account, eligible),
            enqueue(&service, account, eligible)
        );
        let mail = match (first?, second?) {
            (Some(id), None) | (None, Some(id)) => id,
            _ => return Err("exactly one concurrent enqueue must insert".into()),
        };
        assert_eq!(outbox::counts(&service.pool).await?.pending, 1);
        assert!(service.list(account, false, 10).await?.is_empty());

        let capture = CaptureSender::default();
        let mut jobs = outbox::claim(&service.pool, 1, 60).await?;
        let job = jobs.pop().ok_or("missing reminder job")?;
        service.deliver(&job, &capture).await?;
        service.deliver(&job, &capture).await?;
        outbox::finish(&service.pool, &job, None, false).await?;
        {
            let emails = capture.emails.lock().map_err(|_| invalid())?;
            assert_eq!(emails.len(), 1);
            assert_eq!(emails[0].id, mail);
            assert_eq!(emails[0].recipient, "reader@example.invalid");
            assert!(emails[0].text.contains("Sign in"));
            assert!(!emails[0].text.contains(&eligible.to_string()));
            assert!(!emails[0].html.contains(&eligible.to_string()));
        }
        assert!(enqueue(&service, account, eligible).await?.is_none());

        assert!(enqueue(&service, account, stale).await?.is_some());
        let mut jobs = outbox::claim(&service.pool, 1, 60).await?;
        let stale_job = jobs.pop().ok_or("missing stale reminder job")?;
        service.deliver(&stale_job, &capture).await?;
        let recovered_authority = Notifications {
            pool: service.pool.clone(),
            accounts: Arc::new(ReminderAccounts(Some((account, stale)))),
            unsubscribe: service.unsubscribe.clone(),
        };
        recovered_authority.deliver(&stale_job, &capture).await?;
        outbox::finish(&service.pool, &stale_job, None, false).await?;

        assert!(enqueue(&service, account, opted_out).await?.is_some());
        let token = service
            .unsubscribe
            .token(account, Category::JournalReminder, i64::MAX)?;
        let mut tx = service.pool.begin().await?;
        service.unsubscribe(&mut tx, &token).await?;
        tx.commit().await?;
        assert_eq!(
            service
                .preference(account, Category::JournalReminder)
                .await?,
            (false, false)
        );
        let delivery = Notifications {
            accounts: Arc::new(ReminderAccounts(Some((account, opted_out)))),
            ..service
        };
        let mut jobs = outbox::claim(&delivery.pool, 1, 60).await?;
        let opted_out_job = jobs.pop().ok_or("missing opted-out reminder job")?;
        delivery.deliver(&opted_out_job, &capture).await?;
        let mut tx = delivery.pool.begin().await?;
        delivery
            .preferences(&mut tx, account, Category::JournalReminder, true, false)
            .await?;
        tx.commit().await?;
        delivery.deliver(&opted_out_job, &capture).await?;
        outbox::finish(&delivery.pool, &opted_out_job, None, false).await?;
        assert_eq!(capture.emails.lock().map_err(|_| invalid())?.len(), 1);
        Ok(())
    }

    async fn with_database(test: impl AsyncFnOnce(PgPool) -> Result<()>) -> Result<()> {
        let Ok(url) = std::env::var("PORTAL_TEST_DATABASE_URL") else {
            eprintln!("SKIPPED PostgreSQL test: PORTAL_TEST_DATABASE_URL is unset");
            return Ok(());
        };
        let admin = outbox::PgPoolOptions::new().connect(&url).await?;
        let schema = format!("notify_{}", Uuid::now_v7().simple());
        outbox::query(outbox::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
            .execute(&admin)
            .await?;
        let path = schema.clone();
        let pool = outbox::PgPoolOptions::new()
            .after_connect(move |connection, _| {
                let path = path.clone();
                Box::pin(async move {
                    outbox::query("SELECT set_config('search_path',$1,false)")
                        .bind(path)
                        .execute(connection)
                        .await?;
                    Ok(())
                })
            })
            .connect(&url)
            .await?;
        let result = async {
            oteryn_db::migrate(&pool).await?;
            test(pool.clone()).await
        }
        .await;
        pool.close().await;
        oteryn_db::test_support::drop_fixture_schema(&admin, &schema).await?;
        result
    }

    #[tokio::test]
    async fn reminder_consent_deduplication_and_delivery() -> Result<()> {
        with_database(exercise).await
    }

    #[tokio::test]
    async fn suspended_account_can_withdraw_signed_news_and_forum_consent() -> Result<()> {
        with_database(async |pool| {
            let account = Uuid::now_v7();
            outbox::query(
                "INSERT INTO accounts(id,email,password_hash,status,locale,email_verified_at)
                 VALUES($1,'suspended@example.invalid','fixture','suspended','en',now())",
            )
            .bind(account)
            .execute(&pool)
            .await?;
            outbox::query(
                "INSERT INTO account_notification_prefs(account_id,category,email_enabled,portal_enabled)
                 VALUES($1,'news',true,true),($1,'forum',true,false)",
            )
            .bind(account)
            .execute(&pool)
            .await?;
            let service = Notifications {
                pool,
                accounts: Arc::new(DenyAccounts),
                unsubscribe: Unsubscribe::new(
                    vec![42; 32],
                    "https://portal.example.invalid/unsubscribe".into(),
                )?,
            };
            let fresh = OffsetDateTime::now_utc().unix_timestamp() + 60;
            let news = service.unsubscribe.token(account, Category::News, fresh)?;
            let forum = service.unsubscribe.token(account, Category::Forum, fresh)?;
            let expired_forum = service.unsubscribe.token(account, Category::Forum, 1)?;
            let mut tx = service.pool.begin().await?;
            assert!(service.unsubscribe(&mut tx, &format!("{news}0")).await.is_err());
            assert!(service.unsubscribe(&mut tx, &expired_forum).await.is_err());
            let enabled: Vec<String> = outbox::query_scalar(
                "SELECT category FROM account_notification_prefs
                 WHERE account_id=$1 AND email_enabled ORDER BY category",
            )
            .bind(account)
            .fetch_all(&mut *tx)
            .await?;
            assert_eq!(enabled, ["forum", "news"]);

            service.unsubscribe(&mut tx, &news).await?;
            let enabled: Vec<String> = outbox::query_scalar(
                "SELECT category FROM account_notification_prefs
                 WHERE account_id=$1 AND email_enabled",
            )
            .bind(account)
            .fetch_all(&mut *tx)
            .await?;
            assert_eq!(enabled, ["forum"]);
            service.unsubscribe(&mut tx, &forum).await?;
            service.unsubscribe(&mut tx, &forum).await?;
            tx.commit().await?;
            let prefs: Vec<(String, bool, bool)> = outbox::query_as(
                "SELECT category,email_enabled,portal_enabled FROM account_notification_prefs
                 WHERE account_id=$1 ORDER BY category",
            )
            .bind(account)
            .fetch_all(&service.pool)
            .await?;
            assert_eq!(prefs, [("forum".into(), false, false), ("news".into(), false, true)]);
            Ok(())
        })
        .await
    }

    #[tokio::test]
    async fn delivery_refuses_an_unusable_unsubscribe_route_at_construction() -> Result<()> {
        let pool = PgPool::connect_lazy("postgres://fixture.invalid/unused")?;
        let delivery = |url: Option<&str>| {
            Delivery::new(
                Notifications {
                    pool: pool.clone(),
                    accounts: Arc::new(DenyAccounts),
                    unsubscribe: Unsubscribe::new(
                        vec![42; 32],
                        "https://portal.example/en/unsubscribe".into(),
                    )?,
                },
                Arc::new(CaptureSender::default()),
                url,
            )
        };
        assert!(delivery(None)?.news_endpoint.is_none());
        assert!(
            delivery(Some("https://portal.example/en/unsubscribe"))?
                .news_endpoint
                .is_some()
        );
        for invalid in [
            "https://portal.example/en/unsubscribe/",
            "https://portal.example/elsewhere",
            "http://portal.example/en/unsubscribe",
        ] {
            assert!(delivery(Some(invalid)).is_err(), "{invalid}");
        }
        Ok(())
    }

    #[test]
    fn unsubscribe_configuration_is_absent_valid_or_refused() {
        let key = || Some("k".repeat(32));
        let url = |value: &str| Some(value.to_owned());
        assert!(matches!(Unsubscribe::if_set(None, None), Ok(None)));
        assert!(matches!(Unsubscribe::if_set(key(), None), Ok(None)));
        assert!(matches!(
            Unsubscribe::if_set(None, url("https://portal.example/en/unsubscribe/")),
            Ok(None)
        ));
        for valid in [
            "https://portal.example/unsubscribe",
            "https://portal.example/en/unsubscribe",
            "https://portal.example/pl/unsubscribe",
        ] {
            assert!(
                matches!(Unsubscribe::if_set(key(), url(valid)), Ok(Some(_))),
                "{valid}"
            );
        }
        for invalid in [
            "https://portal.example/en/unsubscribe/",
            "http://portal.example/en/unsubscribe",
            "https://portal.example/de/unsubscribe",
            "https://user@portal.example/en/unsubscribe",
            "not a url",
        ] {
            assert!(
                Unsubscribe::if_set(key(), url(invalid)).is_err(),
                "{invalid}"
            );
        }
    }

    #[tokio::test]
    async fn news_links_require_a_localized_route_and_expected_signed_target() -> Result<()> {
        let account = Uuid::now_v7();
        let signer =
            Unsubscribe::new(vec![42; 32], "https://portal.example/en/unsubscribe".into())?;
        let rotated =
            Unsubscribe::new(vec![11; 32], "https://portal.example/en/unsubscribe".into())?;
        let valid = signer.news_link(account, Locale::Pl, 100)?;
        let other_category = format!(
            "https://portal.example/pl/unsubscribe?token={}",
            signer.token(account, Category::Support, 101)?,
        );
        let cases = [
            (valid.clone(), true),
            (valid.replace("/pl/unsubscribe", "/unsubscribe"), false),
            (valid.replace("portal.example", "elsewhere.example"), false),
            (valid.replace("https://", "http://"), false),
            (
                valid.replace("/pl/unsubscribe", "/old/../pl/unsubscribe"),
                false,
            ),
            (other_category, false),
            (signer.news_link(Uuid::now_v7(), Locale::En, 100)?, false),
            (rotated.news_link(account, Locale::En, 100)?, false),
            (
                signer.news_link(account, Locale::En, 100 - 30 * 86_400)?,
                false,
            ),
        ];
        for (link, expected) in cases {
            assert_eq!(
                NewsVerifier::Local(&signer)
                    .accepts(Some(&link), account, 100)
                    .await?,
                expected,
            );
        }
        assert!(
            !NewsVerifier::Local(&signer)
                .accepts(None, account, 100)
                .await?
        );
        Ok(())
    }

    #[tokio::test]
    async fn newsletter_delivery_suppresses_expired_unsubscribe_links() -> Result<()> {
        with_database(async |pool| {
            let account = Uuid::now_v7();
            let service = Notifications {
                pool,
                accounts: Arc::new(ReminderAccounts(None)),
                unsubscribe: Unsubscribe::new(
                    vec![42; 32],
                    "https://portal.example.invalid/unsubscribe".into(),
                )?,
            };
            let template = EmailTemplate::Newsletter {
                title: "Newsletter".into(),
                body: "Campaign copy".into(),
            };
            let mut tx = service.pool.begin().await?;
            service
                .preferences(&mut tx, account, Category::News, true, false)
                .await?;
            let fresh = service
                .enqueue(&mut tx, account, &template)
                .await?
                .ok_or("missing fresh mail")?;
            let expired = service
                .enqueue(&mut tx, account, &template)
                .await?
                .ok_or("missing expired mail")?;
            let old = OffsetDateTime::now_utc().unix_timestamp() - 31 * 86_400;
            let old_link = service.unsubscribe.news_link(account, Locale::En, old)?;
            let old_copy = template.render_for_delivery(Locale::En, Some(&old_link))?;
            outbox::query(
                "UPDATE email_outbox SET unsubscribe_url=$2,text_body=$3,html_body=$4 WHERE id=$1",
            )
            .bind(expired)
            .bind(old_link)
            .bind(old_copy.text)
            .bind(old_copy.html)
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;

            let capture = CaptureSender::default();
            let jobs = outbox::claim(&service.pool, 2, 60).await?;
            assert_eq!(jobs.len(), 2);
            for job in &jobs {
                service.deliver(job, &capture).await?;
                service.deliver(job, &capture).await?;
                assert!(outbox::finish(&service.pool, job, None, false).await?);
            }
            let emails = capture.emails.lock().map_err(|_| invalid())?;
            assert_eq!(emails.len(), 1);
            let email = &emails[0];
            assert_eq!(email.id, fresh);
            let link = email
                .unsubscribe
                .as_deref()
                .ok_or("missing unsubscribe link")?;
            assert_eq!(url::Url::parse(link)?.path(), "/en/unsubscribe");
            let (_, token) = link
                .split_once("?token=")
                .ok_or("missing unsubscribe token")?;
            assert_eq!(
                service
                    .unsubscribe
                    .verify(token, OffsetDateTime::now_utc().unix_timestamp())?,
                (account, Category::News),
            );
            assert!(email.text.contains(link));
            assert!(email.html.contains(link));
            Ok(())
        })
        .await
    }

    #[tokio::test]
    async fn serving_delivery_rejects_expired_and_foreign_news_links_without_a_probe() -> Result<()>
    {
        with_database(async |pool| {
            let account = Uuid::now_v7();
            let service = Notifications {
                pool: pool.clone(),
                accounts: Arc::new(ReminderAccounts(None)),
                unsubscribe: Unsubscribe::new(
                    vec![42; 32],
                    "https://portal.example.invalid/unsubscribe".into(),
                )?,
            };
            let template = EmailTemplate::Newsletter {
                title: "Newsletter".into(),
                body: "Campaign copy".into(),
            };
            let now = OffsetDateTime::now_utc().unix_timestamp();
            let links = [
                service
                    .unsubscribe
                    .news_link(account, Locale::En, now - 31 * 86_400)?,
                service
                    .unsubscribe
                    .news_link(account, Locale::En, now)?
                    .replace("portal.example.invalid", "elsewhere.example.invalid"),
            ];
            let mut tx = service.pool.begin().await?;
            service
                .preferences(&mut tx, account, Category::News, true, false)
                .await?;
            for link in &links {
                let id = service
                    .enqueue(&mut tx, account, &template)
                    .await?
                    .ok_or("missing queued mail")?;
                outbox::query("UPDATE email_outbox SET unsubscribe_url=$2 WHERE id=$1")
                    .bind(id)
                    .bind(link)
                    .execute(&mut *tx)
                    .await?;
            }
            tx.commit().await?;
            let capture = Arc::new(CaptureSender::default());
            // The endpoint host does not resolve, so a probe would fail as
            // unavailable instead of rejecting the link.
            let delivery = Delivery::new(
                service,
                capture.clone(),
                Some("https://portal.example.invalid/en/unsubscribe"),
            )?;
            let jobs = outbox::claim(&pool, 2, 60).await?;
            assert_eq!(jobs.len(), links.len());
            for job in &jobs {
                assert_eq!(delivery.deliver(job).await?, Dispatch::Rejected);
            }
            assert!(capture.emails.lock().map_err(|_| invalid())?.is_empty());
            Ok(())
        })
        .await
    }

    #[tokio::test]
    async fn suspended_account_can_withdraw_signed_support_email_consent() -> Result<()> {
        with_database(async |pool| {
            let account = Uuid::now_v7();
            outbox::query("INSERT INTO accounts(id,email,password_hash,status,locale,email_verified_at)
                VALUES($1,'support-test@example.invalid','fixture','suspended','en',now())")
                .bind(account).execute(&pool).await?;
            outbox::query("INSERT INTO account_notification_prefs(account_id,category,email_enabled,portal_enabled)
                VALUES($1,'support',true,true),($1,'news',true,false)")
                .bind(account).execute(&pool).await?;
            let service = Notifications {
                pool,
                accounts: Arc::new(DenyAccounts),
                unsubscribe: Unsubscribe::new(vec![42; 32], "https://portal.example.invalid/unsubscribe".into())?,
            };
            let token = service.unsubscribe.token(account, Category::Support, i64::MAX)?;
            let modified_category = token.replace(":support:", ":news:");
            let mut tx = service.pool.begin().await?;
            assert!(service.unsubscribe(&mut tx, &format!("{token}0")).await.is_err());
            assert!(service.unsubscribe(&mut tx, &modified_category).await.is_err());
            let before: bool = outbox::query_scalar("SELECT email_enabled FROM account_notification_prefs
                WHERE account_id=$1 AND category='support'").bind(account).fetch_one(&mut *tx).await?;
            assert!(before);
            service.unsubscribe(&mut tx, &token).await?;
            service.unsubscribe(&mut tx, &token).await?;
            tx.commit().await?;
            let prefs: Vec<(String, bool, bool)> = outbox::query_as(
                "SELECT category,email_enabled,portal_enabled FROM account_notification_prefs
                 WHERE account_id=$1 ORDER BY category")
                .bind(account).fetch_all(&service.pool).await?;
            assert_eq!(prefs, [("news".into(), true, false), ("support".into(), false, true)]);
            Ok(())
        }).await
    }
}
