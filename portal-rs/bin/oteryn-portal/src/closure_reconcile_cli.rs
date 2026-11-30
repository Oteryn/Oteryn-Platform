//! Inspect or release quarantined account closure work using stored Game publications.
use oteryn_identity::termination::{Error, game_closure::runtime};
use serde_json::{Value, json};
use std::{process::ExitCode, sync::Arc};
use uuid::Uuid;

const USAGE: &str = "usage: oteryn-portal closure-reconcile inspect --actor <uuid> <termination-id>\n       oteryn-portal closure-reconcile apply --actor <uuid> <termination-id> <projection-sha256>";

struct Command {
    actor: Uuid,
    termination: Uuid,
    projection_sha256: Option<[u8; 32]>,
}

fn parse(args: &[String]) -> Result<Command, &'static str> {
    let (actor, termination, projection_sha256) = match args {
        [mode, flag, actor, termination] if mode == "inspect" && flag == "--actor" => {
            (actor, termination, None)
        }
        [mode, flag, actor, termination, hash]
            if mode == "apply" && flag == "--actor" && hash.len() == 64 =>
        {
            let bytes = runtime::decode_hex(hash).map_err(|_| USAGE)?;
            (
                actor,
                termination,
                Some(bytes.try_into().map_err(|_| USAGE)?),
            )
        }
        _ => return Err(USAGE),
    };
    Ok(Command {
        actor: actor.parse().map_err(|_| USAGE)?,
        termination: termination.parse().map_err(|_| USAGE)?,
        projection_sha256,
    })
}

fn error_code(error: Error) -> &'static str {
    match error {
        Error::Disabled => "Disabled",
        Error::Unauthorized => "Denied",
        Error::InvalidInput => "InvalidInput",
        Error::Database(_) => "Database",
        _ => "Pending",
    }
}

async fn run(command: Command) -> Result<Value, &'static str> {
    let config = runtime::Config::from_env().map_err(|_| "Configuration")?;
    let boundary = config
        .boundary(
            Arc::new(crate::account_lifecycle_http::TerminationBoundary),
            true,
        )
        .map_err(|_| "Configuration")?
        .ok_or("Disabled")?;
    let config = oteryn_core::Config::from_env().map_err(|_| "Configuration")?;
    let pool = oteryn_db::lazy_pool(config.database_url()).map_err(|_| "Database")?;
    let actor = command.actor;
    let termination = command.termination;
    if let Some(hash) = command.projection_sha256 {
        let released = boundary
            .reconcile_quarantine(&pool, actor, termination, &hash)
            .await
            .map_err(error_code)?;
        let status = if released {
            "released"
        } else {
            "no_quarantine"
        };
        Ok(json!({"termination_id": termination, "status": status}))
    } else {
        let quarantine = boundary
            .inspect_quarantine(&pool, actor, termination)
            .await
            .map_err(error_code)?;
        let status = if quarantine.is_some() {
            "quarantined"
        } else {
            "no_quarantine"
        };
        Ok(json!({"termination_id": termination, "status": status, "quarantine": quarantine}))
    }
}

pub async fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(2).collect();
    let command = match parse(&args) {
        Ok(command) => command,
        Err(usage) => {
            eprintln!("{usage}");
            return ExitCode::from(2);
        }
    };
    match run(command).await {
        Ok(result) => {
            println!("{result}");
            ExitCode::SUCCESS
        }
        Err(code) => {
            eprintln!("{}", json!({"error": code}));
            ExitCode::from(2)
        }
    }
}

#[cfg(test)]
#[test]
fn closure_reconcile_apply_requires_an_exact_inspected_digest() {
    let actor = Uuid::now_v7().to_string();
    let termination = Uuid::now_v7().to_string();
    let digest = "7f".repeat(32);
    let parse_words =
        |words: &[&str]| parse(&words.iter().map(|word| (*word).into()).collect::<Vec<_>>());
    assert!(matches!(
        parse_words(&["inspect", "--actor", &actor, &termination]),
        Ok(Command {
            projection_sha256: None,
            ..
        })
    ));
    let expected = [0x7f; 32];
    assert!(matches!(
        parse_words(&["apply", "--actor", &actor, &termination, &digest]),
        Ok(Command { projection_sha256: Some(hash), .. }) if hash == expected
    ));
    for hash in ["", "zz", &"7F".repeat(32)] {
        assert!(parse_words(&["apply", "--actor", &actor, &termination, hash]).is_err());
    }
    assert!(parse_words(&["apply", "--actor", &actor, &termination]).is_err());
    assert!(parse_words(&["apply", &actor, &termination, &digest]).is_err());
    assert!(parse_words(&["inspect", "--actor", &actor, &termination, &digest]).is_err());
}
