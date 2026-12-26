//! Password authentication. Call only after charging both login rate limits.
use crate::{
    AccountId,
    accounts::{Accounts, normalize_email},
    password,
};
use serde::Deserialize;
use sqlx::PgPool;

// SOURCE: app/Http/Requests/Identity/LoginIdentityRequest.php; non-credential timing fixture.
const DUMMY_HASH: &str = "$argon2id$v=19$m=19456,t=2,p=1$M0Iyek83amFsS1J0cWNnLg$5wDTmQ1PJJorXDWlZfJnbjZkEATuPz4DMxaPpZ9azV0";

pub fn enabled() -> bool {
    std::env::var("OTERYN_ACCOUNT_LOGIN").as_deref() == Ok("true")
}

/// Availability of the public browser sign-in route.
#[derive(Clone, Copy, Debug)]
pub struct BrowserLogin(pub bool);

impl BrowserLogin {
    pub fn configured() -> Self {
        Self(enabled())
    }
}

#[derive(askama::Template)]
#[template(
    source = r#"<!doctype html><html lang="{{ lang }}"><head><meta name="viewport" content="width=device-width,initial-scale=1"><title>{{ title }}</title><link rel="stylesheet" href="/static/css/tokens.css"><link rel="stylesheet" href="/static/css/components.css"></head><body class="op-theme"><main class="op-card op-stack"><h1>{{ title }}</h1><p role="status">{{ message }}</p></main></body></html>"#,
    ext = "html"
)]
struct RecoveryCompletion<'a> {
    lang: &'a str,
    title: &'a str,
    message: &'a str,
}

pub fn recovery_completion(
    lang: &str,
    title: &str,
    message: &str,
) -> Result<axum::response::Response, axum::http::StatusCode> {
    use askama::Template;
    use axum::{
        http::{StatusCode, header},
        response::{Html, IntoResponse},
    };
    let html = RecoveryCompletion {
        lang,
        title,
        message,
    }
    .render()
    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    Ok((
        [
            (header::CACHE_CONTROL, "no-store"),
            (header::REFERRER_POLICY, "no-referrer"),
        ],
        Html(html),
    )
        .into_response())
}

#[derive(Clone, Default, Deserialize)]
#[serde(default)]
pub struct Credentials {
    pub email: String,
    pub password: String,
}
impl std::fmt::Debug for Credentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Credentials([redacted])")
    }
}
impl Credentials {
    pub fn valid(&self) -> bool {
        let email = normalize_email(&self.email);
        email.len() <= 254
            && email.is_ascii()
            && email_address::EmailAddress::is_valid(&email)
            && !self.password.is_empty()
            && self.password.len() <= 1024
    }
}
/// None is the same refusal for absent, disabled, unverified and MFA-protected accounts.
/// This password-only path never signs in an MFA-protected account; those go through
/// [`crate::mfa::Mfa::begin_login`] and then [`crate::mfa::Mfa::complete`] (or a trusted
/// device), which the web login adapter calls when MFA is configured.
pub async fn authenticate(
    pool: &PgPool,
    input: Credentials,
) -> Result<Option<AccountId>, sqlx::Error> {
    Ok(authenticate_authorized(pool, input)
        .await?
        .map(|proof| proof.account))
}

/// Immutable credential generation captured by the successful password check.
pub struct Authorization {
    pub account: AccountId,
    pub generation: i64,
}
impl Authorization {
    /// Whether the account still allows this sign-in. On a transaction that holds
    /// the account row, the answer stays true until that transaction ends.
    pub async fn current(&self, executor: impl sqlx::PgExecutor<'_>) -> Result<bool, sqlx::Error> {
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM accounts WHERE id=$1 AND native_security_generation=$2 AND status='active' AND email_verified_at IS NOT NULL AND NOT login_mfa_required)")
            .bind(self.account).bind(self.generation).fetch_one(executor).await
    }
}
pub async fn authenticate_authorized(
    pool: &PgPool,
    input: Credentials,
) -> Result<Option<Authorization>, sqlx::Error> {
    Ok(authenticate_with_hash(pool, input)
        .await?
        .map(|(proof, _)| proof))
}

/// [`authenticate_authorized`] with the stored hash that proved the password (or
/// its upgrade). A caller compares it with the locked row instead of hashing again.
pub(crate) async fn authenticate_with_hash(
    pool: &PgPool,
    input: Credentials,
) -> Result<Option<(Authorization, String)>, sqlx::Error> {
    verify_authorized(pool, password::gate(), input, true).await
}

/// Confirm an existing session owner's password without changing account credentials.
pub(crate) async fn confirm_authorized(
    pool: &PgPool,
    input: Credentials,
) -> Result<Option<Authorization>, sqlx::Error> {
    Ok(verify_authorized(pool, password::gate(), input, false)
        .await?
        .map(|(proof, _)| proof))
}

pub(crate) struct VerifiedPassword {
    pub account: crate::accounts::Account,
    pub replacement: Option<String>,
}

pub(crate) async fn verify_password(
    pool: &PgPool,
    gate: &password::HashGate,
    input: Credentials,
    upgrade_hash: bool,
) -> Result<Option<VerifiedPassword>, sqlx::Error> {
    if !input.valid() {
        return Ok(None);
    }
    let account = Accounts { pool: pool.clone() }
        .find_by_email(&input.email)
        .await?;
    let hash = account
        .as_ref()
        .map_or(DUMMY_HASH, |a| a.password_hash.as_str())
        .to_owned();
    // The password verifier compares derived hashes in constant time. Missing accounts
    // perform the same policy-cost verification in the same queue; CPU work never blocks
    // the async executor.
    let (verified, replacement) = gate
        .run(move || {
            let verified = password::verify(&input.password, &hash);
            let replacement = if upgrade_hash && verified {
                password::PasswordConfig::default()
                    .upgrade(&hash)
                    .map(|(config, length)| config.hash_with_length(&input.password, length))
            } else {
                None
            };
            (verified, replacement)
        })
        .await?;
    let Some(account) = account.filter(|_| verified) else {
        return Ok(None);
    };
    let replacement = replacement.transpose().map_err(sqlx::Error::Protocol)?;
    Ok(Some(VerifiedPassword {
        account,
        replacement,
    }))
}

async fn verify_authorized(
    pool: &PgPool,
    gate: &password::HashGate,
    input: Credentials,
    upgrade_hash: bool,
) -> Result<Option<(Authorization, String)>, sqlx::Error> {
    let Some(VerifiedPassword {
        account,
        replacement,
    }) = verify_password(pool, gate, input, upgrade_hash).await?
    else {
        return Ok(None);
    };
    let original = account.password_hash;
    let current_hash = replacement.clone().unwrap_or_else(|| original.clone());
    // Compare-and-swap prevents a concurrent password change from being overwritten.
    // Recheck authorization after hashing, including the explicit MFA import guard.
    // Only a due upgrade writes: a hash that is current needs no account version
    // and no durable commit.
    let row: Option<(AccountId, i64)> = if let Some(replacement) = replacement {
        let mut tx = pool.begin().await?;
        oteryn_db::admin_delivery::lock_authority_writer(&mut tx).await?;
        let updated = sqlx::query_as("UPDATE accounts SET password_hash=$3, updated_at=now() WHERE id=$1 AND password_hash=$2 AND native_security_generation=$4 AND status='active' AND email_verified_at IS NOT NULL AND login_mfa_required=false RETURNING id,native_security_generation")
        .bind(account.id).bind(original).bind(replacement).bind(account.native_security_generation).fetch_optional(&mut *tx).await?;
        tx.commit().await?;
        updated
    } else {
        sqlx::query_as("SELECT id,native_security_generation FROM accounts WHERE id=$1 AND password_hash=$2 AND native_security_generation=$3 AND status='active' AND email_verified_at IS NOT NULL AND login_mfa_required=false")
            .bind(account.id).bind(original).bind(account.native_security_generation).fetch_optional(pool).await?
    };
    Ok(row.map(|(account, generation)| {
        (
            Authorization {
                account,
                generation,
            },
            current_hash,
        )
    }))
}

/// Session key for checkout, character creation, weekly reports and pre-upgrade OAuth continuations.
pub const RETURN_KEY: &str = "oauth_return";
/// The most recent native attempt, used across signup and verification.
pub const NATIVE_RETURN_KEY: &str = "native_oauth_return";
/// The OAuth pages a login returns to: the authorize route and the native
/// login challenge page (`OTERYN_NATIVE_LOGIN_CHALLENGE_V1`).
const RETURNS: [&str; 2] = ["/oauth/authorize?", "/oauth/challenge?"];

/// Whether a return target is a same-origin relative path to the native
/// OAuth authorize route or challenge page: exactly `/oauth/authorize?` or
/// `/oauth/challenge?` and a non-empty query of
/// printable ASCII, without a fragment, backslash or anything that could make a
/// browser leave the origin. Everything else is refused (no open redirect).
pub fn authorize_return(target: &str) -> bool {
    target.len() <= 8192
        && RETURNS.iter().any(|route| {
            target.strip_prefix(route).is_some_and(|query| {
                !query.is_empty()
                    && query
                        .bytes()
                        .all(|b| b.is_ascii_graphic() && b != b'#' && b != b'\\')
            })
        })
}

/// The enabled navigation section that owns a local report destination.
pub fn report_return_section(target: &str) -> Option<&'static str> {
    if target.len() > 2048
        || !target
            .bytes()
            .all(|byte| byte.is_ascii_graphic() && byte != b'#' && byte != b'\\')
    {
        return None;
    }
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    match path
        .strip_prefix("/en/")
        .or_else(|| path.strip_prefix("/pl/"))?
    {
        "account/journal/reports" => {
            #[derive(serde::Deserialize)]
            #[serde(deny_unknown_fields)]
            struct Selection {
                #[serde(rename = "week")]
                _week: Option<i64>,
                #[serde(rename = "format")]
                _format: Option<String>,
                #[serde(rename = "dataset")]
                _dataset: Option<String>,
            }
            serde_urlencoded::from_str::<Selection>(query).ok()?;
            Some("reports")
        }
        "account/journal/reports/notes" | "account/journal/reports/notes/export" => Some("reports"),
        "account/journal/reports/weekly-note" | "account/journal/reports/weekly-note/export" => {
            Some("weekly-notes")
        }
        _ => None,
    }
}

/// The two owner-report pages addressed by the weekly email links.
pub fn weekly_report_return(target: &str) -> bool {
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    matches!(
        path,
        "/pl/account/journal/reports" | "/en/account/journal/reports"
    ) && (query.is_empty()
        || query.strip_prefix("week=").is_some_and(|week| {
            let digits = week.strip_prefix('-').unwrap_or(week);
            week.len() <= 20
                && digits.bytes().all(|byte| byte.is_ascii_digit())
                && week.parse::<i64>().is_ok()
        }))
}

#[cfg(test)]
#[path = "login_tests.rs"]
mod tests;

impl std::fmt::Debug for Authorization {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Authorization([redacted])")
    }
}
