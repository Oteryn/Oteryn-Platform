//! Transactional registration with identical public results for existing addresses.
use crate::{
    accounts::{AccountId, Accounts, normalize_email},
    consents::{self, ConsentConfig},
    password, verify,
};
use futures_util::future::BoxFuture;
use serde::Deserialize;
use sqlx::{PgPool, Postgres, Transaction};
use std::net::IpAddr;

#[derive(Default, Deserialize)]
#[serde(default)]
pub struct Registration {
    pub email: String,
    pub password: String,
    pub password_confirmation: String,
    pub terms: Option<String>,
    pub privacy: Option<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("registration closed")]
    Closed,
    #[error("signup legal editions unavailable")]
    LegalUnavailable,
    #[error(transparent)]
    Backend(#[from] sqlx::Error),
}

/// Validate a normalized address before writing a verification destination.
/// Address literals are refused here, not left to the mail library's parser.
pub fn valid_verification_email(email: &str) -> bool {
    let options = email_address::Options::default()
        .without_display_text()
        .without_domain_literal();
    email.len() <= 254
        && email.is_ascii()
        && email_address::EmailAddress::parse_with_options(email, options).is_ok()
        && oteryn_notify::smtp::valid_recipient(email)
}

/// Field names and translation keys, never submitted credential values.
pub fn validate(input: &Registration, config: &ConsentConfig) -> Vec<(&'static str, &'static str)> {
    let mut errors = Vec::new();
    let email = normalize_email(&input.email);
    if email.starts_with('"') || !valid_verification_email(&email) {
        errors.push(("email", "register-email-error"));
    }
    if !password::valid(&input.password) {
        errors.push(("password", "register-password-error"));
    }
    if input.password != input.password_confirmation {
        errors.push(("password_confirmation", "register-confirm-error"));
    }
    if input.terms.as_deref() != Some(config.terms_version.as_str()) {
        errors.push(("terms", "register-consent-error"));
    }
    if input.privacy.as_deref() != Some(config.privacy_version.as_str()) {
        errors.push(("privacy", "register-consent-error"));
    }
    errors
}
/// None means an existing account; callers must never authenticate that account.
pub async fn register(
    pool: &PgPool,
    input: Registration,
    config: &ConsentConfig,
    locale: &str,
    ip: Option<IpAddr>,
) -> Result<Option<AccountId>, Error> {
    register_with(pool, input, config, locale, ip, |_, _| {
        Box::pin(async { Ok(()) })
    })
    .await
}

/// Runs `on_created` with the new account ID and the signup transaction after
/// recording consent and verification. An existing account returns `None`
/// without invoking the operation.
///
/// Use the supplied transaction for all writes, leave commit to registration,
/// and avoid external side effects. An operation error rolls back all writes.
/// The caller can use its own error type to preserve operation failures.
pub async fn register_with<E, F>(
    pool: &PgPool,
    input: Registration,
    config: &ConsentConfig,
    locale: &str,
    ip: Option<IpAddr>,
    on_created: F,
) -> Result<Option<AccountId>, E>
where
    E: From<Error>,
    F: for<'a> FnOnce(&'a mut Transaction<'_, Postgres>, AccountId) -> BoxFuture<'a, Result<(), E>>
        + Send,
{
    if !config.validate() || !validate(&input, config).is_empty() || !matches!(locale, "pl" | "en")
    {
        return Err(Error::Backend(sqlx::Error::Protocol("invalid registration".into())).into());
    }
    crate::abuse::check_password(pool, &input.password)
        .await
        .map_err(|error| match error {
            crate::abuse::Error::Disabled => Error::Closed,
            _ => sqlx::Error::Protocol("registration protection refused".into()).into(),
        })?;
    // Hash on both paths, outside the asynchronous executor and before checking uniqueness.
    let hash = tokio::task::spawn_blocking(move || password::hash(&input.password))
        .await
        .map_err(|_| sqlx::Error::Protocol("password hashing unavailable".into()))
        .and_then(|result| result.map_err(sqlx::Error::Protocol))
        .map_err(Error::from)?;
    let mut tx = pool.begin().await.map_err(Error::from)?;
    let open: bool = sqlx::query_scalar(
        "SELECT enabled FROM registration_abuse_policy WHERE singleton FOR SHARE",
    )
    .fetch_one(&mut *tx)
    .await
    .map_err(Error::from)?;
    if !open {
        return Err(Error::Closed.into());
    }
    let editions = config
        .check_publication(&mut *tx, locale)
        .await
        .map_err(|_| Error::LegalUnavailable)?;
    let account = Accounts::create(&mut tx, &input.email, &hash, locale)
        .await
        .map_err(Error::from)?;
    if let Some(account) = account {
        consents::record(&mut tx, account.id, &editions, ip)
            .await
            .map_err(Error::from)?;
        verify::issue(&mut tx, account.id, locale)
            .await
            .map_err(Error::from)?;
        on_created(&mut tx, account.id).await?;
        tx.commit().await.map_err(Error::from)?;
        Ok(Some(account.id))
    } else {
        let email = normalize_email(&input.email);
        let recipient: Option<AccountId> = sqlx::query_scalar(
            "SELECT id FROM accounts
             WHERE lower(email)=$1 AND status IN ('active','pending_verification','suspended')
             FOR UPDATE",
        )
        .bind(&email)
        .fetch_optional(&mut *tx)
        .await
        .map_err(Error::from)?;
        if let Some(id) = recipient {
            let payload =
                serde_json::json!({"account_id":id,"locale":locale,"email":email}).to_string();
            oteryn_db::outbox::enqueue(
                &mut tx,
                "email.account_exists",
                &payload,
                &uuid::Uuid::now_v7().to_string(),
                sqlx::types::time::OffsetDateTime::now_utc(),
                5,
            )
            .await
            .map_err(Error::from)?;
        }
        tx.commit().await.map_err(Error::from)?;
        Ok(None)
    }
}

impl std::fmt::Debug for Registration {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Registration").finish_non_exhaustive()
    }
}
