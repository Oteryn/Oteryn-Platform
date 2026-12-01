//! Browser MFA completion and short-lived retransmission of its committed response.
use super::{Authenticated, Mfa, Tx, digest, error, random_token, valid_token};
use crate::{
    AccountId,
    login::Credentials,
    sessions::{Actor, Sessions},
};
use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use subtle::ConstantTimeEq;

/// The retry token is server-only. It lets the HTTP adapter reuse ordinary
/// session CSRF checks on the two MFA POST routes after the old cookie rotates.
pub struct BrowserProof<'a> {
    pub previous_hash: Vec<u8>,
    pub retry_token: String,
    pub staff: bool,
    pub attempt: &'a str,
}

pub enum Factor<'a> {
    Answer {
        code: &'a str,
        remember: bool,
    },
    Device {
        token: &'a str,
        credentials: &'a Credentials,
    },
}

#[derive(Serialize, Deserialize)]
pub struct LoginResponse {
    pub session: String,
    pub trusted: Option<String>,
    pub location: String,
    pub staff: bool,
}

#[derive(Serialize, Deserialize)]
struct Receipt<R> {
    proof: Vec<u8>,
    response: R,
}

impl Mfa {
    fn browser_mac(&self, domain: &[u8], parts: &[&[u8]]) -> Result<Vec<u8>, sqlx::Error> {
        let mut mac = Hmac::<Sha256>::new_from_slice(&self.key).map_err(|_| error())?;
        mac.update(domain);
        for part in parts {
            mac.update(&(part.len() as u64).to_be_bytes());
            mac.update(part);
        }
        Ok(mac.finalize().into_bytes().to_vec())
    }

    fn browser_proof_mac(
        &self,
        browser: &BrowserProof<'_>,
        factor: &Factor<'_>,
    ) -> Result<Vec<u8>, sqlx::Error> {
        let token = browser.retry_token.as_bytes();
        let attempt = browser.attempt.as_bytes();
        let domain = b"mfa-browser-retry-proof-v1";
        match factor {
            Factor::Answer { code, remember } => self.browser_mac(
                domain,
                &[
                    token,
                    attempt,
                    b"answer",
                    code.trim().as_bytes(),
                    &[u8::from(*remember)],
                ],
            ),
            Factor::Device { token: device, .. } => {
                self.browser_mac(domain, &[token, attempt, b"device", device.as_bytes()])
            }
        }
    }

    pub fn browser_retry_token(&self, token: &str) -> Result<String, sqlx::Error> {
        let bytes = self.browser_mac(b"mfa-browser-retry-cookie-v1", &[token.as_bytes()])?;
        Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
    }

    pub async fn browser_retry_account(
        &self,
        token: &str,
    ) -> Result<Option<AccountId>, sqlx::Error> {
        sqlx::query_scalar(
            "SELECT (data->>'mfa_retry_account')::uuid FROM web_sessions
             WHERE id_hash=$1 AND account_id IS NULL AND data ? 'mfa_retry_account'
             AND idle_expires_at>clock_timestamp() AND absolute_expires_at>clock_timestamp()",
        )
        .bind(digest(token))
        .fetch_optional(&self.pool)
        .await
    }

    pub async fn complete_browser(
        &self,
        browser: &BrowserProof<'_>,
        challenge: &str,
        factor: Factor<'_>,
        location: String,
    ) -> Result<Option<LoginResponse>, sqlx::Error> {
        let mut tx = oteryn_db::transaction::begin_mutation(&self.pool).await?;
        let auth = match factor {
            Factor::Answer { code, remember } => {
                self.complete_in(&mut tx, challenge, code, remember).await?
            }
            Factor::Device { token, .. } => self.trust_in(&mut tx, challenge, token).await?,
        };
        let Some(auth) = auth else {
            tx.commit().await?;
            return Ok(None);
        };
        let account = auth.account;
        let response = self
            .finish_browser(&mut tx, browser, challenge, &factor, location, auth)
            .await?;
        Sessions {
            pool: self.pool.clone(),
        }
        .record_login_in(
            &mut tx,
            &Actor {
                account,
                hash: digest(&response.session),
            },
        )
        .await
        .map_err(|_| error())?;
        tx.commit().await?;
        Ok(Some(response))
    }

    async fn finish_browser(
        &self,
        tx: &mut Tx<'_>,
        browser: &BrowserProof<'_>,
        challenge: &str,
        factor: &Factor<'_>,
        location: String,
        auth: Authenticated,
    ) -> Result<LoginResponse, sqlx::Error> {
        let response = LoginResponse {
            session: random_token()?,
            trusted: auth.trusted,
            location,
            staff: browser.staff,
        };
        let sealed = if valid_token(browser.attempt) {
            let receipt = serde_json::to_vec(&Receipt {
                proof: self.browser_proof_mac(browser, factor)?,
                response: &response,
            })
            .map_err(|_| error())?;
            Some(self.encrypt(auth.account, &receipt)?)
        } else {
            // Forms rendered before the upgrade can still complete once.
            None
        };

        // Verification and other login attempts address the old hash. The
        // receipt uses a different hash and stays anonymous, so only the MFA
        // retry routes can resolve it. Keep the stable session ID on the
        // authenticated row and let normal session expiry clean up the receipt.
        sqlx::query(
            "WITH guest AS MATERIALIZED (
                 SELECT id_hash, csrf_token, idle_expires_at, absolute_expires_at,
                        user_agent_summary, ip
                 FROM web_sessions
                 WHERE id_hash=$1 AND account_id IS NULL
                   AND ($7 OR data->>'mfa_pending'=$8)
                 FOR UPDATE
             ), rotated AS (
                 UPDATE web_sessions s SET id_hash=$2, csrf_token=$3, account_id=$4,
                    sudo_until=NULL, authorization_generation=a.native_security_generation,
                    updated_at=clock_timestamp(),
                    data=(CASE WHEN $7 THEN
                          jsonb_strip_nulls(jsonb_build_object('referral.code',s.data->'referral.code'))
                          ELSE s.data - 'mfa_pending' - 'oauth_return' - 'identity.staff_return' END)
                          || jsonb_build_object('mfa_grant',$5::text)
                 FROM guest, accounts a
                 WHERE s.id_hash=guest.id_hash AND a.id=$4
                   AND guest.idle_expires_at>clock_timestamp()
                   AND guest.absolute_expires_at>clock_timestamp()
                 RETURNING s.session_id, guest.csrf_token, guest.idle_expires_at, guest.absolute_expires_at,
                           guest.user_agent_summary, guest.ip
             ), receipt AS (
             INSERT INTO web_sessions
                (id_hash,csrf_token,idle_expires_at,absolute_expires_at,user_agent_summary,ip,data)
             SELECT $6,csrf_token,LEAST(idle_expires_at,clock_timestamp()+interval '60 seconds'),
                    LEAST(idle_expires_at,absolute_expires_at,clock_timestamp()+interval '60 seconds'),
                    user_agent_summary,ip,
                    jsonb_build_object('mfa_retry_account',$4,'mfa_retry_receipt',encode($9,'hex'))
             FROM rotated WHERE $9::bytea IS NOT NULL
             ) SELECT session_id FROM rotated",
        )
        .bind(&browser.previous_hash)
        .bind(digest(&response.session))
        .bind(random_token()?)
        .bind(auth.account)
        .bind(auth.grant)
        .bind(digest(&browser.retry_token))
        .bind(matches!(factor, Factor::Device { .. }))
        .bind(challenge)
        .bind(sealed)
        .fetch_one(&mut **tx)
        .await?;
        Ok(response)
    }

    pub async fn retry_browser(
        &self,
        browser: &BrowserProof<'_>,
        account: AccountId,
        factor: Factor<'_>,
    ) -> Result<Option<LoginResponse>, sqlx::Error> {
        let mut tx = oteryn_db::transaction::begin_mutation(&self.pool).await?;
        let response = self
            .retry_browser_in(&mut tx, browser, account, factor)
            .await?;
        if response.is_none() {
            Self::audit(&mut tx, Some(account), "mfa.refused").await?;
        }
        tx.commit().await?;
        Ok(response)
    }

    async fn retry_browser_in(
        &self,
        tx: &mut Tx<'_>,
        browser: &BrowserProof<'_>,
        account: AccountId,
        factor: Factor<'_>,
    ) -> Result<Option<LoginResponse>, sqlx::Error> {
        if !valid_token(browser.attempt) {
            return Ok(None);
        }
        let Some(hash) = Self::lock(tx, account).await? else {
            return Ok(None);
        };
        let receipt: Option<Vec<u8>> = sqlx::query_scalar(
            "SELECT decode(data->>'mfa_retry_receipt','hex') FROM web_sessions
             WHERE id_hash=$1 AND account_id IS NULL AND data->>'mfa_retry_account'=$2::uuid::text
               AND idle_expires_at>clock_timestamp() AND absolute_expires_at>clock_timestamp()",
        )
        .bind(digest(&browser.retry_token))
        .bind(account)
        .fetch_optional(&mut **tx)
        .await?;
        let Some(receipt) = receipt else {
            return Ok(None);
        };
        let Receipt {
            proof,
            mut response,
        }: Receipt<LoginResponse> =
            serde_json::from_slice(&self.decrypt(account, &receipt)?).map_err(|_| error())?;
        let expected = self.browser_proof_mac(browser, &factor)?;
        if response.staff != browser.staff || !bool::from(proof.ct_eq(&expected)) {
            return Ok(None);
        }

        if let Factor::Device { credentials, .. } = &factor {
            // Device-cookie retries also need the current password. Keep
            // password verifiers out of the receipt.
            let email_matches: bool =
                sqlx::query_scalar("SELECT email=$2 FROM accounts WHERE id=$1")
                    .bind(account)
                    .bind(crate::accounts::normalize_email(&credentials.email))
                    .fetch_one(&mut **tx)
                    .await?;
            if !email_matches || !Self::password(&credentials.password, &hash).await? {
                return Ok(None);
            }
        }

        let grant: Option<String> = sqlx::query_scalar(
            "WITH live AS MATERIALIZED (
                SELECT data, authorization_generation, idle_expires_at, absolute_expires_at
                FROM web_sessions WHERE id_hash=$1 AND account_id=$2 FOR SHARE
             )
             SELECT s.data->>'mfa_grant' FROM live s JOIN accounts a ON a.id=$2
             WHERE s.authorization_generation=a.native_security_generation AND s.data ? 'mfa_grant'
               AND s.idle_expires_at>clock_timestamp() AND s.absolute_expires_at>clock_timestamp()",
        )
        .bind(digest(&response.session))
        .bind(account)
        .fetch_optional(&mut **tx)
        .await?;
        let Some(grant) = grant else {
            return Ok(None);
        };
        if !self.satisfied_in_transaction(tx, account, &grant).await? {
            return Ok(None);
        }
        if let Some(device) = &response.trusted
            && Self::valid(tx, device, "trusted")
                .await?
                .is_none_or(|(id, _, _)| id != account)
        {
            if matches!(factor, Factor::Device { .. }) {
                return Ok(None);
            }
            response.trusted = None;
        }
        Ok(Some(response))
    }
}
