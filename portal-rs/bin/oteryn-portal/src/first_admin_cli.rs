//! Console bootstrap of the initial pair of Platform role managers.

use oteryn_admin::{audit, rbac, web::PanelConfig};
use oteryn_identity::{
    accounts::{Accounts, normalize_email},
    breach, login, mfa, password,
    reset::valid_email,
    staff_account::{Edit, Field},
    verify,
};
use serde_json::json;
use sqlx::{PgConnection, PgPool};
use std::{ffi::OsStr, fmt, io::Read, process::ExitCode};
use uuid::Uuid;

const ACTION: &str = "rbac.first_admin.bootstrapped";
const ACCOUNT_ACTION: &str = "rbac.first_admin.account_created";
const USAGE: &str = "Usage: oteryn-portal first-admin --email <email>\n       oteryn-portal first-admin --approve-grant <request-id> --target <account-id>\n       oteryn-portal first-admin create-account --email <email> --locale <en|pl> < password-file";

enum Command {
    CreateAccount { email: String, locale: &'static str },
    Bootstrap(String),
    Approve { request: Uuid, target: Uuid },
}

fn email_arg(args: impl IntoIterator<Item = impl AsRef<OsStr>>) -> Option<String> {
    let mut args = args.into_iter();
    if args.next()?.as_ref() != "--email" {
        return None;
    }
    let email = args.next()?;
    let email = email.as_ref().to_str()?;
    (args.next().is_none() && valid_email(email)).then(|| normalize_email(email))
}

fn approval_args(args: &[impl AsRef<OsStr>]) -> Option<Command> {
    let [approve_flag, request, target_flag, target] = args else {
        return None;
    };
    if approve_flag.as_ref() != "--approve-grant" || target_flag.as_ref() != "--target" {
        return None;
    }
    let request: Uuid = request.as_ref().to_str()?.parse().ok()?;
    let target: Uuid = target.as_ref().to_str()?.parse().ok()?;
    (request.get_version_num() == 7 && !target.is_nil())
        .then_some(Command::Approve { request, target })
}

#[derive(Debug)]
enum Error {
    IneligibleAccount,
    AlreadyBootstrapped,
    RoleMissing,
    AccountCreationClosed,
    AccountCreationConfiguration,
    InvalidPassword,
    HashUnavailable,
    Breach(breach::BreachError),
    Storage(sqlx::Error),
    Audit(rbac::Error),
    Approval(rbac::Error),
}

impl fmt::Display for Error {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::IneligibleAccount => {
                "An active, verified account with confirmed MFA and no pending closure is required"
            }
            Self::AlreadyBootstrapped => "First administrator bootstrap is closed",
            Self::RoleMissing => "The built-in platform_admin role is missing",
            Self::AccountCreationClosed => {
                "First account creation requires an unused installation with public registration closed"
            }
            Self::AccountCreationConfiguration => {
                "First account creation requires an admin host, account login, configured MFA and verification mail"
            }
            Self::InvalidPassword => "Provide one valid password on standard input",
            Self::HashUnavailable => "Password hashing unavailable",
            Self::Breach(error) => return fmt::Display::fmt(error, formatter),
            Self::Storage(_) => "Portal database unavailable",
            Self::Audit(_) => "Could not record the first administrator audit",
            Self::Approval(rbac::Error::Storage(_)) => "Could not complete role-manager approval",
            Self::Approval(_) => "Initial role-manager approval refused",
        })
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Storage(error) => Some(error),
            Self::Audit(error) | Self::Approval(error) => Some(error),
            Self::Breach(error) => Some(error),
            _ => None,
        }
    }
}

impl From<sqlx::Error> for Error {
    fn from(error: sqlx::Error) -> Self {
        Self::Storage(error)
    }
}

fn create_account_args(args: &[impl AsRef<OsStr>]) -> Option<Command> {
    let [command, email_flag, email, locale_flag, locale] = args else {
        return None;
    };
    if command.as_ref() != "create-account"
        || email_flag.as_ref() != "--email"
        || locale_flag.as_ref() != "--locale"
    {
        return None;
    }
    let raw_email = email.as_ref().to_str()?;
    Edit::parse(Field::Email, raw_email).ok()?;
    let email = normalize_email(raw_email);
    if email.starts_with('"') {
        return None;
    }
    let locale = match locale.as_ref().to_str()? {
        "en" => "en",
        "pl" => "pl",
        _ => return None,
    };
    Some(Command::CreateAccount { email, locale })
}

fn read_password(input: impl Read) -> Result<String, Error> {
    // The password policy allows 256 bytes, plus at most one CRLF.
    let mut password = String::new();
    input
        .take(259)
        .read_to_string(&mut password)
        .map_err(|_| Error::InvalidPassword)?;
    if password.ends_with('\n') {
        password.pop();
        if password.ends_with('\r') {
            password.pop();
        }
    }
    if password.contains(['\r', '\n']) || !password::valid(&password) {
        return Err(Error::InvalidPassword);
    }
    Ok(password)
}

pub(super) async fn main() -> ExitCode {
    let args: Vec<_> = std::env::args_os().skip(2).collect();
    let Some(command) = email_arg(&args)
        .map(Command::Bootstrap)
        .or_else(|| approval_args(&args))
        .or_else(|| create_account_args(&args))
    else {
        eprintln!("{USAGE}");
        return ExitCode::from(2);
    };
    if std::env::var("OTERYN_ADMIN_PANEL").as_deref() != Ok("true") {
        eprintln!("First administrator bootstrap requires OTERYN_ADMIN_PANEL=true");
        return ExitCode::from(2);
    }
    if matches!(command, Command::Approve { .. })
        && std::env::var("OTERYN_ADMIN_PRIVILEGED_GRANTS").as_deref() != Ok("true")
    {
        eprintln!("Initial role-manager approval requires OTERYN_ADMIN_PRIVILEGED_GRANTS=true");
        return ExitCode::from(2);
    }
    let Ok(config) = oteryn_core::Config::from_env() else {
        eprintln!("Portal configuration unavailable");
        return ExitCode::FAILURE;
    };
    let Ok(pool) = oteryn_db::lazy_pool(config.database_url()) else {
        eprintln!("Portal database unavailable");
        return ExitCode::FAILURE;
    };
    let result = match command {
        Command::CreateAccount { email, locale } => create_account(&pool, &email, locale)
            .await
            .map(|account| format!("First account created: {account}. Verify its email and enroll TOTP before granting the role.")),
        Command::Bootstrap(email) => bootstrap(&pool, &email)
            .await
            .map(|()| "First administrator granted".to_owned()),
        Command::Approve { request, target } => {
            let identity = oteryn_admin::web::PortalIdentity::configured(pool.clone());
            rbac::Authorizer::new(pool.clone(), identity)
                .approve_initial_role_manager(request, target)
                .await
                .map(|()| "Second role manager granted".to_owned())
                .map_err(Error::Approval)
        }
    };
    pool.close().await;
    match result {
        Ok(message) => {
            println!("{message}");
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("{error}");
            match error {
                Error::IneligibleAccount
                | Error::AlreadyBootstrapped
                | Error::AccountCreationClosed
                | Error::AccountCreationConfiguration
                | Error::InvalidPassword
                | Error::Breach(breach::BreachError::Breached)
                | Error::Approval(rbac::Error::Denied | rbac::Error::InvalidInput) => {
                    ExitCode::from(2)
                }
                _ => ExitCode::FAILURE,
            }
        }
    }
}

async fn account_creation_closed(connection: &mut PgConnection) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT enabled
             OR EXISTS(SELECT FROM accounts)
             OR EXISTS(SELECT FROM account_roles)
             OR EXISTS(SELECT FROM audit_log WHERE actor IS NULL AND action IN ($1, $2))
         FROM registration_abuse_policy WHERE singleton",
    )
    .bind(ACCOUNT_ACTION)
    .bind(ACTION)
    .fetch_one(connection)
    .await
}

async fn create_account(pool: &PgPool, email: &str, locale: &str) -> Result<Uuid, Error> {
    if PanelConfig::configured().is_err()
        || !login::enabled()
        || std::env::var("OTERYN_ACCOUNT_MFA").as_deref() != Ok("true")
        || mfa::Mfa::configured(pool.clone()).is_err()
        || !crate::registration_delivery::ready()
        || crate::sessions_http::delivery(pool.clone()).is_err()
        || oteryn_notify::Unsubscribe::configured().is_err()
    {
        return Err(Error::AccountCreationConfiguration);
    }
    // Check installation state before reading standard input or checking the password.
    {
        let mut connection = pool.acquire().await?;
        if account_creation_closed(&mut connection).await? {
            return Err(Error::AccountCreationClosed);
        }
    }
    let password = read_password(std::io::stdin().lock())?;
    breach::check(&breach::Checker::from_env(pool.clone()), &password)
        .await
        .map_err(Error::Breach)?;
    let hash = tokio::task::spawn_blocking(move || password::hash(&password))
        .await
        .map_err(|_| Error::HashUnavailable)?
        .map_err(|_| Error::HashUnavailable)?;

    let mut tx = pool
        .begin_with("BEGIN ISOLATION LEVEL READ COMMITTED")
        .await?;
    // Public signup (including character signup) takes a shared policy lock.
    // Staff policy edits acquire this resource before the RBAC fence.
    rbac::lock_accounts_resources_and_mutation(&mut tx, &[], |connection| {
        Box::pin(async {
            sqlx::query(
                "SELECT singleton FROM registration_abuse_policy WHERE singleton FOR UPDATE",
            )
            .fetch_one(connection)
            .await?;
            Ok(())
        })
    })
    .await?;
    if account_creation_closed(&mut tx).await? {
        return Err(Error::AccountCreationClosed);
    }
    let account = Accounts::create(&mut tx, email, &hash, locale)
        .await?
        .ok_or(Error::AccountCreationClosed)?;
    verify::issue(&mut tx, account.id, locale).await?;
    audit::append(
        &mut tx,
        audit::Entry {
            context: audit::AuditContext {
                actor: None,
                request_id: Uuid::now_v7(),
            },
            action: ACCOUNT_ACTION,
            target: &account.id.to_string(),
            before: json!(null),
            after: json!({"locale": locale, "status": "pending_verification"}),
        },
    )
    .await
    .map_err(Error::Audit)?;
    tx.commit().await?;
    Ok(account.id)
}

async fn bootstrap(pool: &PgPool, email: &str) -> Result<(), Error> {
    // Each statement after the RBAC lock must see the preceding writer's commit.
    let mut tx = pool
        .begin_with("BEGIN ISOLATION LEVEL READ COMMITTED")
        .await?;
    oteryn_db::admin_delivery::lock_authority_writer(&mut tx).await?;
    let account: Uuid = sqlx::query_scalar("SELECT id FROM accounts WHERE lower(email)=$1")
        .bind(email)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(Error::IneligibleAccount)?;
    rbac::lock_accounts_and_mutation(&mut tx, &[account]).await?;

    let closed: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT FROM account_roles)
             OR EXISTS(SELECT FROM audit_log WHERE actor IS NULL AND action=$1)",
    )
    .bind(ACTION)
    .fetch_one(&mut *tx)
    .await?;
    if closed {
        return Err(Error::AlreadyBootstrapped);
    }
    let eligible: bool = sqlx::query_scalar(
        "SELECT EXISTS(
            SELECT FROM accounts a JOIN account_mfa_totp m ON m.account_id=a.id
            WHERE a.id=$1 AND lower(a.email)=$2 AND a.status='active'
              AND a.email_verified_at IS NOT NULL AND m.confirmed
              AND NOT EXISTS(
                  SELECT FROM account_terminations t WHERE t.account_id=a.id
                    AND t.cancelled_at IS NULL AND t.finalized_at IS NULL
              )
         )",
    )
    .bind(account)
    .bind(email)
    .fetch_one(&mut *tx)
    .await?;
    if !eligible {
        return Err(Error::IneligibleAccount);
    }
    let role: Uuid = sqlx::query_scalar("SELECT id FROM roles WHERE key=$1 AND built_in")
        .bind(rbac::BuiltInRole::PlatformAdmin.key())
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(Error::RoleMissing)?;
    sqlx::query("INSERT INTO account_roles (account_id, role_id) VALUES ($1, $2)")
        .bind(account)
        .bind(role)
        .execute(&mut *tx)
        .await?;
    audit::append(
        &mut tx,
        audit::Entry {
            context: audit::AuditContext {
                actor: None,
                request_id: Uuid::now_v7(),
            },
            action: ACTION,
            target: &account.to_string(),
            before: json!({"role": role, "assigned": false}),
            after: json!({"role": role, "assigned": true}),
        },
    )
    .await
    .map_err(Error::Audit)?;
    // As with other role grants, the new permissions require a fresh browser login.
    sqlx::query(
        "WITH revoked_sessions AS (DELETE FROM web_sessions WHERE account_id=$1)
         DELETE FROM account_mfa_tokens WHERE account_id=$1",
    )
    .bind(account)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

#[cfg(test)]
#[path = "first_admin_cli_tests.rs"]
mod tests;
