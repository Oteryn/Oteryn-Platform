//! Platform-local MFA. Callers must charge the public T04a policies before mutations.
//! SOURCE: app/Identity/Mfa/MfaCodeConsumer.php and PendingMfaLogin.php (behavior).
use crate::{AccountId, login::Credentials, password};
use aes_gcm::{
    Aes256Gcm, KeyInit, Nonce,
    aead::{Aead, Payload},
};
use sha2::{Digest, Sha256};
use sqlx::{PgPool, Postgres, Transaction};
use subtle::ConstantTimeEq;
use totp_rs::{Algorithm, Builder};
use uuid::Uuid;

/// Whether browser login mounts the MFA challenge used by staff.
pub fn challenge_enabled(lookup: &dyn Fn(&str) -> Option<String>) -> bool {
    ["OTERYN_ACCOUNT_MFA", "OTERYN_ACCOUNT_LOGIN"]
        .into_iter()
        .all(|key| lookup(key).as_deref() == Some("true"))
}

type Tx<'a> = Transaction<'a, Postgres>;
const DUMMY_PASSWORD_HASH: &str = "$argon2id$v=19$m=19456,t=2,p=1$M0Iyek83amFsS1J0cWNnLg$5wDTmQ1PJJorXDWlZfJnbjZkEATuPz4DMxaPpZ9azV0";
static RECOVERY_HASH_SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);
/// Session adapters use this key with their typed server-side session API.
pub const SESSION_GRANT_KEY: &str = "mfa_grant";
/// An authorization snapshot, never a checked-out connection or an open transaction.
/// Revalidate after rotating the session to close concurrent credential-change races.
pub struct SessionAuthorization {
    pub account: AccountId,
    password_hash: String,
    security_generation: i64,
    grant: Option<String>,
}
#[derive(Debug)]
pub enum Login {
    Challenge(Challenge),
    Password(SessionAuthorization),
}

enum LoginMode {
    PasswordOnly,
    ChallengeOnly,
    Browser { step_up: Option<AccountId> },
}

impl SessionAuthorization {
    pub fn generation(&self) -> i64 {
        self.security_generation
    }
    pub async fn current(&self, mfa: &Mfa) -> Result<bool, sqlx::Error> {
        let Some(grant) = &self.grant else {
            let mut connection = mfa.pool.acquire().await?;
            return self.password_current_in(&mut connection).await;
        };
        let current: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM accounts WHERE id=$1 AND native_security_generation=$2)",
        )
        .bind(self.account)
        .bind(self.security_generation)
        .fetch_one(&mfa.pool)
        .await?;
        Ok(current && mfa.satisfied(self.account, grant).await?)
    }

    /// Whether the account still allows this password sign-in. On a transaction
    /// that holds the account row, the answer stays true until that transaction
    /// ends. A proof with a second factor needs [`Self::current`] and is refused.
    pub async fn password_current_in(
        &self,
        connection: &mut sqlx::PgConnection,
    ) -> Result<bool, sqlx::Error> {
        if self.grant.is_some() {
            return Ok(false);
        }
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM accounts WHERE id=$1 AND native_security_generation=$2 AND password_hash=$3 AND status='active' AND email_verified_at IS NOT NULL AND login_mfa_required=false)")
            .bind(self.account).bind(self.security_generation).bind(&self.password_hash).fetch_one(connection).await
    }
}

fn error() -> sqlx::Error {
    sqlx::Error::Protocol("MFA unavailable".into())
}
pub fn digest(value: &str) -> Vec<u8> {
    Sha256::digest(value.as_bytes()).to_vec()
}
pub fn random_token() -> Result<String, sqlx::Error> {
    let mut bytes = [0; 32];
    getrandom::fill(&mut bytes).map_err(|_| error())?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}
pub(crate) fn valid_token(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|b| b.is_ascii_hexdigit())
}
pub(crate) fn device_label(value: &str) -> Option<&str> {
    let label = value.trim();
    (!label.is_empty() && label.chars().count() <= 48
        && !value.chars().any(|c| c.is_control() || matches!(c, '\u{061c}' | '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2060}'..='\u{206f}' | '\u{feff}')))
        .then_some(label)
}

#[derive(Debug, sqlx::FromRow)]
pub struct RememberedBrowser {
    pub id: String,
    pub label: Option<String>,
    pub created: String,
    pub used: Option<String>,
    pub expires: String,
    pub current: bool,
}

/// Debug always redacts encryption keys and provisioning material.
#[derive(Clone)]
pub struct Mfa {
    pool: PgPool,
    key: [u8; 32],
}
pub struct Enrollment {
    pub secret: String,
}
pub struct Challenge {
    pub token: String,
    pub account: AccountId,
}
pub struct Authenticated {
    pub account: AccountId,
    pub grant: String,
    pub trusted: Option<String>,
}
#[derive(sqlx::FromRow)]
struct State {
    secret: Vec<u8>,
    confirmed: bool,
    last_step: i64,
    generation: Uuid,
}
#[derive(Debug)]
pub enum ManagementAction {
    Replace,
    Remove,
    RotateCodes,
}

pub enum ManagementResult {
    Replacement(String),
    Removed,
    Codes(Vec<String>),
}

impl std::fmt::Debug for ManagementResult {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Replacement(_) => "Replacement([redacted])",
            Self::Removed => "Removed",
            Self::Codes(_) => "Codes([redacted])",
        })
    }
}

async fn queue_code_notice(tx: &mut Tx<'_>, id: AccountId) -> Result<(), sqlx::Error> {
    let (recipient, locale): (String, String) =
        sqlx::query_as("SELECT email,coalesce(mail_locale,locale) FROM accounts WHERE id=$1")
            .bind(id)
            .fetch_one(&mut **tx)
            .await?;
    let (subject, body) = if locale == "pl" {
        (
            "Nowe kody zapasowe",
            "Na Twoim koncie utworzono nowe kody zapasowe. Poprzednie kody już nie działają.",
        )
    } else {
        (
            "New backup codes",
            "New backup codes were created for your account. Your previous codes no longer work.",
        )
    };
    sqlx::query(
        "INSERT INTO notifications(account_id,category,subject,body) VALUES($1,'security',$2,$3)",
    )
    .bind(id)
    .bind(subject)
    .bind(body)
    .execute(&mut **tx)
    .await?;
    let mail: Uuid = sqlx::query_scalar("INSERT INTO email_outbox(account_id,category,recipient,subject,text_body,html_body) VALUES($1,'security',$2,$3,$4,$5) RETURNING id")
        .bind(id).bind(recipient).bind(subject).bind(body).bind(format!("<p>{body}</p>"))
        .fetch_one(&mut **tx).await?;
    oteryn_db::outbox::enqueue(
        tx,
        oteryn_notify::EMAIL_JOB,
        &serde_json::Value::String(mail.to_string()).to_string(),
        &mail.to_string(),
        sqlx::types::time::OffsetDateTime::now_utc(),
        5,
    )
    .await?;
    Ok(())
}

impl Mfa {
    pub fn pool(&self) -> PgPool {
        self.pool.clone()
    }
    pub fn new(pool: PgPool, key: [u8; 32]) -> Self {
        Self { pool, key }
    }
    pub async fn authorize_session(
        &self,
        auth: &Authenticated,
    ) -> Result<Option<SessionAuthorization>, sqlx::Error> {
        let mut transaction = self.pool.begin().await?;
        let Some((account, _, password_hash)) = Self::valid(&mut transaction, &auth.grant, "grant")
            .await?
            .filter(|v| v.0 == auth.account)
        else {
            Self::refuse(transaction, Some(auth.account)).await?;
            return Ok(None);
        };
        let security_generation =
            sqlx::query_scalar("SELECT native_security_generation FROM accounts WHERE id=$1")
                .bind(account)
                .fetch_one(&mut *transaction)
                .await?;
        transaction.commit().await?;
        Ok(Some(SessionAuthorization {
            account,
            security_generation,
            password_hash,
            grant: Some(auth.grant.clone()),
        }))
    }

    pub async fn password_session(
        &self,
        input: Credentials,
    ) -> Result<Option<SessionAuthorization>, sqlx::Error> {
        match self
            .password_login(input, None, LoginMode::PasswordOnly)
            .await?
        {
            Some(Login::Password(session)) => Ok(Some(session)),
            _ => Ok(None),
        }
    }
    pub async fn record_http_refusal(&self, account: AccountId) -> Result<(), sqlx::Error> {
        let mut tx = self.pool.begin().await?;
        Self::audit(&mut tx, Some(account), "mfa.http_refused").await?;
        tx.commit().await
    }
    pub async fn enrolled(&self, id: AccountId) -> Result<bool, sqlx::Error> {
        confirmed(&self.pool, id).await
    }
    /// Configuration uses exactly 64 hexadecimal characters; malformed/missing keys deny startup.
    pub fn configured(pool: PgPool) -> Result<Self, sqlx::Error> {
        Self::configured_from(pool, &|key| std::env::var(key).ok())
    }
    /// [`Self::configured`] reading `OTERYN_MFA_KEY` through `lookup`.
    pub fn configured_from(
        pool: PgPool,
        lookup: &dyn Fn(&str) -> Option<String>,
    ) -> Result<Self, sqlx::Error> {
        let raw = lookup("OTERYN_MFA_KEY").ok_or_else(error)?;
        if !valid_token(&raw) {
            return Err(error());
        }
        let mut key = [0; 32];
        for (i, b) in key.iter_mut().enumerate() {
            *b = u8::from_str_radix(&raw[i * 2..i * 2 + 2], 16).map_err(|_| error())?;
        }
        Ok(Self::new(pool, key))
    }
    fn encrypt(&self, id: AccountId, plain: &[u8]) -> Result<Vec<u8>, sqlx::Error> {
        let cipher = Aes256Gcm::new_from_slice(&self.key).map_err(|_| error())?;
        let mut nonce = [0; 12];
        getrandom::fill(&mut nonce).map_err(|_| error())?;
        let body = cipher
            .encrypt(
                &Nonce::from(nonce),
                Payload {
                    msg: plain,
                    aad: id.as_bytes(),
                },
            )
            .map_err(|_| error())?;
        Ok([nonce.to_vec(), body].concat())
    }
    fn decrypt(&self, id: AccountId, data: &[u8]) -> Result<Vec<u8>, sqlx::Error> {
        if data.len() < 28 {
            return Err(error());
        }
        Aes256Gcm::new_from_slice(&self.key)
            .map_err(|_| error())?
            .decrypt(
                &Nonce::from(<[u8; 12]>::try_from(&data[..12]).map_err(|_| error())?),
                Payload {
                    msg: &data[12..],
                    aad: id.as_bytes(),
                },
            )
            .map_err(|_| error())
    }
    async fn lock(tx: &mut Tx<'_>, id: AccountId) -> Result<Option<String>, sqlx::Error> {
        sqlx::query_scalar("SELECT password_hash FROM accounts WHERE id=$1 AND status='active' AND email_verified_at IS NOT NULL FOR UPDATE").bind(id).fetch_optional(&mut **tx).await
    }
    async fn state(tx: &mut Tx<'_>, id: AccountId) -> Result<Option<State>, sqlx::Error> {
        sqlx::query_as("SELECT secret,confirmed,last_step,generation FROM account_mfa_totp WHERE account_id=$1").bind(id).fetch_optional(&mut **tx).await
    }
    async fn audit(
        tx: &mut Tx<'_>,
        id: Option<AccountId>,
        action: &str,
    ) -> Result<(), sqlx::Error> {
        sqlx::query("INSERT INTO audit_log(actor,action,target,before,after,request_id) VALUES($1,$2,'mfa','{}','{}',$3)").bind(id).bind(action).bind(Uuid::now_v7()).execute(&mut **tx).await?;
        Ok(())
    }
    async fn refuse(tx: Tx<'_>, id: Option<AccountId>) -> Result<(), sqlx::Error> {
        let mut tx = tx;
        Self::audit(&mut tx, id, "mfa.refused").await?;
        tx.commit().await
    }
    async fn refuse_browser(
        mut tx: Tx<'_>,
        actor: &crate::mutation_actor::MutationActor,
    ) -> Result<(), sqlx::Error> {
        Self::audit(&mut tx, Some(actor.account), "mfa.refused").await?;
        if !actor.live_before_commit(&mut tx).await? {
            return tx.rollback().await;
        }
        tx.commit().await
    }
    /// Password hashing may queue, so callers run this before their transaction
    /// and compare the proof with the hash they then lock.
    async fn prove(
        &self,
        id: AccountId,
        password: &str,
    ) -> Result<crate::credentials::PasswordProof, sqlx::Error> {
        let stored: Option<String> = sqlx::query_scalar(
            "SELECT password_hash FROM accounts
             WHERE id=$1 AND status='active' AND email_verified_at IS NOT NULL",
        )
        .bind(id)
        .fetch_optional(&self.pool)
        .await?;
        crate::credentials::prove(stored, password.to_owned()).await
    }
    /// Starts enrollment only for active verified accounts after current-password confirmation.
    pub async fn enroll(
        &self,
        id: impl Into<crate::mutation_actor::MutationActor>,
        password: &str,
    ) -> Result<Option<Enrollment>, sqlx::Error> {
        let mut secret = [0; 20];
        getrandom::fill(&mut secret).map_err(|_| error())?;
        self.enroll_with_secret(id, password, secret).await
    }

    /// Starts enrollment with a fixture-provided secret for the testing seed CLI.
    /// Applies the same active account and current-password checks as enrollment.
    pub async fn enroll_with_secret(
        &self,
        id: impl Into<crate::mutation_actor::MutationActor>,
        password: &str,
        secret: [u8; 20],
    ) -> Result<Option<Enrollment>, sqlx::Error> {
        let actor = id.into();
        let id = actor.account;
        let proof = self.prove(id, password).await?;
        let mut tx = oteryn_db::transaction::begin_mutation(&self.pool).await?;
        let hash = Self::lock(&mut tx, id).await?;
        if !actor.live(&mut tx).await? {
            return Ok(None);
        }

        let state = Self::state(&mut tx, id).await?;
        if hash.is_none()
            || state.is_some_and(|s| s.confirmed)
            || hash.as_deref().is_none_or(|hash| !proof.proves(hash))
        {
            Self::refuse_browser(tx, &actor).await?;
            return Ok(None);
        }
        let encoded = totp_rs::Secret::from(secret).to_base32();
        let encrypted = self.encrypt(id, &secret)?;
        sqlx::query("INSERT INTO account_mfa_totp(account_id,secret) VALUES($1,$2) ON CONFLICT(account_id) DO UPDATE SET secret=$2,last_step=-1,generation=uuidv7(),updated_at=now()").bind(id).bind(encrypted).execute(&mut *tx).await?;
        Self::audit(&mut tx, Some(id), "mfa.enrollment_started").await?;
        if !actor.live_before_commit(&mut tx).await? {
            tx.rollback().await?;
            return Ok(None);
        }
        tx.commit().await?;
        Ok(Some(Enrollment { secret: encoded }))
    }
    fn step(
        &self,
        id: AccountId,
        state: &State,
        code: &str,
        now: u64,
    ) -> Result<Option<i64>, sqlx::Error> {
        let code = code.trim();
        if code.len() != 6 || !code.bytes().all(|b| b.is_ascii_digit()) {
            return Ok(None);
        }
        let totp = Builder::new()
            .with_algorithm(Algorithm::SHA1)
            .with_digits(6)
            .with_skew(1)
            .with_step_duration(30)
            .with_secret(self.decrypt(id, &state.secret)?)
            .build()
            .map_err(|_| error())?;
        let current = now / 30;
        for step in [
            current.saturating_sub(1),
            current,
            current.saturating_add(1),
        ] {
            let step_i = i64::try_from(step).map_err(|_| error())?;
            if step_i > state.last_step
                && bool::from(
                    totp.generate(step * 30)
                        .to_string()
                        .as_bytes()
                        .ct_eq(code.as_bytes()),
                )
            {
                return Ok(Some(step_i));
            }
        }
        Ok(None)
    }
    pub async fn confirm(
        &self,
        id: impl Into<crate::mutation_actor::MutationActor>,
        password: &str,
        code: &str,
    ) -> Result<Option<Vec<String>>, sqlx::Error> {
        self.confirm_with_step_up(id, password, code, "").await
    }

    /// A confirmed authenticator then counts as a step-up for the recovery key,
    /// so while a confirmed key exists the enrolment also needs that key.
    pub async fn confirm_with_step_up(
        &self,
        id: impl Into<crate::mutation_actor::MutationActor>,
        password: &str,
        code: &str,
        step_up: &str,
    ) -> Result<Option<Vec<String>>, sqlx::Error> {
        let actor = id.into();
        let id = actor.account;
        let prepared = if !crate::step_up::may_be_key(step_up) {
            crate::step_up::Prepared::default()
        } else {
            let unavailable = |_| sqlx::Error::Protocol("step-up verification unavailable".into());
            let argon2 = crate::recovery_key::Argon2Slot::acquire()
                .await
                .map_err(unavailable)?;
            crate::step_up::prepare(&self.pool, &argon2, id, step_up)
                .await
                .map_err(unavailable)?
        };
        let proof = self.prove(id, password).await?;
        let mut tx = oteryn_db::transaction::begin_mutation(&self.pool).await?;
        oteryn_db::admin_delivery::lock_authority_writer(&mut tx).await?;
        let hash = Self::lock(&mut tx, id).await?;
        if !actor.live(&mut tx).await? {
            return Ok(None);
        }

        let state = Self::state(&mut tx, id).await?;
        let step = match state.as_ref() {
            Some(s) if !s.confirmed => self.step(id, s, code, now()?)?,
            _ => None,
        };
        if hash.is_none()
            || step.is_none()
            || !crate::step_up::verify(
                &mut tx,
                Some(self),
                id,
                crate::step_up::Action::Totp,
                &prepared,
                step_up,
            )
            .await?
            || hash.as_deref().is_none_or(|hash| !proof.proves(hash))
        {
            Self::refuse_browser(tx, &actor).await?;
            return Ok(None);
        }
        let codes = Self::new_codes(&mut tx, id).await?;
        Self::revoke_non_browser(&mut tx, id).await?;
        Self::audit(&mut tx, Some(id), "mfa.enrolled").await?;
        sqlx::query("SELECT account_id FROM account_mfa_totp WHERE account_id=$1 FOR UPDATE")
            .bind(id)
            .execute(&mut *tx)
            .await?;
        crate::mutation_actor::lock_browser_sessions(&mut tx, id).await?;
        let Some(deadline) = actor.before_rotation(&mut tx).await? else {
            tx.rollback().await?;
            return Ok(None);
        };
        sqlx::query("UPDATE account_mfa_totp SET confirmed=true,confirmed_at=now(),last_step=$2,updated_at=now() WHERE account_id=$1").bind(id).bind(step).execute(&mut *tx).await?;
        // The import/login guard remains the authoritative password-only denial.
        sqlx::query("UPDATE accounts SET login_mfa_required=true,updated_at=now() WHERE id=$1")
            .bind(id)
            .execute(&mut *tx)
            .await?;
        Self::delete_browser_sessions(&mut tx, id).await?;
        if !deadline.still_live(&mut tx).await? {
            tx.rollback().await?;
            return Ok(None);
        }
        tx.commit().await?;
        crate::recovery_key::security_notice(
            &self.pool,
            id,
            oteryn_notify::EmailTemplate::TotpConfirmed,
        )
        .await;
        Ok(Some(codes))
    }
    async fn new_codes(tx: &mut Tx<'_>, id: AccountId) -> Result<Vec<String>, sqlx::Error> {
        let mut codes = Vec::new();
        sqlx::query("DELETE FROM account_recovery_codes WHERE account_id=$1")
            .bind(id)
            .execute(&mut **tx)
            .await?;
        for _ in 0..8 {
            let code = random_token()?;
            sqlx::query("INSERT INTO account_recovery_codes(account_id,code_hash) VALUES($1,$2)")
                .bind(id)
                .bind(digest(&code))
                .execute(&mut **tx)
                .await?;
            codes.push(code);
        }
        Ok(codes)
    }

    pub async fn remaining_codes(&self, id: AccountId) -> Result<i64, sqlx::Error> {
        sqlx::query_scalar("SELECT count(*) FROM account_recovery_codes WHERE account_id=$1")
            .bind(id)
            .fetch_one(&self.pool)
            .await
    }

    /// The pending ciphertext carries a fixed-length fingerprint of its owner browser
    /// identity and credential generation. Older unbound pending replacements fail closed.
    async fn replacement_binding(
        conn: &mut sqlx::PgConnection,
        actor: &crate::mutation_actor::MutationActor,
    ) -> Result<Option<[u8; 32]>, sqlx::Error> {
        Ok(actor
            .ceremony_identity(conn)
            .await?
            .map(|(session, generation)| {
                let mut digest = Sha256::new();
                digest.update(b"oteryn-mfa-replacement-v1");
                digest.update(session);
                digest.update(generation.to_be_bytes());
                digest.finalize().into()
            }))
    }

    /// Prove possession of the existing factor before starting replacement,
    /// removing the factor, or invalidating the old set of recovery codes.
    pub async fn manage(
        &self,
        actor: crate::mutation_actor::MutationActor,
        password: &str,
        code: &str,
        action: ManagementAction,
    ) -> Result<Option<ManagementResult>, sqlx::Error> {
        let id = actor.account;
        let proof = self.prove(id, password).await?;
        let mut tx = oteryn_db::transaction::begin_mutation(&self.pool).await?;
        if !matches!(action, ManagementAction::Replace) {
            oteryn_db::admin_delivery::lock_authority_writer(&mut tx).await?;
        }
        let hash = Self::lock(&mut tx, id).await?;
        if !actor.live(&mut tx).await? {
            return Ok(None);
        }
        let Some(hash) = hash else { return Ok(None) };
        if !proof.proves(&hash) {
            Self::refuse_browser(tx, &actor).await?;
            return Ok(None);
        }
        // Logout does not take the account lock. Recheck and lock the browser
        // row before consuming any proof.
        let Some(binding) = Self::replacement_binding(&mut tx, &actor).await? else {
            return Ok(None);
        };
        if !self.verify_totp_in_connection(&mut tx, id, code).await? {
            Self::refuse_browser(tx, &actor).await?;
            return Ok(None);
        }

        let (result, audit) = match action {
            ManagementAction::Replace => {
                let mut secret = vec![0; 20];
                getrandom::fill(&mut secret).map_err(|_| error())?;
                let encoded = totp_rs::Secret::from(secret.as_slice()).to_base32();
                let mut pending = binding.to_vec();
                pending.extend(self.encrypt(id, &secret)?);
                sqlx::query("UPDATE account_mfa_totp SET replacement_secret=$2,replacement_expires_at=clock_timestamp()+interval '10 minutes' WHERE account_id=$1")
                    .bind(id).bind(pending).execute(&mut *tx).await?;
                (
                    ManagementResult::Replacement(encoded),
                    "mfa.replacement_started",
                )
            }
            ManagementAction::Remove => {
                sqlx::query("DELETE FROM account_recovery_codes WHERE account_id=$1")
                    .bind(id)
                    .execute(&mut *tx)
                    .await?;
                (ManagementResult::Removed, "mfa.removed")
            }
            ManagementAction::RotateCodes => {
                let codes = Self::new_codes(&mut tx, id).await?;
                queue_code_notice(&mut tx, id).await?;
                (ManagementResult::Codes(codes), "mfa.recovery_codes_rotated")
            }
        };
        Self::audit(&mut tx, Some(id), audit).await?;
        if matches!(action, ManagementAction::Replace) {
            if !actor.live_before_commit(&mut tx).await? {
                tx.rollback().await?;
                return Ok(None);
            }
        } else {
            Self::revoke_non_browser(&mut tx, id).await?;
            crate::mutation_actor::lock_browser_sessions(&mut tx, id).await?;
            let Some(deadline) = actor.before_rotation(&mut tx).await? else {
                tx.rollback().await?;
                return Ok(None);
            };
            if matches!(action, ManagementAction::Remove) {
                sqlx::query("DELETE FROM account_mfa_totp WHERE account_id=$1")
                    .bind(id)
                    .execute(&mut *tx)
                    .await?;
                sqlx::query(
                    "UPDATE accounts SET login_mfa_required=false,updated_at=now() WHERE id=$1",
                )
                .bind(id)
                .execute(&mut *tx)
                .await?;
            }
            Self::delete_browser_sessions(&mut tx, id).await?;
            if !deadline.still_live(&mut tx).await? {
                tx.rollback().await?;
                return Ok(None);
            }
        }
        tx.commit().await?;
        Ok(Some(result))
    }

    pub async fn confirm_replacement(
        &self,
        actor: crate::mutation_actor::MutationActor,
        password: &str,
        code: &str,
    ) -> Result<Option<Vec<String>>, sqlx::Error> {
        let id = actor.account;
        let proof = self.prove(id, password).await?;
        let mut tx = oteryn_db::transaction::begin_mutation(&self.pool).await?;
        oteryn_db::admin_delivery::lock_authority_writer(&mut tx).await?;
        let hash = Self::lock(&mut tx, id).await?;
        let Some(binding) = Self::replacement_binding(&mut tx, &actor).await? else {
            return Ok(None);
        };
        let replacement: Option<State> = sqlx::query_as("SELECT replacement_secret AS secret,confirmed,-1::bigint AS last_step,generation FROM account_mfa_totp WHERE account_id=$1 AND confirmed AND replacement_expires_at>clock_timestamp()")
            .bind(id).fetch_optional(&mut *tx).await?;
        let Some(mut replacement) = replacement else {
            return Ok(None);
        };
        let Some(ciphertext) = replacement.secret.strip_prefix(binding.as_slice()) else {
            return Ok(None);
        };
        replacement.secret = ciphertext.to_vec();
        let step = self.step(id, &replacement, code, now()?)?;
        if hash.is_none()
            || step.is_none()
            || hash.as_deref().is_none_or(|hash| !proof.proves(hash))
        {
            Self::refuse_browser(tx, &actor).await?;
            return Ok(None);
        }
        let codes = Self::new_codes(&mut tx, id).await?;
        Self::revoke_non_browser(&mut tx, id).await?;
        Self::audit(&mut tx, Some(id), "mfa.replaced").await?;
        sqlx::query("SELECT account_id FROM account_mfa_totp WHERE account_id=$1 FOR UPDATE")
            .bind(id)
            .execute(&mut *tx)
            .await?;
        crate::mutation_actor::lock_browser_sessions(&mut tx, id).await?;
        let Some(deadline) = actor.before_rotation(&mut tx).await? else {
            tx.rollback().await?;
            return Ok(None);
        };
        let updated = sqlx::query("UPDATE account_mfa_totp SET secret=$3,replacement_secret=NULL,replacement_expires_at=NULL,generation=uuidv7(),confirmed_at=now(),last_step=$2,updated_at=now() WHERE account_id=$1 AND replacement_expires_at>clock_timestamp()")
            .bind(id).bind(step).bind(replacement.secret).execute(&mut *tx).await?;
        if updated.rows_affected() != 1 {
            return Ok(None);
        }
        Self::delete_browser_sessions(&mut tx, id).await?;
        if !deadline.still_live(&mut tx).await? {
            tx.rollback().await?;
            return Ok(None);
        }
        tx.commit().await?;
        crate::recovery_key::security_notice(
            &self.pool,
            id,
            oteryn_notify::EmailTemplate::TotpConfirmed,
        )
        .await;
        Ok(Some(codes))
    }

    async fn revoke_non_browser(tx: &mut Tx<'_>, id: AccountId) -> Result<(), sqlx::Error> {
        sqlx::query("DELETE FROM account_mfa_tokens WHERE account_id=$1")
            .bind(id)
            .execute(&mut **tx)
            .await?;
        // A game OAuth code approved before MFA carries no MFA proof; the
        // families it would open get the new generation, so refuse it here.
        sqlx::query("UPDATE oauth_authorization_codes SET revoked_at=now(),updated_at=now() WHERE account_id=$1 AND revoked_at IS NULL")
            .bind(id)
            .execute(&mut **tx)
            .await?;
        Ok(())
    }
    async fn delete_browser_sessions(tx: &mut Tx<'_>, id: AccountId) -> Result<(), sqlx::Error> {
        sqlx::query("DELETE FROM web_sessions WHERE account_id=$1")
            .bind(id)
            .execute(&mut **tx)
            .await?;
        Ok(())
    }
    /// Disable MFA without issuing a session or changing the password. The
    /// recovery proof and every revocation commit under the same account lock.
    pub async fn disable_with_recovery_key(
        &self,
        email: &str,
        recovery_key: &str,
    ) -> Result<bool, sqlx::Error> {
        let email = crate::accounts::normalize_email(email);
        if email.len() > 254
            || !email.is_ascii()
            || !email_address::EmailAddress::is_valid(&email)
            || recovery_key.is_empty()
            || recovery_key.len() > 160
        {
            return Ok(false);
        }
        let permit = RECOVERY_HASH_SLOTS.acquire().await.map_err(|_| error())?;
        // The caller counted this attempt; start on a connection that answers now.
        let stored: Option<(AccountId, String)> = sqlx::query_as(
            "SELECT a.id,k.key_hash FROM accounts a
             JOIN account_recovery_keys k ON k.account_id=a.id
             WHERE lower(a.email)=$1 AND a.status='active'
             AND a.email_verified_at IS NOT NULL AND a.login_mfa_required
             AND k.confirmed_at IS NOT NULL AND k.used_at IS NULL AND k.revoked_at IS NULL",
        )
        .bind(&email)
        .fetch_optional(&mut *oteryn_db::tested_connection(&self.pool).await?)
        .await?;
        // Every other account does the same work before the same refusal.
        let hash = stored
            .as_ref()
            .map_or(DUMMY_PASSWORD_HASH, |(_, hash)| hash.as_str())
            .to_owned();
        let raw = crate::recovery_key::normalize(recovery_key);
        let verified = password::run_blocking(move || {
            // Cancellation must not free an Argon2 slot before its work ends.
            let _permit = permit;
            password::verify(&raw, &hash)
        })
        .await?;
        let Some((id, key_hash)) = stored.filter(|_| verified) else {
            return Ok(false);
        };
        let mut tx = oteryn_db::transaction::begin_mutation(&self.pool).await?;
        oteryn_db::admin_delivery::lock_authority_writer(&mut tx).await?;
        // Hashing ran without a lock: recheck the account, then the exact key.
        let account: Option<AccountId> = sqlx::query_scalar(
            "SELECT id FROM accounts WHERE id=$1 AND lower(email)=$2 AND status='active'
             AND email_verified_at IS NOT NULL AND login_mfa_required FOR UPDATE",
        )
        .bind(id)
        .bind(&email)
        .fetch_optional(&mut *tx)
        .await?;
        let current: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM account_recovery_keys WHERE account_id=$1 AND key_hash=$2
             AND confirmed_at IS NOT NULL AND used_at IS NULL AND revoked_at IS NULL)",
        )
        .bind(id)
        .bind(&key_hash)
        .fetch_one(&mut *tx)
        .await?;
        if account.is_none() || !current {
            return Ok(false);
        }

        // Account triggers revoke web sessions and fence native credentials.
        for statement in [
            "UPDATE account_recovery_keys SET used_at=now(),updated_at=now() WHERE account_id=$1",
            "UPDATE accounts SET login_mfa_required=false,updated_at=now() WHERE id=$1",
            "DELETE FROM account_mfa_totp WHERE account_id=$1",
            "DELETE FROM account_recovery_codes WHERE account_id=$1",
            "INSERT INTO account_recovery_key_events (account_id,kind) VALUES ($1,'used')",
        ] {
            sqlx::query(statement).bind(id).execute(&mut *tx).await?;
        }
        crate::recovery_key::revoke_authorizations(&mut tx, id).await?;
        Self::audit(&mut tx, Some(id), "mfa.disabled_by_recovery").await?;
        tx.commit().await?;
        Ok(true)
    }

    async fn token(
        tx: &mut Tx<'_>,
        id: AccountId,
        state: &State,
        hash: &str,
        purpose: &str,
        parent: Option<&str>,
        seconds: i32,
    ) -> Result<String, sqlx::Error> {
        let token = random_token()?;
        sqlx::query(
            "INSERT INTO account_mfa_tokens(token_hash,account_id,generation,credential_hash,purpose,parent_hash,expires_at,created_at)
             SELECT $1,$2,$3,$4,$5,$6,
                    (CASE WHEN $5='email' THEN issued.at ELSE now() END) + make_interval(secs=>$7),
                    issued.at
             FROM (SELECT clock_timestamp() AS at) issued",
        )
        .bind(digest(&token))
        .bind(id)
        .bind(state.generation)
        .bind(digest(hash))
        .bind(purpose)
        .bind(parent.map(digest))
        .bind(f64::from(seconds))
        .execute(&mut **tx)
        .await?;
        Ok(token)
    }
    /// Password validation never creates an authenticated session. Unknown accounts do equal-cost hashing.
    pub async fn begin_login(&self, input: &Credentials) -> Result<Option<Challenge>, sqlx::Error> {
        self.begin_login_for(input, None).await
    }

    pub async fn begin_login_for(
        &self,
        input: &Credentials,
        actor: Option<&crate::mutation_actor::MutationActor>,
    ) -> Result<Option<Challenge>, sqlx::Error> {
        match self
            .password_login(input.clone(), actor, LoginMode::ChallengeOnly)
            .await?
        {
            Some(Login::Challenge(challenge)) => Ok(Some(challenge)),
            _ => Ok(None),
        }
    }

    pub async fn browser_login(
        &self,
        input: Credentials,
        actor: Option<&crate::mutation_actor::MutationActor>,
        step_up: Option<AccountId>,
    ) -> Result<Option<Login>, sqlx::Error> {
        self.password_login(input, actor, LoginMode::Browser { step_up })
            .await
    }

    async fn password_login(
        &self,
        input: Credentials,
        actor: Option<&crate::mutation_actor::MutationActor>,
        mode: LoginMode,
    ) -> Result<Option<Login>, sqlx::Error> {
        // Confirmations by an existing actor must retain that actor's session.
        let proof =
            crate::login::verify_password(&self.pool, password::gate(), input, actor.is_none())
                .await?;
        let mut tx = self.pool.begin().await?;
        let Some(proof) = proof else {
            Self::refuse(tx, None).await?;
            return Ok(None);
        };
        let account = proof.account;
        let id = account.id;
        if actor.is_some_and(|actor| actor.account != id) {
            return Ok(None);
        }
        if proof.replacement.is_some() {
            oteryn_db::admin_delivery::lock_authority_writer(&mut tx).await?;
        }
        let required: Option<bool> = sqlx::query_scalar(
            "SELECT login_mfa_required FROM accounts WHERE id=$1 AND password_hash=$2
             AND native_security_generation=$3 AND status='active' AND email_verified_at IS NOT NULL FOR UPDATE"
        ).bind(id).bind(&account.password_hash).bind(account.native_security_generation).fetch_optional(&mut *tx).await?;
        let Some(required) = required else {
            Self::refuse(tx, None).await?;
            return Ok(None);
        };
        let state = Self::state(&mut tx, id)
            .await?
            .filter(|state| state.confirmed);
        let allowed = match mode {
            LoginMode::ChallengeOnly => state.is_some(),
            LoginMode::PasswordOnly => !required && state.is_none(),
            LoginMode::Browser {
                step_up: Some(owner),
            } => owner == id && state.is_some(),
            LoginMode::Browser { step_up: None } => !required || state.is_some(),
        };
        if !allowed {
            Self::refuse(tx, None).await?;
            return Ok(None);
        }
        let (hash, security_generation) = if let Some(hash) = proof.replacement {
            // Credential triggers retire old tokens and advance the generation.
            let generation = sqlx::query_scalar("UPDATE accounts SET password_hash=$2,updated_at=now() WHERE id=$1 RETURNING native_security_generation")
                .bind(id).bind(&hash).fetch_one(&mut *tx).await?;
            (hash, generation)
        } else {
            (account.password_hash, account.native_security_generation)
        };
        let login = if let Some(state) = state {
            let token = Self::token(&mut tx, id, &state, &hash, "challenge", None, 300).await?;
            Self::audit(&mut tx, Some(id), "mfa.challenge_started").await?;
            Login::Challenge(Challenge { token, account: id })
        } else {
            Self::audit(&mut tx, Some(id), "mfa.password_login").await?;
            Login::Password(SessionAuthorization {
                account: id,
                security_generation,
                password_hash: hash,
                grant: None,
            })
        };
        if let Some(actor) = actor
            && !actor.live_before_commit(&mut tx).await?
        {
            tx.rollback().await?;
            return Ok(None);
        }
        tx.commit().await?;
        Ok(Some(login))
    }
    async fn valid(
        tx: &mut Tx<'_>,
        token: &str,
        purpose: &str,
    ) -> Result<Option<(AccountId, State, String)>, sqlx::Error> {
        if !valid_token(token) {
            return Ok(None);
        }
        let id: Option<AccountId> = sqlx::query_scalar(
            "SELECT account_id FROM account_mfa_tokens WHERE token_hash=$1 AND purpose=$2",
        )
        .bind(digest(token))
        .bind(purpose)
        .fetch_optional(&mut **tx)
        .await?;
        let Some(id) = id else {
            return Ok(None);
        };
        let hash = Self::lock(tx, id).await?;
        let state = Self::state(tx, id).await?;
        let (Some(hash), Some(state)) = (hash, state) else {
            return Ok(None);
        };
        let valid:bool=sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM account_mfa_tokens WHERE token_hash=$1 AND purpose=$2 AND expires_at>clock_timestamp() AND generation=$3 AND credential_hash=$4)").bind(digest(token)).bind(purpose).bind(state.generation).bind(digest(&hash)).fetch_one(&mut **tx).await?;
        Ok((valid && state.confirmed).then_some((id, state, hash)))
    }
    pub async fn pending_account(&self, token: &str) -> Result<Option<AccountId>, sqlx::Error> {
        let mut tx = self.pool.begin().await?;
        Ok(Self::valid(&mut tx, token, "challenge").await?.map(|v| v.0))
    }
    pub async fn complete(
        &self,
        challenge: &str,
        code: &str,
        remember: bool,
    ) -> Result<Option<Authenticated>, sqlx::Error> {
        let mut tx = self.pool.begin().await?;
        let result = self.complete_in(&mut tx, challenge, code, remember).await?;
        tx.commit().await?;
        Ok(result)
    }

    /// Keep factor consumption and the caller's browser session in one transaction.
    pub async fn complete_in(
        &self,
        tx: &mut Tx<'_>,
        challenge: &str,
        code: &str,
        remember: bool,
    ) -> Result<Option<Authenticated>, sqlx::Error> {
        self.complete_browser_in(tx, challenge, code, remember, false)
            .await
    }

    pub async fn complete_step_up_in(
        &self,
        tx: &mut Tx<'_>,
        challenge: &str,
        code: &str,
    ) -> Result<Option<Authenticated>, sqlx::Error> {
        self.complete_browser_in(tx, challenge, code, false, true)
            .await
    }

    async fn complete_browser_in(
        &self,
        tx: &mut Tx<'_>,
        challenge: &str,
        code: &str,
        remember: bool,
        step_up: bool,
    ) -> Result<Option<Authenticated>, sqlx::Error> {
        let Some((id, state, hash)) = Self::valid(tx, challenge, "challenge").await? else {
            Self::audit(tx, None, "mfa.refused").await?;
            return Ok(None);
        };
        let code = code.trim();
        let mut factor = "totp";
        let accepted = if let Some(step) = self.step(id, &state, code, now()?)? {
            sqlx::query(
                "UPDATE account_mfa_totp SET last_step=$2,updated_at=now() WHERE account_id=$1",
            )
            .bind(id)
            .bind(step)
            .execute(&mut **tx)
            .await?;
            true
        } else if !step_up && valid_token(code) {
            let used = sqlx::query(
                "DELETE FROM account_recovery_codes WHERE account_id=$1 AND code_hash=$2",
            )
            .bind(id)
            .bind(digest(&code.to_ascii_lowercase()))
            .execute(&mut **tx)
            .await?
            .rows_affected();
            if used == 1 {
                factor = "recovery";
            }
            // E-mailed codes prove only control of the mailbox, which can also
            // reset the password, so they never complete a challenge.
            used == 1
        } else {
            false
        };
        if !accepted {
            Self::audit(tx, Some(id), "mfa.refused").await?;
            return Ok(None);
        }
        let consumed = sqlx::query(
            "DELETE FROM account_mfa_tokens WHERE token_hash=$1 AND expires_at>clock_timestamp()",
        )
        .bind(digest(challenge))
        .execute(&mut **tx)
        .await?;
        if consumed.rows_affected() != 1 {
            return Ok(None);
        }
        sqlx::query("DELETE FROM account_mfa_tokens WHERE purpose='email' AND parent_hash=$1")
            .bind(digest(challenge))
            .execute(&mut **tx)
            .await?;
        let grant = Self::token(tx, id, &state, &hash, "grant", None, 86400).await?;
        let trusted = if remember {
            Some(Self::token(tx, id, &state, &hash, "trusted", None, 30 * 86400).await?)
        } else {
            None
        };
        let action = if step_up {
            "mfa.step_up.totp".to_owned()
        } else {
            format!("mfa.login.{factor}")
        };
        Self::audit(tx, Some(id), &action).await?;
        Ok(Some(Authenticated {
            account: id,
            grant,
            trusted,
        }))
    }
    /// Trusted devices still require the password and a live, single-use login challenge.
    pub async fn trust(
        &self,
        challenge: &str,
        device: &str,
    ) -> Result<Option<Authenticated>, sqlx::Error> {
        let mut tx = self.pool.begin().await?;
        let result = self.trust_in(&mut tx, challenge, device).await?;
        tx.commit().await?;
        Ok(result)
    }

    /// Keep factor consumption and the caller's browser session in one transaction.
    pub async fn trust_in(
        &self,
        tx: &mut Tx<'_>,
        challenge: &str,
        device: &str,
    ) -> Result<Option<Authenticated>, sqlx::Error> {
        let Some((id, state, hash)) = Self::valid(tx, challenge, "challenge").await? else {
            Self::audit(tx, None, "mfa.refused").await?;
            return Ok(None);
        };
        // Rotate only a live credential for this account. A concurrent expiry
        // sweep can win the row lock, leaving the challenge available for MFA.
        let mut attempt = sqlx::Acquire::begin(&mut **tx).await?;
        let rotated = random_token()?;
        let changed = sqlx::query(
            "UPDATE account_mfa_tokens SET token_hash=$5,
                parent_hash=COALESCE(parent_hash,token_hash),updated_at=clock_timestamp()
             WHERE token_hash=$1 AND account_id=$2 AND purpose='trusted'
                AND expires_at>clock_timestamp() AND generation=$3 AND credential_hash=$4",
        )
        .bind(digest(device))
        .bind(id)
        .bind(state.generation)
        .bind(digest(&hash))
        .bind(digest(&rotated))
        .execute(&mut *attempt)
        .await?;
        if changed.rows_affected() != 1 {
            attempt.rollback().await?;
            Self::audit(tx, Some(id), "mfa.refused").await?;
            return Ok(None);
        }
        let consumed = sqlx::query(
            "DELETE FROM account_mfa_tokens WHERE token_hash=$1 AND expires_at>clock_timestamp()
             AND EXISTS(SELECT FROM account_mfa_tokens WHERE token_hash=$2 AND expires_at>clock_timestamp())",
        )
        .bind(digest(challenge))
        .bind(digest(&rotated))
        .execute(&mut *attempt)
        .await?;
        if consumed.rows_affected() != 1 {
            // Roll back rotation if either credential expired during the wait.
            attempt.rollback().await?;
            return Ok(None);
        }
        attempt.commit().await?;
        sqlx::query("DELETE FROM account_mfa_tokens WHERE purpose='email' AND parent_hash=$1")
            .bind(digest(challenge))
            .execute(&mut **tx)
            .await?;
        let trusted = Some(rotated);
        let grant = Self::token(tx, id, &state, &hash, "grant", None, 86400).await?;
        Self::audit(tx, Some(id), "mfa.login.trusted").await?;
        Ok(Some(Authenticated {
            account: id,
            grant,
            trusted,
        }))
    }
    /// Denies absent, revoked, expired, foreign and stale credential proofs.
    pub async fn satisfied(&self, id: AccountId, grant: &str) -> Result<bool, sqlx::Error> {
        let mut tx = self.pool.begin().await?;
        self.satisfied_in_transaction(&mut tx, id, grant).await
    }
    /// Read-only grant verification under the caller's transaction. The account
    /// lock is retained through domain/audit commit to serialize revocation.
    pub async fn satisfied_in_transaction(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        id: AccountId,
        grant: &str,
    ) -> Result<bool, sqlx::Error> {
        Self::current_grant(tx, id, grant).await
    }

    async fn current_grant(
        tx: &mut Tx<'_>,
        id: AccountId,
        grant: &str,
    ) -> Result<bool, sqlx::Error> {
        let valid = Self::valid(tx, grant, "grant")
            .await?
            .is_some_and(|v| v.0 == id);
        if !valid {
            return Ok(false);
        }
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM account_mfa_tokens WHERE token_hash=$1 AND expires_at>clock_timestamp() AND created_at<=clock_timestamp())")
            .bind(digest(grant)).fetch_one(&mut **tx).await
    }
    /// Consumes a fresh TOTP counter for an active, verified, enrolled account.
    /// Recovery/email/device proofs are deliberately not accepted for staff elevation.
    pub async fn verify_totp(&self, id: AccountId, code: &str) -> Result<bool, sqlx::Error> {
        let mut tx = self.pool.begin().await?;
        if self.consume_totp(&mut tx, id, code).await?.is_none() {
            Self::refuse(tx, Some(id)).await?;
            return Ok(false);
        }
        tx.commit().await?;
        Ok(true)
    }

    /// Refresh the browser MFA proof with a fresh TOTP on the signed-in account.
    pub async fn refresh_browser_grant(
        &self,
        id: AccountId,
        code: &str,
    ) -> Result<Option<String>, sqlx::Error> {
        let mut tx = self.pool.begin().await?;
        let grant = self.refresh_browser_grant_in(&mut tx, id, code).await?;
        tx.commit().await?;
        Ok(grant)
    }

    pub async fn refresh_browser_grant_in(
        &self,
        tx: &mut Tx<'_>,
        id: AccountId,
        code: &str,
    ) -> Result<Option<String>, sqlx::Error> {
        let Some((hash, state)) = self.consume_totp(tx, id, code).await? else {
            Self::audit(tx, Some(id), "mfa.refused").await?;
            return Ok(None);
        };
        Ok(Some(
            Self::token(tx, id, &state, &hash, "grant", None, 86400).await?,
        ))
    }

    async fn consume_totp(
        &self,
        tx: &mut Tx<'_>,
        id: AccountId,
        code: &str,
    ) -> Result<Option<(String, State)>, sqlx::Error> {
        let Some(hash) = Self::lock(tx, id).await? else {
            return Ok(None);
        };
        let Some(state) = Self::state(tx, id).await?.filter(|state| state.confirmed) else {
            return Ok(None);
        };
        let Some(step) = self.step(id, &state, code, now()?)? else {
            return Ok(None);
        };
        sqlx::query(
            "UPDATE account_mfa_totp SET last_step=$2,updated_at=now() WHERE account_id=$1",
        )
        .bind(id)
        .bind(step)
        .execute(&mut **tx)
        .await?;
        Self::audit(tx, Some(id), "mfa.step_up.totp").await?;
        Ok(Some((hash, state)))
    }
    /// Consume an account-bound TOTP proof under the caller's account lock.
    pub async fn verify_totp_in_connection(
        &self,
        conn: &mut sqlx::PgConnection,
        id: AccountId,
        code: &str,
    ) -> Result<bool, sqlx::Error> {
        let active: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM accounts WHERE id=$1 AND status='active' AND email_verified_at IS NOT NULL)").bind(id).fetch_one(&mut *conn).await?;
        let state: Option<State> = sqlx::query_as("SELECT secret,confirmed,last_step,generation FROM account_mfa_totp WHERE account_id=$1 FOR UPDATE").bind(id).fetch_optional(&mut *conn).await?;
        let step = match state.as_ref() {
            Some(state) if active && state.confirmed => self.step(id, state, code, now()?)?,
            _ => None,
        };
        let Some(step) = step else {
            return Ok(false);
        };
        sqlx::query(
            "UPDATE account_mfa_totp SET last_step=$2,updated_at=now() WHERE account_id=$1",
        )
        .bind(id)
        .bind(step)
        .execute(conn)
        .await?;
        Ok(true)
    }
    /// Safe identifiers only; bearer material is never listed.
    pub async fn devices(&self, id: AccountId) -> Result<Vec<String>, sqlx::Error> {
        sqlx::query_scalar("SELECT encode(COALESCE(parent_hash,token_hash),'hex') FROM account_mfa_tokens WHERE account_id=$1 AND purpose='trusted' AND expires_at>clock_timestamp() ORDER BY created_at DESC,token_hash LIMIT 50").bind(id).fetch_all(&self.pool).await
    }

    pub async fn remembered_browsers(
        pool: &PgPool,
        id: AccountId,
        grant: &str,
        cookie: Option<&str>,
    ) -> Result<Option<Vec<RememberedBrowser>>, sqlx::Error> {
        let mut tx = pool.begin().await?;
        if !Self::current_grant(&mut tx, id, grant).await? {
            return Ok(None);
        }
        let rows = sqlx::query_as(
            "SELECT encode(COALESCE(parent_hash,token_hash),'hex') AS id, label,
             to_char(created_at AT TIME ZONE 'UTC','YYYY-MM-DD HH24:MI') AS created,
             CASE WHEN parent_hash IS NOT NULL THEN to_char(updated_at AT TIME ZONE 'UTC','YYYY-MM-DD HH24:MI') END AS used,
             to_char(expires_at AT TIME ZONE 'UTC','YYYY-MM-DD HH24:MI') AS expires,
             COALESCE(token_hash=$2,false) AS current
             FROM account_mfa_tokens WHERE account_id=$1 AND purpose='trusted'
             AND expires_at>clock_timestamp() ORDER BY created_at DESC,token_hash LIMIT 50")
            .bind(id).bind(cookie.filter(|c| valid_token(c)).map(digest)).fetch_all(&mut *tx).await?;
        tx.commit().await?;
        Ok(Some(rows))
    }

    pub async fn rename_device(
        tx: &mut Tx<'_>,
        actor: crate::mutation_actor::MutationActor,
        grant: &str,
        identifier: &str,
        name: &str,
    ) -> Result<bool, sqlx::Error> {
        let id = actor.account;
        let Some(label) = device_label(name) else {
            return Ok(false);
        };
        if !valid_token(identifier)
            || !Self::current_grant(tx, id, grant).await?
            || !actor.live(tx).await?
        {
            return Ok(false);
        }
        let changed = sqlx::query(
            "UPDATE account_mfa_tokens SET label=$3 WHERE account_id=$1
            AND purpose='trusted' AND COALESCE(parent_hash,token_hash)=decode($2,'hex')
            AND expires_at>clock_timestamp() AND label IS DISTINCT FROM $3",
        )
        .bind(id)
        .bind(identifier)
        .bind(label)
        .execute(&mut **tx)
        .await?
        .rows_affected();
        if changed != 1 {
            return Ok(false);
        }
        Self::audit(tx, Some(id), "mfa.device_renamed").await?;
        actor.live_before_commit(tx).await
    }

    pub async fn remove_device(
        &self,
        id: impl Into<crate::mutation_actor::MutationActor>,
        identifier: &str,
    ) -> Result<bool, sqlx::Error> {
        let mut tx = oteryn_db::transaction::begin_mutation(&self.pool).await?;
        let removed = match self
            .remove_device_in_transaction(&mut tx, id, identifier)
            .await
        {
            Err(sqlx::Error::RowNotFound) => {
                tx.rollback().await?;
                return Ok(false);
            }
            result => result?,
        };
        tx.commit().await?;
        Ok(removed)
    }

    /// Keep the owner lock and device change within the caller's rotation transaction.
    pub async fn remove_device_in_transaction(
        &self,
        tx: &mut Tx<'_>,
        actor: impl Into<crate::mutation_actor::MutationActor>,
        identifier: &str,
    ) -> Result<bool, sqlx::Error> {
        let actor = actor.into();
        let id = actor.account;
        let active = Self::lock(tx, id).await?.is_some();
        if !actor.live(tx).await? {
            return Ok(false);
        }

        let removed = if active && valid_token(identifier) {
            sqlx::query("DELETE FROM account_mfa_tokens WHERE account_id=$1 AND purpose='trusted' AND expires_at>clock_timestamp() AND COALESCE(parent_hash,token_hash)=decode($2,'hex')").bind(id).bind(identifier).execute(&mut **tx).await?.rows_affected()==1
        } else {
            false
        };
        Self::audit(
            tx,
            Some(id),
            if removed {
                "mfa.device_removed"
            } else {
                "mfa.refused"
            },
        )
        .await?;
        if !actor.live_before_commit(tx).await? {
            return Err(sqlx::Error::RowNotFound);
        }
        Ok(removed)
    }
}
fn now() -> Result<u64, sqlx::Error> {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|t| t.as_secs())
        .map_err(|_| error())
}

#[cfg(test)]
#[path = "mfa_tests.rs"]
mod tests;

macro_rules! redacted_debug {
    ($($type:ty),+) => {$ (
        impl std::fmt::Debug for $type {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("Mfa([redacted])")
            }
        }
    )+};
}
redacted_debug!(
    Mfa,
    Enrollment,
    Challenge,
    Authenticated,
    SessionAuthorization
);

/// Bounded expiry cleanup, safe to schedule while account features are disabled.
#[derive(Debug, Clone)]
pub struct MfaCleanup {
    pub pool: PgPool,
}
impl oteryn_db::outbox::Cleanup for MfaCleanup {
    fn clean(&self) -> oteryn_db::outbox::CleanupFuture<'_> {
        Box::pin(async move {
            sqlx::query("DELETE FROM account_mfa_tokens WHERE token_hash IN (SELECT token_hash FROM account_mfa_tokens WHERE expires_at<=now() LIMIT 1000 FOR UPDATE SKIP LOCKED)")
                .execute(&self.pool).await.map_err(|e| e.to_string())?;
            Ok(())
        })
    }
}

/// Authoritative non-secret enrollment fact for account security assessment.
pub async fn confirmed<'e>(
    db: impl sqlx::PgExecutor<'e>,
    id: AccountId,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM account_mfa_totp WHERE account_id=$1 AND confirmed)",
    )
    .bind(id)
    .fetch_one(db)
    .await
}

/// Lock current support evidence until the caller commits its staff action.
pub async fn staff_reset_verified(
    connection: &mut sqlx::PgConnection,
    account: AccountId,
    evidence: Uuid,
) -> Result<bool, sqlx::Error> {
    // Account first, matching credential issuance and revocation lock order.
    sqlx::query("SELECT id FROM accounts WHERE id=$1 FOR UPDATE")
        .bind(account)
        .fetch_one(&mut *connection)
        .await?;
    Ok(sqlx::query_scalar::<_, Uuid>("SELECT e.id FROM support_mfa_reset_evidence e WHERE e.id=$1 AND e.account_id=$2 AND e.consumed_at IS NULL AND e.expires_at>clock_timestamp() AND EXISTS(SELECT 1 FROM tickets t WHERE t.id=e.ticket_id AND t.account_id=e.account_id AND t.category='account') AND EXISTS(SELECT 1 FROM accounts a WHERE a.id=e.verified_by AND a.status='active' AND a.email_verified_at IS NOT NULL) FOR UPDATE OF e")
        .bind(evidence).bind(account).fetch_optional(connection).await?.is_some())
}

/// Consume verified evidence and clear MFA in the staff authorization transaction.
pub async fn staff_reset(
    connection: &mut sqlx::PgConnection,
    account: AccountId,
    evidence: Uuid,
) -> Result<bool, sqlx::Error> {
    if !staff_reset_verified(connection, account, evidence).await? {
        return Ok(false);
    }
    let consumed = sqlx::query("UPDATE support_mfa_reset_evidence SET consumed_at=clock_timestamp() WHERE id=$1 AND account_id=$2 AND consumed_at IS NULL AND expires_at>clock_timestamp()")
        .bind(evidence).bind(account).execute(&mut *connection).await?.rows_affected();
    if consumed != 1 {
        return Ok(false);
    }
    crate::sessions::staff_revoke_all(connection, account).await?;
    for statement in [
        "DELETE FROM account_mfa_tokens WHERE account_id=$1",
        "DELETE FROM account_recovery_codes WHERE account_id=$1",
        "DELETE FROM account_mfa_totp WHERE account_id=$1",
        "UPDATE accounts SET login_mfa_required=false,updated_at=clock_timestamp() WHERE id=$1",
    ] {
        sqlx::query(statement)
            .bind(account)
            .execute(&mut *connection)
            .await?;
    }
    Ok(true)
}
