//! One-time console bootstrap of the first Platform administrator.

use oteryn_admin::{audit, rbac};
use oteryn_identity::{accounts::normalize_email, reset::valid_email};
use serde_json::json;
use sqlx::PgPool;
use std::{ffi::OsStr, fmt, process::ExitCode};
use uuid::Uuid;

const ACTION: &str = "rbac.first_admin.bootstrapped";
const APPROVER_ACTION: &str = "rbac.first_admin.approver_bootstrapped";
const USAGE: &str = "Usage: oteryn-portal first-admin [--add-approver] --email <email>";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    Administrator,
    Approver,
}

impl Mode {
    fn role(self) -> rbac::BuiltInRole {
        match self {
            Self::Administrator => rbac::BuiltInRole::PlatformAdmin,
            Self::Approver => rbac::BuiltInRole::SecurityAdmin,
        }
    }

    fn action(self) -> &'static str {
        match self {
            Self::Administrator => ACTION,
            Self::Approver => APPROVER_ACTION,
        }
    }
}

#[derive(Debug)]
enum Error {
    IneligibleAccount,
    AlreadyBootstrapped,
    RoleMissing,
    ApproverBootstrapClosed,
    Storage(sqlx::Error),
    Audit(rbac::Error),
}

impl fmt::Display for Error {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::IneligibleAccount => {
                "An active, verified account with confirmed MFA and no pending closure is required"
            }
            Self::AlreadyBootstrapped => "First administrator bootstrap is closed",
            Self::RoleMissing => "The required built-in role is missing",
            Self::ApproverBootstrapClosed => {
                "The one-time independent approver bootstrap is closed"
            }
            Self::Storage(_) => "Portal database unavailable",
            Self::Audit(_) => "Could not record the first administrator audit",
        })
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Storage(error) => Some(error),
            Self::Audit(error) => Some(error),
            _ => None,
        }
    }
}

impl From<sqlx::Error> for Error {
    fn from(error: sqlx::Error) -> Self {
        Self::Storage(error)
    }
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

pub(super) async fn main() -> ExitCode {
    let Some((mode, email)) = command_args(std::env::args_os().skip(2)) else {
        eprintln!("{USAGE}");
        return ExitCode::from(2);
    };
    if std::env::var("OTERYN_ADMIN_PANEL").as_deref() != Ok("true") {
        eprintln!("First administrator bootstrap requires OTERYN_ADMIN_PANEL=true");
        return ExitCode::from(2);
    }
    if mode == Mode::Approver
        && std::env::var("OTERYN_ADMIN_PRIVILEGED_GRANTS").as_deref() != Ok("true")
    {
        eprintln!("Approver bootstrap requires OTERYN_ADMIN_PRIVILEGED_GRANTS=true");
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
    let result = bootstrap(&pool, &email, mode).await;
    pool.close().await;
    match result {
        Ok(()) => {
            println!(
                "{}",
                match mode {
                    Mode::Administrator => "First administrator granted",
                    Mode::Approver => "First independent approver granted",
                }
            );
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("{error}");
            match error {
                Error::IneligibleAccount
                | Error::AlreadyBootstrapped
                | Error::ApproverBootstrapClosed => ExitCode::from(2),
                _ => ExitCode::FAILURE,
            }
        }
    }
}

fn command_args(args: impl IntoIterator<Item = impl AsRef<OsStr>>) -> Option<(Mode, String)> {
    let mut args = args.into_iter().peekable();
    let mode = if args.peek()?.as_ref() == "--add-approver" {
        args.next();
        Mode::Approver
    } else {
        Mode::Administrator
    };
    Some((mode, email_arg(args)?))
}

async fn bootstrap(pool: &PgPool, email: &str, mode: Mode) -> Result<(), Error> {
    // Each statement after the RBAC lock must see the preceding writer's commit.
    let mut tx = pool
        .begin_with("BEGIN ISOLATION LEVEL READ COMMITTED")
        .await?;
    rbac::mutation_budget(&mut tx).await?;
    let account: Uuid = sqlx::query_scalar("SELECT id FROM accounts WHERE lower(email)=$1")
        .bind(email)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(Error::IneligibleAccount)?;
    let incumbent = if mode == Mode::Approver {
        let target: String = sqlx::query_scalar(
            "SELECT min(target) FROM audit_log WHERE actor IS NULL AND action=$1 HAVING count(*)=1",
        )
        .bind(ACTION)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(Error::ApproverBootstrapClosed)?;
        Some(Uuid::parse_str(&target).map_err(|_| Error::ApproverBootstrapClosed)?)
    } else {
        None
    };
    let mut subjects = vec![account];
    subjects.extend(incumbent);
    rbac::lock_accounts_and_mutation(&mut tx, &subjects).await?;

    if let Some(incumbent) = incumbent {
        let sole_manager = sqlx::query_scalar::<_, bool>(
            "WITH managers AS (
                 SELECT ar.account_id FROM account_roles ar
                 JOIN role_permissions rp ON rp.role_id=ar.role_id
                 WHERE rp.permission IN ('admin.access','admin.roles.manage')
                 GROUP BY ar.account_id HAVING count(DISTINCT rp.permission)=2
             )
             SELECT EXISTS(
                 SELECT FROM managers m JOIN accounts a ON a.id=m.account_id
                 JOIN account_roles ar ON ar.account_id=a.id
                 JOIN roles r ON r.id=ar.role_id
                 WHERE a.id=$1 AND r.key='platform_admin' AND r.built_in
                   AND a.status='active' AND a.email_verified_at IS NOT NULL
                   AND EXISTS(SELECT FROM account_mfa_totp t WHERE t.account_id=a.id AND t.confirmed)
                   AND NOT EXISTS(SELECT FROM account_terminations t WHERE t.account_id=a.id
                                  AND t.cancelled_at IS NULL AND t.finalized_at IS NULL)
             )
             AND NOT EXISTS(SELECT FROM managers WHERE account_id<>$1)
             AND NOT EXISTS(SELECT FROM audit_log WHERE actor IS NULL AND action=$2)",
        )
        .bind(incumbent)
        .bind(APPROVER_ACTION)
        .fetch_one(&mut *tx)
        .await?;
        if account == incumbent || !sole_manager {
            return Err(Error::ApproverBootstrapClosed);
        }
    } else {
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
    let role_kind = mode.role();
    let expected = (mode == Mode::Approver).then(|| {
        let mut keys: Vec<_> = role_kind.permissions().iter().map(|p| p.as_str()).collect();
        keys.sort_unstable();
        keys
    });
    let role: Uuid = sqlx::query_scalar(
        "SELECT id FROM roles r WHERE key=$1 AND built_in AND
         ($2::text[] IS NULL OR $2=ARRAY(
             SELECT permission FROM role_permissions WHERE role_id=r.id ORDER BY permission
         ))",
    )
    .bind(role_kind.key())
    .bind(expected)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or(Error::RoleMissing)?;
    sqlx::query("INSERT INTO account_roles (account_id, role_id) VALUES ($1, $2)")
        .bind(account)
        .bind(role)
        .execute(&mut *tx)
        .await?;
    if mode == Mode::Approver {
        // Proposals made before this grant must not restore it after revocation.
        sqlx::query(
            "UPDATE privileged_role_grants SET expires_at=clock_timestamp()
             WHERE role=$1 AND target=$2 AND approved_by IS NULL AND expires_at>clock_timestamp()",
        )
        .bind(role)
        .bind(account)
        .execute(&mut *tx)
        .await?;
    }
    audit::append(
        &mut tx,
        audit::Entry {
            context: audit::AuditContext {
                actor: None,
                request_id: Uuid::now_v7(),
            },
            action: mode.action(),
            target: &account.to_string(),
            before: json!({"role": role, "assigned": false}),
            after: if let Some(incumbent) = incumbent {
                json!({"role": role, "assigned": true, "first_administrator": incumbent})
            } else {
                json!({"role": role, "assigned": true})
            },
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
