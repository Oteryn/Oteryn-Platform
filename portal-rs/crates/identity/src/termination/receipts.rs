//! Closure mail uses the address captured under the account lock. Ordinary
//! notification delivery requires a current address even after finalization.
use super::{Error, OffsetDateTime, PgPool, Postgres, Result, Transaction, Uuid};
use oteryn_notify::{Email, EmailSender};
use sha2::{Digest, Sha256};

#[derive(Debug, sqlx::FromRow)]
pub struct Receipt {
    pub termination_id: Uuid,
    pub kind: String,
    pub scheduled_for: OffsetDateTime,
    pub created_at: OffsetDateTime,
}

impl Receipt {
    pub fn message(&self, lang: &str) -> Result<String> {
        let pl = lang == "pl";
        let title = match (self.kind.as_str(), pl) {
            ("requested", true) => "Zaplanowaliśmy zamknięcie Twojego konta.",
            ("requested", false) => "We scheduled your account for closure.",
            ("cancelled", true) => "Anulowaliśmy zamknięcie Twojego konta.",
            ("cancelled", false) => "We cancelled your account closure.",
            ("finalized", true) => "Zamknęliśmy Twoje konto.",
            ("finalized", false) => "We closed your account.",
            _ => return Err(Error::InvalidInput),
        };
        let reference = if pl {
            "Numer wniosku"
        } else {
            "Request number"
        };
        let mut body = format!(
            "{title}\n{}\n{reference}: {}",
            stamp(self.created_at),
            self.termination_id
        );
        if self.kind == "requested" {
            let cancel = if pl {
                "Aby zachować konto, zaloguj się i anuluj wniosek na stronie zamknięcia konta przed"
            } else {
                "To keep your account, sign in and cancel on the account closure page before"
            };
            body.push_str(&format!("\n{cancel} {}.", stamp(self.scheduled_for)));
        }
        Ok(body)
    }
}

fn stamp(time: OffsetDateTime) -> String {
    let utc = time.to_offset(sqlx::types::time::UtcOffset::UTC);
    format!("{} {:02}:{:02} UTC", utc.date(), utc.hour(), utc.minute())
}

pub async fn read(pool: &PgPool, code: &str) -> Result<Option<Receipt>> {
    if code.len() != 64 || !code.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(Error::InvalidInput);
    }
    Ok(sqlx::query_as(
        "SELECT e.termination_id,e.kind,t.scheduled_for,e.created_at
         FROM email_outbox m JOIN account_termination_events e ON e.id=m.id
         JOIN account_terminations t ON t.id=e.termination_id AND t.account_id=m.account_id
         WHERE m.closure_receipt_hashes<>'{}' AND m.closure_receipt_hashes @> ARRAY[$1::bytea]
           AND coalesce(m.delivered_at,m.updated_at) > now()-interval '720 hours'
           AND t.disposed_at IS NULL",
    )
    .bind(Sha256::digest(code.as_bytes()).to_vec())
    .fetch_optional(pool)
    .await?)
}

pub(super) async fn event(tx: &mut Transaction<'_, Postgres>, id: Uuid, kind: &str) -> Result<()> {
    let (account, recipient, lang, scheduled_for): (Uuid, String, String, OffsetDateTime) =
        sqlx::query_as(
            "SELECT a.id,a.email,coalesce(a.mail_locale,a.locale),t.scheduled_for
         FROM accounts a JOIN account_terminations t ON t.account_id=a.id WHERE t.id=$1",
        )
        .bind(id)
        .fetch_one(&mut **tx)
        .await?;
    let (mail,created_at): (Uuid,OffsetDateTime) = sqlx::query_as(
        "INSERT INTO account_termination_events (termination_id,kind) VALUES ($1,$2) RETURNING id,created_at")
        .bind(id).bind(kind).fetch_one(&mut **tx).await?;
    let receipt = Receipt {
        termination_id: id,
        kind: kind.into(),
        scheduled_for,
        created_at,
    };
    let body = receipt.message(&lang)?;
    let subject = body.lines().next().ok_or(Error::InvalidInput)?;
    sqlx::query(
        "INSERT INTO email_outbox(id,account_id,category,recipient,subject,text_body,html_body)
        VALUES ($1,$2,'security',$3,$4,$5,$6)",
    )
    .bind(mail)
    .bind(account)
    .bind(recipient)
    .bind(subject)
    .bind(&body)
    .bind(format!("<p>{}</p>", body.replace('\n', "<br>")))
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// The worker cancels a job after 30 seconds, which would undo the attempt record
/// and put the same mail first again. Both limits together stay well below that.
const SEND_TIME: std::time::Duration = std::time::Duration::from_secs(5);
const DISPATCH_TIME: std::time::Duration = std::time::Duration::from_secs(10);

/// A failed address waits 1, 2, 4 and more hours between attempts and is given up
/// after a week. Each attempt is recorded with its receipt code before the mail
/// leaves, so the link works even when the mail server never confirms the mail.
pub(super) async fn dispatch(pool: &PgPool, sender: &dyn EmailSender, origin: &str) -> Result<()> {
    let ids: Vec<Uuid> = sqlx::query_scalar(
        "SELECT m.id FROM email_outbox m JOIN account_termination_events e ON e.id=m.id
         WHERE m.delivered_at IS NULL AND m.category='security'
           AND m.created_at>clock_timestamp()-interval '7 days'
           AND (m.closure_receipt_hashes='{}' OR m.updated_at<=clock_timestamp()
                -make_interval(hours=>1<<(cardinality(m.closure_receipt_hashes)-1)))
         ORDER BY m.updated_at,m.id LIMIT 20",
    )
    .fetch_all(pool)
    .await?;
    let started = std::time::Instant::now();
    let mut failed = false;
    for id in ids {
        if started.elapsed() >= DISPATCH_TIME {
            break;
        }
        let mut tx = pool.begin().await?;
        let row: Option<(String, String, String, String, String)> = sqlx::query_as(
            "SELECT m.recipient,m.subject,m.text_body,m.html_body,coalesce(a.mail_locale,a.locale)
             FROM email_outbox m JOIN accounts a ON a.id=m.account_id
             WHERE m.id=$1 AND m.delivered_at IS NULL
               AND (m.closure_receipt_hashes='{}' OR m.updated_at<=clock_timestamp()
                    -make_interval(hours=>1<<(cardinality(m.closure_receipt_hashes)-1)))
             FOR UPDATE OF m SKIP LOCKED",
        )
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?;
        let Some((recipient, subject, text, html, lang)) = row else {
            continue;
        };
        let mut bytes = [0; 32];
        getrandom::fill(&mut bytes).map_err(|_| Error::Unavailable)?;
        let code = hex::encode(bytes);
        sqlx::query(
            "UPDATE email_outbox SET updated_at=clock_timestamp(),
             closure_receipt_hashes=closure_receipt_hashes||$2::bytea WHERE id=$1",
        )
        .bind(id)
        .bind(Sha256::digest(code.as_bytes()).to_vec())
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        let url = format!("{origin}/{lang}/closure-receipt?code={code}");
        let label = if lang == "pl" {
            "Zobacz potwierdzenie"
        } else {
            "View receipt"
        };
        let email = Email {
            id,
            recipient,
            subject,
            text: format!("{text}\n\n{label}: {url}"),
            html: format!("{html}<p><a href=\"{url}\">{label}</a></p>"),
            unsubscribe: None,
        };
        let sent = matches!(
            tokio::time::timeout(SEND_TIME, sender.send(&email)).await,
            Ok(Ok(()))
        );
        failed |= !sent;
        if sent {
            sqlx::query("UPDATE email_outbox SET delivered_at=clock_timestamp() WHERE id=$1")
                .bind(id)
                .execute(pool)
                .await?;
        }
    }
    if failed {
        return Err(Error::Unavailable);
    }
    Ok(())
}
