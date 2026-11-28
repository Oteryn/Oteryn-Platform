//! Trusted host operator entry point. RBAC and evidence are rechecked in PostgreSQL.
use oteryn_characters::restore::operator::{Decision, MAX_PAGE_SIZE, Operator, Recorded};
use std::process::ExitCode;
use uuid::Uuid;

const FLAG: &str = "PORTAL_GAME_RESTORE_NOTICE_ENABLED";
const USAGE: &str = "Usage:
  character-restore-queue inspect <actor-uuid> [after-queue-id]
  character-restore-queue retain  <actor-uuid> <queue-id> <review-version>
  character-restore-queue resolve <actor-uuid> <queue-id> <review-version>

Set PORTAL_GAME_RESTORE_NOTICE_ENABLED=true for the trusted operator process.
The active actor needs admin.access and game.player.manage. Inspect returns up to
100 unresolved items, ordered by id. Pass the last id to inspect the next page.
Retain records review of a held alarm. Resolve requires stored release evidence.";

async fn run(args: &[String]) -> Result<(), String> {
    let [action, actor, rest @ ..] = args else {
        return Err(USAGE.into());
    };
    let actor: Uuid = actor.parse().map_err(|_| "Invalid actor UUID")?;
    if std::env::var(FLAG).as_deref() != Ok("true") {
        return Err(format!(
            "Restore queue workflow is disabled. Set {FLAG}=true to enable."
        ));
    }
    let config = oteryn_core::Config::from_env().map_err(|_| "Portal configuration unavailable")?;
    let pool = oteryn_db::lazy_pool(config.database_url()).map_err(|_| "Database unavailable")?;
    let operator = Operator::new(pool, true);
    match (action.as_str(), rest) {
        ("inspect", [] | [_]) => {
            let after = rest
                .first()
                .map_or(Ok(0), |id| id.parse())
                .map_err(|_| "Invalid queue cursor")?;
            for review in operator
                .inspect(actor, after, MAX_PAGE_SIZE)
                .await
                .map_err(|error| error.to_string())?
            {
                println!(
                    "{}",
                    serde_json::to_string(&review).map_err(|_| "Output unavailable")?
                );
            }
        }
        ("retain" | "resolve", [id, version]) => {
            let id = id.parse().map_err(|_| "Invalid queue id")?;
            let decision = if action == "retain" {
                Decision::Retain
            } else {
                Decision::Resolve
            };
            let result = operator
                .record(actor, id, version, decision)
                .await
                .map_err(|error| error.to_string())?;
            println!(
                "{}",
                match result {
                    Recorded::Applied => "recorded",
                    Recorded::Replay => "already recorded",
                }
            );
        }
        _ => return Err(USAGE.into()),
    }
    Ok(())
}

#[tokio::main]
async fn main() -> ExitCode {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    if args.is_empty() || matches!(args.as_slice(), [help] if help == "--help") {
        println!("{USAGE}");
        return ExitCode::SUCCESS;
    }
    let Ok(args) = args
        .into_iter()
        .map(|arg| arg.into_string())
        .collect::<Result<Vec<_>, _>>()
    else {
        eprintln!("{USAGE}");
        return ExitCode::from(2);
    };
    match run(&args).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{error}");
            ExitCode::from(2)
        }
    }
}
