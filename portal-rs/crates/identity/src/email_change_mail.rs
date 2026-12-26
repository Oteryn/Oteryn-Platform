use super::*;
use fluent_bundle::{FluentBundle, FluentResource};
use std::time::Duration;
use tokio::time::{Instant, timeout_at};

const EN: &str = "title = Email security\nrecover-title = Recover your email address\nrecover = Use your recovery key to request a new primary email address. You will need to confirm the new address. If delivery fails or the link expires, you can retry to the same address with the same key up to three times within 30 days of the first request.\ncurrent-email = Current email\nrecovery-key = Recovery key\nconfirm = Confirm your new email address.\nconfirm-primary = Confirm your new email address. Without a recovery key the change takes seven days.\nconfirm-backup = Confirm your backup email address.\nstaff-notice = Staff proposed changing your primary email address. Sign in to your email settings to review the proposal.\nrevert = This was not me: cancel or revert this email change. This link expires after 30 days.\nemail = New email\nrepeat = Repeat email\npassword = Current password\nproof = MFA code or recovery key\nrecovery = Use recovery key\nbackup = Set backup email\nbackup-confirmed = Backup email confirmed.\nbackup-removed = Backup email removed.\nbackup-restored = Previous backup email restored.\nsubmit = Continue\nfailed = Request refused or invalid input.\nrequested = Check your new email address for the confirmation link. We will send a cancellation link to the current address.\nconfirmed = Address confirmed. The change can take effect seven days after we send a cancellation link to your current address. If the request expires, start a new one.\nchanged = Email updated. Sign in again. Trading and email changes are blocked for 72 hours. To change your primary address again, wait until the revert link expires.\ncancelled = Email change cancelled.\nreverted = Email change reverted. Sign in again.\n\n\nassisted = Staff proposed changing your primary email address to the address shown here. Sign in and follow the link to your email settings to review the proposal.\npending-primary = Pending primary email change\npending-backup = Pending backup email change\npending-expired = The confirmation link has expired.\npending-confirmed = Confirmed. Waiting for the change to take effect.\npending-confirmation = Waiting for confirmation at the new address.\nverified-backup = Verified backup email\nremoval-explanation = Removing the backup also cancels any pending backup change.\ncancel-action = Cancel this change\nremove-backup-action = Remove backup email";
const PL: &str = "title = Bezpieczeństwo adresu e-mail\nrecover-title = Odzyskaj adres e-mail\nrecover = Użyj klucza odzyskiwania, aby zmienić główny adres e-mail. Potwierdź nowy adres, aby dokończyć zmianę. Jeśli dostarczenie wiadomości się nie powiedzie lub link wygaśnie, możesz ponowić próbę na ten sam adres z tym samym kluczem. Masz trzy próby w ciągu 30 dni od pierwszego wniosku.\ncurrent-email = Obecny adres e-mail\nrecovery-key = Klucz odzyskiwania\nconfirm = Potwierdź nowy adres e-mail.\nconfirm-primary = Potwierdź nowy adres e-mail. Bez klucza odzyskiwania zmiana nastąpi po siedmiu dniach.\nconfirm-backup = Potwierdź zapasowy adres e-mail.\nstaff-notice = Zespół pomocy zaproponował zmianę Twojego głównego adresu e-mail. Zaloguj się i przejdź do ustawień adresu e-mail, aby sprawdzić propozycję.\nrevert = To nie ja: anuluj lub cofnij zmianę adresu e-mail. Link wygasa po 30 dniach.\nemail = Nowy adres e-mail\nrepeat = Powtórz adres e-mail\npassword = Obecne hasło\nproof = Kod 2FA lub klucz odzyskiwania\nrecovery = Użyj klucza odzyskiwania\nbackup = Ustaw zapasowy e-mail\nbackup-confirmed = Zapasowy adres e-mail został potwierdzony.\nbackup-removed = Zapasowy adres e-mail został usunięty.\nbackup-restored = Przywrócono poprzedni zapasowy adres e-mail.\nsubmit = Kontynuuj\nfailed = Odmowa lub nieprawidłowe dane.\nrequested = Sprawdź nowy adres e-mail, aby potwierdzić zmianę. Link do anulowania wyślemy na obecny adres.\nconfirmed = Adres potwierdzony. Zmiana może nastąpić po siedmiu dniach od wysłania linku do anulowania na dotychczasowy adres. Jeśli wniosek wygaśnie, złóż nowy.\nchanged = E-mail zmieniony. Zaloguj się ponownie. Handel i zmiany adresu są zablokowane przez 72 godziny. Aby ponownie zmienić główny adres, poczekaj, aż link do cofnięcia zmiany wygaśnie.\ncancelled = Zmiana adresu anulowana.\nreverted = Zmiana adresu cofnięta. Zaloguj się ponownie.\n\n\nassisted = Zespół pomocy zaproponował zmianę głównego adresu e-mail na adres podany w tej wiadomości. Zaloguj się i skorzystaj z linku do ustawień adresu e-mail, aby sprawdzić propozycję.\npending-primary = Oczekująca zmiana głównego adresu e-mail\npending-backup = Oczekująca zmiana zapasowego adresu e-mail\npending-expired = Link potwierdzający wygasł.\npending-confirmed = Adres potwierdzony. Zmiana nastąpi po okresie oczekiwania.\npending-confirmation = Oczekuje na potwierdzenie pod nowym adresem.\nverified-backup = Zweryfikowany zapasowy adres e-mail\nremoval-explanation = Usunięcie zapasowego adresu anuluje także jego oczekującą zmianę.\ncancel-action = Anuluj tę zmianę\nremove-backup-action = Usuń zapasowy adres e-mail";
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
    sqlx::query(
        "INSERT INTO account_email_change_mail(change_id,recipient,subject,body,recovery_attempt)
                 SELECT id,$2,$3,$4,recovery_retries FROM account_email_changes WHERE id=$1",
    )
    .bind(change)
    .bind(recipient)
    .bind(text(locale, "title")?)
    .bind(body)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

fn link_origin(link: &str) -> Option<&str> {
    const HTTPS: &str = "https://";
    let (authority, route) = link.strip_prefix(HTTPS)?.split_once('/')?;
    let token = route
        .strip_prefix("email-change/confirm/")
        .or_else(|| route.strip_prefix("email-change/revert/"))?;
    if !valid_token(token) {
        return None;
    }
    let origin = &link[..HTTPS.len() + authority.len()];
    valid_origin(origin).then_some(origin)
}

/// T36's sender is reused; its current account-only recipient policy cannot
/// deliver confirmation or old-address recovery mail. This owns that narrow seam.
pub struct Worker {
    pub service: Service,
    pub sender: Arc<dyn oteryn_notify::EmailSender>,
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
        let mail = oteryn_notify::smtp::AccountMail::configured_for_changes()
            .map_err(|_| "email delivery configuration invalid".to_owned())?;
        let mfa = crate::mfa::Mfa::configured(pool.clone())
            .map_err(|_| "email security configuration unavailable".to_owned())?;
        Ok(Some(Self {
            service: Service {
                pool,
                enabled: true,
                security: Arc::new(TransactionalSecurity(mfa)),
                origin: mail.origin.clone(),
            },
            sender: Arc::new(oteryn_notify::SmtpSender::from(mail)),
        }))
    }
    pub async fn tick(&self) -> Result<(), String> {
        if !self.service.ready() {
            return Err("email changes disabled or misconfigured".into());
        }
        // The outbox has 30 seconds for execution and acknowledgement.
        let now = Instant::now();
        let deadline = now + Duration::from_secs(25);
        // Retire obsolete payloads even while the web process is offline.
        // A recovery retry replaces only the confirmation, never the rollback link.
        sqlx::query(
            "WITH obsolete AS (
                SELECT m.id FROM account_email_change_mail m
                JOIN account_email_changes c ON c.id=m.change_id
                WHERE m.delivered_at IS NULL AND m.body<>''
                  AND (c.cancelled_at IS NOT NULL OR c.reverted_at IS NOT NULL
                    OR c.revert_until<=statement_timestamp()
                    OR (m.recipient=c.new_email AND
                        (c.expires_at<=statement_timestamp() OR m.recovery_attempt<>c.recovery_retries))
                    OR (c.expires_at<=statement_timestamp() AND
                        to_jsonb(c) @> '{\"initiated_by_staff\":true,\"owner_approved_at\":null}'))
                ORDER BY m.created_at,m.id LIMIT 100 FOR UPDATE OF m,c SKIP LOCKED
             )
             UPDATE account_email_change_mail m SET body='',next_attempt_at='infinity',
                 updated_at=statement_timestamp() FROM obsolete WHERE m.id=obsolete.id",
        )
        .execute(&self.service.pool).await
        .map_err(|_| "email change cleanup unavailable".to_owned())?;
        if !readiness::agreed(&self.service.pool, &self.service.origin)
            .await
            .map_err(|_| "email change readiness unavailable".to_owned())?
        {
            return Ok(());
        }
        // An address or account lock must leave time for unrelated mail.
        let applied = timeout_at(now + Duration::from_secs(5), self.service.apply_due())
            .await
            .map_err(|_| "email change application deadline exceeded".to_owned())
            .and_then(|result| result.map_err(|_| "email change application failed".to_owned()));
        let requeued = timeout_at(
            Instant::now() + Duration::from_secs(5),
            self.requeue_quarantined_staff_notices(),
        )
        .await
        .map_err(|_| "staff notice recovery deadline exceeded".to_owned())
        .and_then(|result| result.map_err(|_| "staff notice recovery unavailable".to_owned()));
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
        applied.and(requeued).map(|_| ())
    }

    async fn requeue_quarantined_staff_notices(&self) -> Result<(), sqlx::Error> {
        let link = |locale| format!("{}/{locale}/account/security/email", self.service.origin);
        let en_link = link("en");
        if delivery_link(&en_link, true).is_none() {
            return Ok(());
        }
        let pl_link = link("pl");
        // The staff producer wrote exactly one notice in the proposal transaction.
        // After quarantine, its localized subject is the only record of the original
        // language. Rebuild a token-free notice and retain the original Message-ID.
        // Inspect the optional staff fields through the row for pre-upgrade schemas.
        sqlx::query(
            r#"WITH quarantined AS (
                SELECT m.id, m.subject
                FROM account_email_change_mail m
                JOIN account_email_changes c ON c.id=m.change_id
                JOIN accounts a ON a.id=c.account_id
                WHERE m.delivered_at IS NULL AND m.next_attempt_at='infinity' AND m.body=''
                  AND m.subject IN ($1,$2) AND m.created_at=c.created_at
                  AND c.kind='primary' AND c.applied_at IS NULL AND c.confirmed_at IS NULL
                  AND c.cancelled_at IS NULL AND c.reverted_at IS NULL
                  AND c.expires_at>clock_timestamp() AND c.revert_until>clock_timestamp()
                  AND m.recipient=c.old_email AND a.email=c.old_email
                  AND to_jsonb(c) @> '{"initiated_by_staff":true,"owner_approved_at":null}'
                  AND NOT EXISTS (SELECT FROM account_email_change_mail other
                                  WHERE other.change_id=m.change_id AND other.id<>m.id)
                ORDER BY m.created_at,m.id LIMIT 100 FOR UPDATE OF m,c,a SKIP LOCKED
            )
            UPDATE account_email_change_mail m
            SET body=CASE WHEN q.subject=$1 THEN $3 ELSE $4 END,
                next_attempt_at=clock_timestamp(), updated_at=clock_timestamp()
            FROM quarantined q WHERE q.id=m.id"#,
        )
        .bind(text("en", "title")?)
        .bind(text("pl", "title")?)
        .bind(format!("{}\n\n{en_link}", text("en", "staff-notice")?))
        .bind(format!("{}\n\n{pl_link}", text("pl", "staff-notice")?))
        .execute(&self.service.pool)
        .await?;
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
        if !readiness::agreed(&mut *tx, &self.service.origin)
            .await
            .map_err(|_| "email change readiness unavailable".to_owned())?
        {
            return Ok(false);
        }
        // A rollback can see staff proposals written by a newer schema. Match
        // their fields through the row so this also works before those columns exist.
        let row: Option<(Uuid, String, String, String, bool, bool)> = sqlx::query_as(
            r#"SELECT m.id,m.recipient,m.subject,m.body,
                      c.expires_at>clock_timestamp() AND m.recovery_attempt=c.recovery_retries,
                      staff.awaiting_owner
             FROM account_email_change_mail m JOIN account_email_changes c ON c.id=m.change_id
             CROSS JOIN LATERAL (
                 SELECT to_jsonb(c) @> '{"initiated_by_staff":true,"owner_approved_at":null}' AS awaiting_owner
             ) staff
             WHERE m.delivered_at IS NULL AND m.next_attempt_at<=clock_timestamp()
               AND c.revert_until>clock_timestamp() AND c.cancelled_at IS NULL AND c.reverted_at IS NULL
               AND (NOT staff.awaiting_owner OR
                    (c.expires_at>clock_timestamp() AND m.recipient=c.old_email
                     AND EXISTS (SELECT FROM accounts a WHERE a.id=c.account_id
                                 AND a.email=c.old_email)))
             ORDER BY m.created_at,m.id LIMIT 1 FOR UPDATE OF m SKIP LOCKED"#,
        )
        .fetch_optional(&mut *tx)
        .await
        .map_err(|_| "email delivery unavailable".to_owned())?;
        let Some((id, recipient, subject, text, confirmation_live, awaiting_owner)) = row else {
            return Ok(false);
        };
        if Instant::now() >= last_send {
            return Ok(false);
        }
        let Some((message, url, origin)) = text.rsplit_once("\n\n").and_then(|(message, url)| {
            let (origin, confirmation) = delivery_link(url, awaiting_owner)?;
            (!confirmation || confirmation_live).then_some((message, url, origin))
        }) else {
            // Erase unusable tokens and keep the row distinguishable from a successful send.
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
            return Ok(true);
        };
        let sent = if oteryn_notify::smtp::public_origin(origin).as_deref()
            == Some(&self.service.origin)
        {
            let escape = |value: &str| {
                value
                    .replace('&', "&amp;")
                    .replace('<', "&lt;")
                    .replace('>', "&gt;")
                    .replace('"', "&quot;")
            };
            let html = format!("<p><a href=\"{}\">{}</a></p>", escape(url), escape(message));
            let email = oteryn_notify::Email {
                id,
                recipient,
                subject,
                text,
                html,
                unsubscribe: None,
            };
            let send_deadline = last_send.min(Instant::now() + Duration::from_secs(5));
            matches!(
                timeout_at(send_deadline, self.sender.send(&email)).await,
                Ok(Ok(()))
            )
        } else {
            // An origin change can be temporary. Preserve the original link and
            // share SMTP's per-message backoff without logging either origin.
            eprintln!("email-change mail deferred: public origin mismatch");
            false
        };
        if !sent {
            sqlx::query("UPDATE account_email_change_mail SET delivery_attempts=delivery_attempts+1,next_attempt_at=clock_timestamp()+make_interval(secs=>LEAST(3600,30*power(2,LEAST(delivery_attempts,7)))::double precision),updated_at=clock_timestamp() WHERE id=$1").bind(id).execute(&mut *tx).await.map_err(|_| "email delivery unavailable".to_owned())?;
        } else {
            // The delayed change's cancellation window starts at this delivery,
            // so keep it alive one day past that window, within its revert period.
            sqlx::query(
                r#"WITH delivered AS (
                    UPDATE account_email_change_mail
                    SET delivered_at=statement_timestamp(),body='',updated_at=statement_timestamp()
                    WHERE id=$1 RETURNING change_id,recipient,delivered_at
                 )
                 UPDATE account_email_changes c
                 SET expires_at=LEAST(GREATEST(c.expires_at,d.delivered_at+interval '8 days'),c.revert_until),
                     updated_at=statement_timestamp()
                 FROM delivered d
                 WHERE c.id=d.change_id AND d.recipient=c.old_email AND c.kind='primary'
                   AND c.expires_at>d.delivered_at
                   AND NOT c.immediate AND c.confirmed_at IS NOT NULL
                   AND NOT to_jsonb(c) @> '{"initiated_by_staff":true,"owner_approved_at":null}'
                   AND c.applied_at IS NULL AND c.cancelled_at IS NULL AND c.reverted_at IS NULL"#,
            )
            .bind(id)
            .execute(&mut *tx)
            .await
            .map_err(|_| "email delivery unavailable".to_owned())?;
        }
        tx.commit()
            .await
            .map_err(|_| "email delivery unavailable".to_owned())?;
        Ok(true)
    }
}
fn delivery_link(link: &str, awaiting_owner: bool) -> Option<(&str, bool)> {
    if awaiting_owner {
        return owner_notice_origin(link).map(|origin| (origin, false));
    }
    let origin = link_origin(link)?;
    Some((
        origin,
        link[origin.len()..].starts_with("/email-change/confirm/"),
    ))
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
    use super::{delivery_link, link_origin, owner_notice_origin, text, valid_origin};

    #[test]
    fn assisted_email_notice_exists_in_both_catalogs() {
        for locale in ["en", "pl"] {
            let message = text(locale, "assisted");
            assert!(
                message.as_ref().is_ok_and(|value| !value.trim().is_empty()),
                "{locale}: {message:?}"
            );
        }
    }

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
            assert_eq!(link_origin(&url), None);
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
        for invalid in [
            "https://portal.example.invalid/en/account/security/email/",
            "https://portal.example.invalid/pl/account/security/%65mail",
            "https://portal.example.invalid/extra/../en/account/security/email",
        ] {
            assert_eq!(owner_notice_origin(invalid), None, "{invalid}");
        }
        for action in ["confirm", "revert"] {
            let url = format!("{origin}/email-change/{action}/{}", "a".repeat(64));
            assert_eq!(owner_notice_origin(&url), None);
            assert_eq!(link_origin(&url), Some(origin));
        }
    }

    #[test]
    fn staff_notice_links_require_an_exact_localized_https_route() {
        let origin = "https://portal.example.invalid";
        for locale in ["en", "pl"] {
            let link = format!("{origin}/{locale}/account/security/email");
            assert_eq!(delivery_link(&link, true), Some((origin, false)));
            assert_eq!(delivery_link(&link, false), None);
        }
        for link in [
            "http://portal.example.invalid/en/account/security/email",
            "https://user@portal.example.invalid/en/account/security/email",
            "https://portal.example.invalid/en/account/security/email?extra=1",
            "https://portal.example.invalid/en/account/security/email#extra",
            "https://portal.example.invalid/de/account/security/email",
        ] {
            assert_eq!(delivery_link(link, true), None, "{link}");
        }
    }
}
