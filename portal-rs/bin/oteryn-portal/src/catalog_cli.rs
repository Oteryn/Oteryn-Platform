//! Explicit operator switch for the immutable store catalog.
use oteryn_admin::rbac::Permission;
use oteryn_store::catalog::{
    AccountState, Action, CatalogAccess, CatalogFlags, CatalogStore, Error,
};
use serde_json::json;
use sqlx::{PgConnection, PgPool};
use std::io::Read;
use std::process::ExitCode;
use uuid::Uuid;

#[derive(Debug)]
pub struct Access;
impl CatalogAccess for Access {
    async fn account_state(
        &self,
        actor: Uuid,
        connection: &mut PgConnection,
    ) -> Result<AccountState, Error> {
        // Take the canonical lock before FOR SHARE; concurrent issuers must
        // not upgrade competing shared account locks while taking the fence.
        oteryn_admin::rbac::lock_accounts_and_mutation(connection, &[actor]).await?;
        let states: Vec<Option<String>> =
            sqlx::query_scalar("SELECT status FROM accounts WHERE id=$1 FOR SHARE")
                .bind(actor)
                .fetch_all(connection)
                .await?;
        Ok(match states.as_slice() {
            [Some(status)] if status == "active" => AccountState::Active,
            [] | [Some(_)] => AccountState::Denied,
            _ => AccountState::Unknown,
        })
    }
    async fn permitted(
        &self,
        actor: Uuid,
        action: Action,
        connection: &mut PgConnection,
    ) -> Result<bool, Error> {
        // Serialize permission reads with role writers for the full library
        // transaction, including waits on the active-catalog pointer/import.
        oteryn_admin::rbac::lock_accounts_and_mutation(connection, &[actor]).await?;
        let permission = match action {
            Action::Import => Permission::ImportStoreCatalog,
            Action::Activate => Permission::ActivateStoreCatalog,
        };
        // Same authoritative, uncached account_roles/role_permissions read path
        // as admin RBAC and bootstrap-intent, on the library's transaction.
        Ok(sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM account_roles ar JOIN role_permissions rp ON rp.role_id=ar.role_id JOIN roles r ON r.id=ar.role_id WHERE ar.account_id=$1 AND rp.permission=$2)")
            .bind(actor).bind(permission.as_str()).fetch_one(connection).await?)
    }
}

fn error_code(error: &Error) -> &'static str {
    match error {
        Error::Denied => "Denied",
        Error::InvalidDocument => "InvalidDocument",
        Error::Conflict => "Conflict",
        Error::NotImported => "NotImported",
        Error::InvalidRevision => "InvalidRevision",
        Error::Disabled => "Disabled",
        Error::Database(_) => "Database",
    }
}

#[derive(Debug)]
enum CommandAction {
    Import,
    Request,
    Approve(Uuid),
}

#[derive(Debug)]
pub struct Command {
    action: CommandAction,
    value: String,
    actor: Uuid,
}
fn parse_args(args: &[String]) -> Result<Command, &'static str> {
    let [action, value, flag, actor] = args else {
        return Err("Usage");
    };
    if flag != "--actor" || value.is_empty() {
        return Err("Usage");
    }
    let action = match action.as_str() {
        "import" => CommandAction::Import,
        "activate" => CommandAction::Request,
        "approve" => {
            let request = value.parse::<Uuid>().map_err(|_| "InvalidRequest")?;
            if request.get_version() != Some(uuid::Version::SortRand)
                || request.get_variant() != uuid::Variant::RFC4122
            {
                return Err("InvalidRequest");
            }
            CommandAction::Approve(request)
        }
        _ => return Err("Usage"),
    };
    let actor = actor.parse::<Uuid>().map_err(|_| "Denied")?;
    if actor.is_nil() {
        return Err("Denied");
    }
    Ok(Command {
        action,
        value: value.clone(),
        actor,
    })
}

pub async fn execute(pool: &PgPool, command: &Command) -> Result<String, &'static str> {
    let store = CatalogStore::new(pool.clone(), CatalogFlags { enabled: true }).with_audit_log();
    let revision = match command.action {
        CommandAction::Import => {
            let raw = read_catalog(std::fs::File::open(&command.value).map_err(|_| "ReadFile")?)?;
            store
                .import(&raw, command.actor, &Access)
                .await
                .map_err(|e| error_code(&e))?
        }
        CommandAction::Request => store
            .request_activation(&command.value, command.actor, &Access)
            .await
            .map_err(|e| error_code(&e))?
            .map_or_else(|| command.value.clone(), |request| request.to_string()),
        CommandAction::Approve(request) => store
            .approve_activation(request, command.actor, &Access)
            .await
            .map_err(|e| error_code(&e))?,
    };
    Ok(revision)
}

fn read_catalog(input: impl Read) -> Result<Vec<u8>, &'static str> {
    // Match the store catalog parser's document limit before buffering the file.
    const MAX_BYTES: u64 = 16 * 1024 * 1024;
    let mut bytes = Vec::new();
    input
        .take(MAX_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| "ReadFile")?;
    if bytes.len() as u64 > MAX_BYTES {
        return Err("InvalidDocument");
    }
    Ok(bytes)
}

async fn run(args: &[String]) -> Result<String, &'static str> {
    let command = parse_args(args)?;
    let config = oteryn_core::Config::from_env().map_err(|_| "Configuration")?;
    let pool = oteryn_db::lazy_pool(config.database_url()).map_err(|_| "Database")?;
    let result = execute(&pool, &command).await;
    pool.close().await;
    result
}

pub async fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(2).collect();
    match run(&args).await {
        Ok(revision) => {
            println!("{revision}");
            ExitCode::SUCCESS
        }
        Err(code) => {
            eprintln!("{}", json!({"error": code}));
            ExitCode::from(2)
        }
    }
}

#[cfg(test)]
#[path = "catalog_cli_tests.rs"]
mod tests;

#[cfg(test)]
#[test]
fn catalog_import_reads_at_most_one_byte_past_limit() -> Result<(), &'static str> {
    let limit = 16 * 1024 * 1024;
    let mut oversized = std::io::repeat(b' ').take(limit + 1024);
    let result = read_catalog(&mut oversized);
    assert_eq!(
        (result.err(), oversized.limit()),
        (Some("InvalidDocument"), 1023)
    );
    assert_eq!(
        read_catalog(std::io::repeat(b' ').take(limit))?.len() as u64,
        limit
    );
    assert_eq!(read_catalog(&b"{}"[..])?, b"{}");
    Ok(())
}
