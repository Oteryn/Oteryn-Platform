use super::{Authenticated, Mfa, SESSION_GRANT_KEY, Tx, digest, error, random_token, valid_token};
use crate::{AccountId, login, sessions};
use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use std::fmt;

pub const RECOVERY_LOGIN_KEY: &str = "mfa_recovery_login";

pub struct BrowserChallenge<'a> {
    pub account: AccountId,
    pub cookie: &'a str,
    pub token: &'a str,
    pub return_to: Option<String>,
}

impl fmt::Debug for BrowserChallenge<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BrowserChallenge").finish_non_exhaustive()
    }
}

pub enum BrowserCompletion {
    Refused,
    RetryRefused,
    Verified(Authenticated),
    Recovery {
        cookie: String,
        trusted: Option<String>,
        return_to: Option<String>,
    },
}

impl fmt::Debug for BrowserCompletion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Refused => "Refused",
            Self::RetryRefused => "RetryRefused",
            Self::Verified(_) => "Verified",
            Self::Recovery { .. } => "Recovery",
        })
    }
}

/// Stored on the original anonymous session for a short delivery retry.
#[derive(Serialize, Deserialize)]
pub struct RecoveryLogin {
    pub account: AccountId,
    return_to: Option<String>,
}

impl fmt::Debug for RecoveryLogin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RecoveryLogin").finish_non_exhaustive()
    }
}

#[derive(sqlx::FromRow)]
struct PendingBrowser {
    token: Option<String>,
    receipt: Option<sqlx::types::Json<RecoveryLogin>>,
}

impl Mfa {
    /// Verify a recovery code and record the authenticated session in one
    /// transaction. The old cookie still identifies an anonymous session and
    /// can only recover delivery through the CSRF-protected challenge POST.
    pub async fn complete_browser(
        &self,
        browser: BrowserChallenge<'_>,
        code: &str,
        remember: bool,
    ) -> Result<BrowserCompletion, sqlx::Error> {
        let mut tx = self.pool.begin().await?;
        oteryn_db::mutation_budget(&mut tx).await?;
        if Self::lock(&mut tx, browser.account).await?.is_none() {
            Self::refuse(tx, Some(browser.account)).await?;
            return Ok(BrowserCompletion::Refused);
        }

        let browser_hash = digest(browser.cookie);
        let row: Option<PendingBrowser> = sqlx::query_as(
            "WITH browser AS MATERIALIZED (
                 SELECT data, idle_expires_at, absolute_expires_at
                 FROM web_sessions WHERE id_hash=$1 AND account_id IS NULL FOR UPDATE
             )
             SELECT data->>'mfa_pending' AS token, data->$2 AS receipt FROM browser
             WHERE idle_expires_at>clock_timestamp() AND absolute_expires_at>clock_timestamp()",
        )
        .bind(&browser_hash)
        .bind(RECOVERY_LOGIN_KEY)
        .fetch_optional(&mut *tx)
        .await?;
        let code = code.trim();
        let delivery = valid_token(code)
            .then(|| RecoveryDelivery::new(&self.key, browser.cookie, code))
            .transpose()?;
        if let Some(receipt) = row.as_ref().and_then(|row| row.receipt.as_ref()) {
            if let Some(delivery) = delivery
                && receipt.account == browser.account
                && let Some(completed) = self.resume_recovery(&mut tx, &receipt.0, delivery).await?
            {
                tx.commit().await?;
                return Ok(completed);
            }
            Self::refuse(tx, Some(browser.account)).await?;
            return Ok(BrowserCompletion::RetryRefused);
        }
        if row.and_then(|row| row.token).as_deref() != Some(browser.token) {
            Self::refuse(tx, Some(browser.account)).await?;
            return Ok(BrowserCompletion::Refused);
        }

        let recovery_device = delivery.as_ref().map(|delivery| delivery.device.clone());
        let completed = match self
            .complete_in(&mut tx, browser.token, code, remember, recovery_device)
            .await?
        {
            None => BrowserCompletion::Refused,
            Some((auth, _)) if auth.account != browser.account => return Err(error()),
            Some((auth, false)) => BrowserCompletion::Verified(auth),
            Some((auth, true)) => {
                let delivery = delivery.ok_or_else(error)?;
                self.finish_recovery(&mut tx, &browser_hash, browser, auth, delivery)
                    .await?
            }
        };
        tx.commit().await?;
        Ok(completed)
    }

    async fn finish_recovery(
        &self,
        tx: &mut Tx<'_>,
        browser_hash: &[u8],
        browser: BrowserChallenge<'_>,
        auth: Authenticated,
        delivery: RecoveryDelivery,
    ) -> Result<BrowserCompletion, sqlx::Error> {
        let session_hash = digest(&delivery.session);
        // Keep the predecessor anonymous. The new row goes through the same
        // account transition trigger as a standard session rotation.
        let created = sqlx::query(
            "INSERT INTO web_sessions
                (id_hash, created_at, last_seen_at,
                 idle_expires_at, absolute_expires_at, ip, user_agent_summary, data, csrf_token)
             SELECT $2, created_at, last_seen_at, idle_expires_at, absolute_expires_at,
                    ip, user_agent_summary,
                    data - ARRAY['mfa_pending', 'mfa_challenge_failed', $3, 'identity.staff_return'], $4
             FROM web_sessions WHERE id_hash=$1 AND account_id IS NULL
               AND idle_expires_at>clock_timestamp() AND absolute_expires_at>clock_timestamp()",
        )
        .bind(browser_hash)
        .bind(&session_hash)
        .bind(login::RETURN_KEY)
        .bind(random_token()?)
        .execute(&mut **tx)
        .await?;
        if created.rows_affected() != 1 {
            return Err(sqlx::Error::RowNotFound);
        }
        sqlx::query(
            "UPDATE web_sessions s SET account_id=a.id, authorization_generation=a.native_security_generation,
                 data=s.data || jsonb_build_object($3::text, $4::text), updated_at=clock_timestamp()
             FROM accounts a WHERE s.id_hash=$1 AND a.id=$2",
        )
        .bind(&session_hash)
        .bind(auth.account)
        .bind(SESSION_GRANT_KEY)
        .bind(&auth.grant)
        .execute(&mut **tx)
        .await?;
        let actor = sessions::Actor {
            account: auth.account,
            hash: session_hash,
        };
        (sessions::Sessions {
            pool: self.pool.clone(),
        })
        .record_login_in(tx, &actor)
        .await
        .map_err(|error| sqlx::Error::Protocol(error.to_string()))?;

        let receipt = RecoveryLogin {
            account: auth.account,
            return_to: browser.return_to,
        };
        sqlx::query(
            "UPDATE web_sessions SET data=jsonb_build_object($2::text, $3::jsonb),
                idle_expires_at=LEAST(idle_expires_at, clock_timestamp()+interval '5 minutes'),
                absolute_expires_at=LEAST(absolute_expires_at, clock_timestamp()+interval '5 minutes')
             WHERE id_hash=$1",
        )
        .bind(browser_hash)
        .bind(RECOVERY_LOGIN_KEY)
        .bind(sqlx::types::Json(&receipt))
        .execute(&mut **tx)
        .await?;
        Ok(BrowserCompletion::Recovery {
            cookie: delivery.session,
            trusted: auth.trusted,
            return_to: receipt.return_to,
        })
    }

    async fn resume_recovery(
        &self,
        tx: &mut Tx<'_>,
        receipt: &RecoveryLogin,
        delivery: RecoveryDelivery,
    ) -> Result<Option<BrowserCompletion>, sqlx::Error> {
        let grant: Option<String> = sqlx::query_scalar(
            "SELECT s.data->>$3 FROM web_sessions s JOIN accounts a ON a.id=s.account_id
             WHERE s.id_hash=$1 AND a.id=$2
               AND s.authorization_generation=a.native_security_generation
               AND s.idle_expires_at>clock_timestamp() AND s.absolute_expires_at>clock_timestamp()
             FOR SHARE OF s",
        )
        .bind(digest(&delivery.session))
        .bind(receipt.account)
        .bind(SESSION_GRANT_KEY)
        .fetch_optional(&mut **tx)
        .await?
        .flatten();
        let Some(grant) = grant else {
            return Ok(None);
        };
        if Self::valid(tx, &grant, "grant").await?.map(|v| v.0) != Some(receipt.account) {
            return Ok(None);
        }
        let trusted = Self::valid(tx, &delivery.device, "trusted")
            .await?
            .is_some_and(|v| v.0 == receipt.account)
            .then_some(delivery.device);
        Ok(Some(BrowserCompletion::Recovery {
            cookie: delivery.session,
            trusted,
            return_to: receipt.return_to.clone(),
        }))
    }
}

struct RecoveryDelivery {
    session: String,
    device: String,
}

impl RecoveryDelivery {
    fn new(key: &[u8; 32], browser: &str, code: &str) -> Result<Self, sqlx::Error> {
        // The server key prevents callers from deriving a cookie outside the
        // guarded retry window. Both browser inputs have fixed lengths.
        let code = code.to_ascii_lowercase();
        let derive = |purpose: &[u8]| -> Result<String, sqlx::Error> {
            let mut mac = Hmac::<Sha256>::new_from_slice(key).map_err(|_| error())?;
            mac.update(purpose);
            mac.update(browser.as_bytes());
            mac.update(code.as_bytes());
            Ok(format!("{:x}", mac.finalize().into_bytes()))
        };
        Ok(Self {
            session: derive(b"oteryn recovery session")?,
            device: derive(b"oteryn recovery device")?,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recovery_delivery_credentials_are_bound_and_domain_separated() -> Result<(), sqlx::Error> {
        let key = [3; 32];
        let browser = "a".repeat(64);
        let code = "b".repeat(64);
        let first = RecoveryDelivery::new(&key, &browser, &code)?;
        let retry = RecoveryDelivery::new(&key, &browser, &code.to_ascii_uppercase())?;
        assert_eq!(first.session, retry.session);
        assert_eq!(first.device, retry.device);
        assert_ne!(first.session, first.device);
        for different in [
            RecoveryDelivery::new(&key, &"c".repeat(64), &code)?,
            RecoveryDelivery::new(&key, &browser, &"c".repeat(64))?,
            RecoveryDelivery::new(&[4; 32], &browser, &code)?,
        ] {
            assert_ne!(first.session, different.session);
            assert_ne!(first.device, different.device);
        }
        Ok(())
    }
}
