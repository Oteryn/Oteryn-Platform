//! Console bootstrap of the initial pair of Platform role managers.

use oteryn_admin::{audit, rbac};
use oteryn_identity::{accounts::normalize_email, reset::valid_email};
use serde_json::json;
use sqlx::PgPool;
use std::{ffi::OsStr, fmt, process::ExitCode};
use uuid::Uuid;

const ACTION: &str = "rbac.first_admin.bootstrapped";
const USAGE: &str = "Usage: oteryn-portal first-admin --email <email>\n       oteryn-portal first-admin --approve-grant <request-id> --target <account-id>";

enum Command {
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
            _ => None,
        }
    }
}

impl From<sqlx::Error> for Error {
    fn from(error: sqlx::Error) -> Self {
        Self::Storage(error)
    }
}

pub(super) async fn main() -> ExitCode {
    let args: Vec<_> = std::env::args_os().skip(2).collect();
    let Some(command) = email_arg(&args)
        .map(Command::Bootstrap)
        .or_else(|| approval_args(&args))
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
        Command::Bootstrap(email) => bootstrap(&pool, &email)
            .await
            .map(|()| "First administrator granted"),
        Command::Approve { request, target } => {
            let identity = oteryn_admin::web::PortalIdentity::configured(pool.clone());
            rbac::Authorizer::new(pool.clone(), identity)
                .approve_initial_role_manager(request, target)
                .await
                .map(|()| "Second role manager granted")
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
                | Error::Approval(rbac::Error::Denied | rbac::Error::InvalidInput) => {
                    ExitCode::from(2)
                }
                _ => ExitCode::FAILURE,
            }
        }
    }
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
