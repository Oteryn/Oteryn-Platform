//! Retry delivery of an already-committed browser MFA login.
use super::{Mfa, SESSION_GRANT_KEY, Tx, digest, error, valid_token};
use crate::AccountId;
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy)]
pub enum Factor<'a> {
    Code(&'a str),
    Device(&'a str),
}

pub struct Delivery<'a> {
    pub source: &'a str,
    pub factor: Factor<'a>,
    pub staff: bool,
}

#[derive(Serialize, Deserialize)]
pub struct Receipt {
    pub session: String,
    pub device: Option<String>,
    pub target: Option<String>,
}

impl std::fmt::Debug for Factor<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Code(_) => "Code(..)",
            Self::Device(_) => "Device(..)",
        })
    }
}

impl std::fmt::Debug for Delivery<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Delivery").finish_non_exhaustive()
    }
}

impl std::fmt::Debug for Receipt {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Receipt").finish_non_exhaustive()
    }
}

impl Delivery<'_> {
    fn context(&self, account: AccountId, session_hash: &[u8]) -> Vec<u8> {
        let (kind, proof) = match self.factor {
            Factor::Code(code) => ("code", code.trim().to_ascii_lowercase()),
            Factor::Device(device) => ("device", device.to_owned()),
        };
        let mut context = format!(
            "browser-mfa-delivery/v1/{account}/{}/{}/{kind}/",
            self.source, self.staff
        )
        .into_bytes();
        context.extend(session_hash);
        context.extend(digest(&proof));
        context
    }
}

impl Mfa {
    /// Write the receipt with factor consumption, rotation, and login audit.
    pub async fn save_completion(
        &self,
        tx: &mut Tx<'_>,
        account: AccountId,
        delivery: &Delivery<'_>,
        receipt: &Receipt,
    ) -> Result<(), sqlx::Error> {
        let session_hash = digest(&receipt.session);
        let sealed = self.encrypt_with_context(
            &delivery.context(account, &session_hash),
            &serde_json::to_vec(receipt).map_err(|_| error())?,
        )?;
        let saved = sqlx::query(
            "INSERT INTO browser_mfa_completions
                 (source_hash,account_id,session_id,session_hash,last_seen_at,expires_at,sealed)
             SELECT $1,$2,session_id,id_hash,last_seen_at,
                    LEAST(idle_expires_at,absolute_expires_at,clock_timestamp()+interval '5 minutes'),$4
             FROM web_sessions WHERE id_hash=$3 AND account_id=$2
             ON CONFLICT (source_hash,account_id) DO UPDATE SET
                 session_id=excluded.session_id,session_hash=excluded.session_hash,
                 last_seen_at=excluded.last_seen_at,expires_at=excluded.expires_at,sealed=excluded.sealed",
        )
        .bind(delivery.source)
        .bind(account)
        .bind(session_hash)
        .bind(sealed)
        .execute(&mut **tx)
        .await?;
        if saved.rows_affected() != 1 {
            return Err(sqlx::Error::RowNotFound);
        }
        Ok(())
    }

    /// A fresh password challenge and the original factor can only recover the
    /// exact, still-live successor. A request using that successor closes the
    /// delivery window when normal session middleware refreshes last_seen_at.
    pub async fn replay_completion(
        &self,
        challenge: &str,
        browser_hash: &[u8],
        delivery: &Delivery<'_>,
    ) -> Result<Option<Receipt>, sqlx::Error> {
        match delivery.factor {
            Factor::Device(device) if !valid_token(device) => return Ok(None),
            Factor::Code(code) if code.trim().len() > 64 => return Ok(None),
            _ => {}
        }
        let mut tx = self.pool.begin().await?;
        let Some((account, state, password_hash)) =
            Self::valid(&mut tx, challenge, "challenge").await?
        else {
            return Ok(None);
        };
        let Some((session_hash, sealed, grant)) = sqlx::query_as::<_, (Vec<u8>, Vec<u8>, String)>(
            "SELECT s.id_hash,r.sealed,s.data->>$3
             FROM browser_mfa_completions r
             JOIN web_sessions s ON s.session_id=r.session_id AND s.id_hash=r.session_hash
             JOIN accounts a ON a.id=r.account_id
             WHERE r.source_hash=$1 AND r.account_id=$2 AND s.account_id=$2
               AND s.authorization_generation=a.native_security_generation
               AND s.last_seen_at=r.last_seen_at AND s.sudo_until IS NULL
               AND r.expires_at>clock_timestamp()
               AND s.idle_expires_at>clock_timestamp() AND s.absolute_expires_at>clock_timestamp()
               AND s.data->>$3 IS NOT NULL
             FOR UPDATE OF s",
        )
        .bind(delivery.source)
        .bind(account)
        .bind(SESSION_GRANT_KEY)
        .fetch_optional(&mut *tx)
        .await?
        else {
            return Ok(None);
        };
        let Ok(plain) =
            self.decrypt_with_context(&delivery.context(account, &session_hash), &sealed)
        else {
            return Ok(None);
        };
        let receipt: Receipt = serde_json::from_slice(&plain).map_err(|_| error())?;
        if digest(&receipt.session) != session_hash
            || !self
                .satisfied_in_transaction(&mut tx, account, &grant)
                .await?
        {
            return Ok(None);
        }
        if let Some(device) = &receipt.device {
            let device_alive: Option<i32> = sqlx::query_scalar(
                "SELECT 1 FROM account_mfa_tokens
                 WHERE token_hash=$1 AND account_id=$2 AND purpose='trusted'
                   AND generation=$3 AND credential_hash=$4 AND expires_at>clock_timestamp()
                 FOR UPDATE",
            )
            .bind(digest(device))
            .bind(account)
            .bind(state.generation)
            .bind(digest(&password_hash))
            .fetch_optional(&mut *tx)
            .await?;
            if device_alive.is_none() {
                return Ok(None);
            }
        }
        // Retire only the new anonymous attempt. Its absolute deadline never
        // changes. Any failure here rolls back the whole delivery transaction.
        let pending = matches!(delivery.factor, Factor::Code(_)).then_some(challenge);
        let retired = sqlx::query(
            "DELETE FROM web_sessions WHERE id_hash=$1 AND account_id IS NULL
               AND ($2::text IS NULL OR data->>'mfa_pending'=$2)
               AND idle_expires_at>clock_timestamp() AND absolute_expires_at>clock_timestamp()",
        )
        .bind(browser_hash)
        .bind(pending)
        .execute(&mut *tx)
        .await?;
        if retired.rows_affected() != 1 {
            return Ok(None);
        }
        let parent = digest(challenge);
        let consumed = sqlx::query(
            "DELETE FROM account_mfa_tokens WHERE token_hash=$1 AND purpose='challenge'
               AND expires_at>clock_timestamp()
               AND EXISTS(SELECT 1 FROM browser_mfa_completions r
                          JOIN web_sessions s ON s.session_id=r.session_id
                          WHERE s.id_hash=$2 AND r.session_hash=$2 AND r.expires_at>clock_timestamp()
                            AND s.idle_expires_at>clock_timestamp()
                            AND s.absolute_expires_at>clock_timestamp())",
        )
        .bind(&parent)
        .bind(&session_hash)
        .execute(&mut *tx)
        .await?;
        if consumed.rows_affected() != 1 {
            return Ok(None);
        }
        sqlx::query("DELETE FROM account_mfa_tokens WHERE purpose='email' AND parent_hash=$1")
            .bind(parent)
            .execute(&mut *tx)
            .await?;
        Self::audit(&mut tx, Some(account), "mfa.login.redelivered").await?;
        tx.commit().await?;
        Ok(Some(receipt))
    }
}
