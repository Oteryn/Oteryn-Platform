use super::*;
use fluent_bundle::{FluentBundle, FluentResource};
use std::time::Duration;
use tokio::time::{Instant, timeout_at};

const EN: &str = "title = Email security\nassisted = Staff requested a change to your email address. Review the request in your account security settings.\nrecover-title = Recover your email address\nrecover = Use your recovery key to request a new primary email address. You will need to confirm the new address.\ncurrent-email = Current email\nrecovery-key = Recovery key\nconfirm = Confirm your new email address. Without a recovery key the change takes seven days.\nrevert = This was not me: cancel or revert this email change. This link expires after 30 days.\nemail = New email\nrepeat = Repeat email\npassword = Current password\nproof = MFA code or recovery key\nrecovery = Use recovery key\nbackup = Set backup email\nbackup-confirmed = Backup email confirmed.\nbackup-removed = Backup email removed.\nsubmit = Continue\nfailed = Request refused or invalid input.\nrequested = Check your new email address for the confirmation link. We will send a cancellation link to the current address.\nconfirmed = Address confirmed. The change will take effect after the waiting period.\nchanged = Email updated. Sign in again. Trading and email changes are blocked for 72 hours. To change your primary address again, wait until the revert link expires.\ncancelled = Email change cancelled.\nreverted = Email change reverted. Sign in again.\n";
const PL: &str = "title = Bezpieczeństwo adresu e-mail\nassisted = Zespół pomocy zlecił zmianę Twojego adresu e-mail. Sprawdź wniosek w ustawieniach bezpieczeństwa konta.\nrecover-title = Odzyskaj adres e-mail\nrecover = Użyj klucza odzyskiwania, aby zmienić główny adres e-mail. Potwierdź nowy adres, aby dokończyć zmianę.\ncurrent-email = Obecny adres e-mail\nrecovery-key = Klucz odzyskiwania\nconfirm = Potwierdź nowy adres e-mail. Bez klucza odzyskiwania zmiana nastąpi po siedmiu dniach.\nrevert = To nie ja: anuluj lub cofnij zmianę adresu e-mail. Link wygasa po 30 dniach.\nemail = Nowy adres e-mail\nrepeat = Powtórz adres e-mail\npassword = Obecne hasło\nproof = Kod 2FA lub klucz odzyskiwania\nrecovery = Użyj klucza odzyskiwania\nbackup = Ustaw zapasowy e-mail\nbackup-confirmed = Zapasowy adres e-mail został potwierdzony.\nbackup-removed = Zapasowy adres e-mail został usunięty.\nsubmit = Kontynuuj\nfailed = Odmowa lub nieprawidłowe dane.\nrequested = Sprawdź nowy adres e-mail, aby potwierdzić zmianę. Link do anulowania wyślemy na obecny adres.\nconfirmed = Adres potwierdzony. Zmiana nastąpi po okresie oczekiwania.\nchanged = E-mail zmieniony. Zaloguj się ponownie. Handel i zmiany adresu są zablokowane przez 72 godziny. Aby ponownie zmienić główny adres, poczekaj, aż link do cofnięcia zmiany wygaśnie.\ncancelled = Zmiana adresu anulowana.\nreverted = Zmiana adresu cofnięta. Zaloguj się ponownie.\n";
pub fn text(locale: &str, key: &str) -> Result<String, sqlx::Error> {
    let invalid = || sqlx::Error::Protocol("email translation unavailable".into());
    let source = match locale {
        "en" => EN,
        "pl" => PL,
        _ => return Err(invalid()),
    };
    let resource = FluentResource::try_new(source.to_owned()).map_err(|_| invalid())?;
    let lang = locale
        .parse::<unic_langid::LanguageIdentifier>()
        .map_err(|_| invalid())?;
    let mut bundle = FluentBundle::new(vec![lang]);
    bundle.add_resource(resource).map_err(|_| invalid())?;
    let pattern = bundle
        .get_message(key)
        .and_then(|m| m.value())
        .ok_or_else(invalid)?;
    let mut errors = Vec::new();
    let value = bundle
        .format_pattern(pattern, None, &mut errors)
        .into_owned();
    if !errors.is_empty() {
        return Err(invalid());
    }
    Ok(value)
}
pub(super) async fn enqueue(
    tx: &mut Transaction<'_, Postgres>,
    change: Uuid,
    recipient: &str,
    locale: &str,
    key: &str,
    url: &str,
) -> Result<(), sqlx::Error> {
    let body = format!("{}\n\n{url}", text(locale, key)?);
    sqlx::query("INSERT INTO account_email_change_mail(change_id,recipient,subject,body) VALUES($1,$2,$3,$4)").bind(change).bind(recipient).bind(text(locale,"title")?).bind(body).execute(&mut **tx).await?;
    Ok(())
}

const CONFIRM: &str = "/email-change/confirm/";
const REVERT: &str = "/email-change/revert/";

enum MailLink<'a> {
    OwnerNotice,
    Confirm(&'a str),
    Revert(&'a str),
}

fn token_link(link: &str) -> Option<(&str, MailLink<'_>)> {
    const HTTPS: &str = "https://";
    let (authority, _) = link.strip_prefix(HTTPS)?.split_once('/')?;
    let origin = &link[..HTTPS.len() + authority.len()];
    let path = &link[origin.len()..];
    let (token, kind) = if let Some(token) = path.strip_prefix(CONFIRM) {
        (token, MailLink::Confirm(token))
    } else {
        let token = path.strip_prefix(REVERT)?;
        (token, MailLink::Revert(token))
    };
    (valid_origin(origin) && valid_token(token)).then_some((origin, kind))
}

/// T36's sender is reused; its current account-only recipient policy cannot
/// deliver confirmation or old-address recovery mail. This owns that narrow seam.
pub struct Worker {
    pub service: Service,
    pub sender: Arc<dyn oteryn_notify::EmailSender>,
    pub(super) previous_origin: Option<String>,
}

#[derive(sqlx::FromRow)]
struct PendingMail {
    id: Uuid,
    change_id: Uuid,
    recipient: String,
    subject: String,
    body: String,
    owner_proposal: bool,
    confirmation_usable: bool,
}

impl std::fmt::Debug for Worker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("EmailChangeWorker { redacted }")
    }
}
impl Worker {
    pub fn configured(pool: PgPool) -> Result<Option<Self>, String> {
        if std::env::var("OTERYN_ACCOUNT_EMAIL_CHANGE").as_deref() != Ok("true") {
            return Ok(None);
        }
        let previous_origin = match std::env::var("OTERYN_EMAIL_CHANGE_PREVIOUS_ORIGIN") {
            Ok(origin) if valid_origin(&origin) => Some(origin),
            Err(std::env::VarError::NotPresent) => None,
            _ => return Err("previous email change origin invalid".into()),
        };
        let env = |key| {
            std::env::var(key).map_err(|_| "email delivery configuration unavailable".to_owned())
        };
        let sender = oteryn_notify::SmtpSender::new(
            &env("OTERYN_SMTP_HOST")?,
            env("OTERYN_SMTP_USERNAME")?,
            env("OTERYN_SMTP_PASSWORD")?,
            env("OTERYN_SMTP_FROM")?,
        )
        .map_err(|_| "email delivery configuration invalid".to_owned())?;
        let mfa = crate::mfa::Mfa::configured(pool.clone())
            .map_err(|_| "email security configuration unavailable".to_owned())?;
        Ok(Some(Self {
            service: Service {
                pool,
                enabled: true,
                security: Arc::new(TransactionalSecurity(mfa)),
                origin: env("OTERYN_PUBLIC_ORIGIN")?,
            },
            sender: Arc::new(sender),
            previous_origin,
        }))
    }
    pub async fn tick(&self) -> Result<(), String> {
        if !self.service.ready() {
            return Err("email changes disabled or misconfigured".into());
        }
        // The outbox has 30 seconds for execution and acknowledgement.
        let deadline = Instant::now() + Duration::from_secs(25);
        timeout_at(deadline, self.service.apply_due())
            .await
            .map_err(|_| "email change application deadline exceeded".to_owned())?
            .map_err(|_| "email change application failed".to_owned())?;
        let last_send = deadline - Duration::from_secs(3);
        for _ in 0..100 {
            if Instant::now() >= last_send
                || !timeout_at(deadline, self.deliver_one(last_send))
                    .await
                    .map_err(|_| "email delivery deadline exceeded".to_owned())??
            {
                break;
            }
        }
        Ok(())
    }

    /// At-least-once SMTP with a stable Message-ID. The row lock
    /// prevents concurrent sends while a bounded delivery is in progress.
    async fn deliver_one(&self, last_send: Instant) -> Result<bool, String> {
        let mut tx = self
            .service
            .pool
            .begin()
            .await
            .map_err(|_| "email delivery unavailable".to_owned())?;
        let row: Option<PendingMail> = sqlx::query_as(
            "SELECT m.id,m.change_id,m.recipient,m.subject,m.body,
                    c.initiated_by_staff AND c.owner_approved_at IS NULL AS owner_proposal,
                    c.confirmed_at IS NULL AND c.applied_at IS NULL
                        AND c.expires_at>clock_timestamp() AS confirmation_usable
             FROM account_email_change_mail m JOIN account_email_changes c ON c.id=m.change_id
             WHERE m.delivered_at IS NULL AND m.next_attempt_at<=clock_timestamp()
               AND c.revert_until>clock_timestamp() AND c.cancelled_at IS NULL AND c.reverted_at IS NULL
               AND (NOT c.initiated_by_staff OR c.owner_approved_at IS NOT NULL
                    OR (c.expires_at>clock_timestamp() AND m.recipient=c.old_email))
             ORDER BY m.created_at,m.id LIMIT 1 FOR UPDATE OF m SKIP LOCKED",
        )
        .fetch_optional(&mut *tx)
        .await
        .map_err(|_| "email delivery unavailable".to_owned())?;
        let Some(PendingMail {
            id,
            change_id,
            recipient,
            subject,
            body,
            owner_proposal,
            confirmation_usable,
        }) = row
        else {
            return Ok(false);
        };
        if Instant::now() >= last_send {
            return Ok(false);
        }
        let link = body.rsplit_once("\n\n").and_then(|(message, url)| {
            let (origin, kind) = if owner_proposal {
                (owner_notice_origin(url)?, MailLink::OwnerNotice)
            } else {
                token_link(url)?
            };
            (confirmation_usable || !matches!(kind, MailLink::Confirm(_)))
                .then_some((message, url, origin, kind))
        });
        let Some((message, url, origin, kind)) = link else {
            return Self::discard(tx, id).await;
        };
        let (delivery_url, text) = if origin == self.service.origin {
            (url.to_owned(), body.clone())
        } else if self.previous_origin.as_deref() == Some(origin) {
            // Reconcile only the explicitly configured origin. Before moving
            // a bearer link, bind both its token and recipient to this change.
            if !Self::reconciliation_matches(&mut tx, change_id, &recipient, kind).await? {
                return Self::discard(tx, id).await;
            }
            let url = format!("{}{}", self.service.origin, &url[origin.len()..]);
            let text = format!("{message}\n\n{url}");
            (url, text)
        } else {
            eprintln!("email-change mail deferred: public origin mismatch");
            return Self::finish_delivery(tx, id, Some(&body)).await;
        };
        let escape = |value: &str| {
            value
                .replace('&', "&amp;")
                .replace('<', "&lt;")
                .replace('>', "&gt;")
                .replace('"', "&quot;")
        };
        let html = format!(
            "<p><a href=\"{}\">{}</a></p>",
            escape(&delivery_url),
            escape(message)
        );
        let email = oteryn_notify::Email {
            id,
            recipient,
            subject,
            text,
            html,
            unsubscribe: None,
        };
        let send_deadline = last_send.min(Instant::now() + Duration::from_secs(5));
        let sent = matches!(
            timeout_at(send_deadline, self.sender.send(&email)).await,
            Ok(Ok(()))
        );
        Self::finish_delivery(tx, id, (!sent).then_some(email.text.as_str())).await
    }

    async fn reconciliation_matches(
        tx: &mut Transaction<'_, Postgres>,
        change_id: Uuid,
        recipient: &str,
        kind: MailLink<'_>,
    ) -> Result<bool, String> {
        let (token, confirmation) = match kind {
            MailLink::OwnerNotice => return Ok(true), // Selection already requires the old address.
            MailLink::Confirm(token) => (token, true),
            MailLink::Revert(token) => (token, false),
        };
        sqlx::query_scalar(
            "SELECT CASE WHEN $4 THEN new_email=$2 AND confirmation_hash=$3
                        ELSE old_email=$2 AND revert_hash=$3 END
             FROM account_email_changes WHERE id=$1",
        )
        .bind(change_id)
        .bind(recipient)
        .bind(token_hash(token))
        .bind(confirmation)
        .fetch_one(&mut **tx)
        .await
        .map_err(|_| "email delivery unavailable".to_owned())
    }

    /// Keep invalid or unusable mail distinguishable from a successful send
    /// and erase its token.
    async fn discard(mut tx: Transaction<'_, Postgres>, id: Uuid) -> Result<bool, String> {
        sqlx::query(
            "UPDATE account_email_change_mail
             SET body='', next_attempt_at='infinity', updated_at=clock_timestamp()
             WHERE id=$1",
        )
        .bind(id)
        .execute(&mut *tx)
        .await
        .map_err(|_| "email delivery unavailable".to_owned())?;
        tx.commit()
            .await
            .map_err(|_| "email delivery unavailable".to_owned())?;
        Ok(true)
    }

    async fn finish_delivery(
        mut tx: Transaction<'_, Postgres>,
        id: Uuid,
        retry_body: Option<&str>,
    ) -> Result<bool, String> {
        if let Some(body) = retry_body {
            sqlx::query("UPDATE account_email_change_mail SET body=$2,delivery_attempts=delivery_attempts+1,next_attempt_at=clock_timestamp()+make_interval(secs=>LEAST(3600,30*power(2,LEAST(delivery_attempts,7)))::double precision),updated_at=clock_timestamp() WHERE id=$1").bind(id).bind(body).execute(&mut *tx).await.map_err(|_| "email delivery unavailable".to_owned())?;
        } else {
            sqlx::query("UPDATE account_email_change_mail SET delivered_at=now(),body='',updated_at=now() WHERE id=$1").bind(id).execute(&mut *tx).await.map_err(|_|"email delivery unavailable".to_owned())?;
        }
        tx.commit()
            .await
            .map_err(|_| "email delivery unavailable".to_owned())?;
        Ok(true)
    }
}
fn owner_notice_origin(link: &str) -> Option<&str> {
    for suffix in ["/pl/account/security/email", "/en/account/security/email"] {
        if let Some(origin) = link.strip_suffix(suffix) {
            return valid_origin(origin).then_some(origin);
        }
    }
    None
}

impl oteryn_db::outbox::Cleanup for Worker {
    fn clean(&self) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + '_>> {
        Box::pin(self.tick())
    }
}

#[cfg(test)]
mod tests {
    use super::{owner_notice_origin, text, token_link, valid_origin};

    #[test]
    fn staff_owner_notice_is_localized() -> Result<(), sqlx::Error> {
        let english = text("en", "assisted")?;
        let polish = text("pl", "assisted")?;
        assert!(!english.is_empty());
        assert!(!polish.is_empty());
        assert_ne!(english, polish);
        Ok(())
    }

    #[test]
    fn email_change_readiness_rejects_unusable_link_origins() {
        let origin = "https://portal.example.invalid:8443";
        assert!(valid_origin(origin));
        assert_eq!(
            owner_notice_origin(&format!("{origin}/en/account/security/email")),
            Some(origin)
        );
        for origin in [
            "https://user@portal.example.invalid",
            "https://portal.example.invalid:99999",
            "https://portal.example.invalid/path",
        ] {
            assert!(!valid_origin(origin), "{origin}");
            assert_eq!(
                owner_notice_origin(&format!("{origin}/en/account/security/email")),
                None
            );
        }
    }

    #[test]
    fn owner_notice_links_are_localized_settings_routes_without_tokens() {
        let origin = "https://portal.example.invalid";
        for lang in ["pl", "en"] {
            let url = format!("{origin}/{lang}/account/security/email");
            assert_eq!(owner_notice_origin(&url), Some(origin));
            assert!(token_link(&url).is_none());
        }
        for invalid in [
            "http://portal.example.invalid/en/account/security/email",
            "https://user@portal.example.invalid/en/account/security/email",
            "https://portal.example.invalid/en/account/security/email?return_to=roles",
            "https://portal.example.invalid/en/account/security/email#confirmation",
            "https://portal.example.invalid/de/account/security/email",
        ] {
            assert_eq!(owner_notice_origin(invalid), None);
        }
    }
}
