//! List or restore encrypted copies of data removed by the retention cleanup.
use oteryn_identity::termination::retention_archive::{Error, RetentionArchive};
use serde_json::{Value, json};
use std::process::ExitCode;
use uuid::Uuid;

const USAGE: &str = "usage: oteryn-portal retention-archive list --actor <uuid> <account-id>\n       oteryn-portal retention-archive restore --actor <uuid> <archive-id>";

struct Command {
    actor: Uuid,
    id: Uuid,
    restore: bool,
}

fn parse(args: &[String]) -> Result<Command, &'static str> {
    let [mode, flag, actor, id] = args else {
        return Err(USAGE);
    };
    if flag != "--actor" {
        return Err(USAGE);
    }
    let restore = match mode.as_str() {
        "list" => false,
        "restore" => true,
        _ => return Err(USAGE),
    };
    Ok(Command {
        actor: actor.parse().map_err(|_| USAGE)?,
        id: id.parse().map_err(|_| USAGE)?,
        restore,
    })
}

fn error_code(error: Error) -> &'static str {
    match error {
        Error::Key => "Configuration",
        Error::Cipher => "Unreadable",
        Error::Unauthorized => "Denied",
        Error::NotFound => "NotFound",
        Error::SourceExists | Error::SourceChanged => "SourceExists",
        Error::Database(_) => "Database",
    }
}

async fn run(command: Command) -> Result<Value, &'static str> {
    let config = oteryn_core::Config::from_env().map_err(|_| "Configuration")?;
    let pool = oteryn_db::lazy_pool(config.database_url()).map_err(|_| "Database")?;
    let archive = RetentionArchive::operator(pool, |key| std::env::var(key).ok());
    if command.restore {
        archive
            .restore(command.actor, command.id)
            .await
            .map_err(error_code)?;
        Ok(json!({"archive_id": command.id, "status": "restored"}))
    } else {
        let copies = archive
            .list(command.actor, command.id)
            .await
            .map_err(error_code)?;
        Ok(json!({"account_id": command.id, "copies": copies}))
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
fn retention_archive_requires_a_mode_an_actor_and_one_identifier() {
    let actor = Uuid::now_v7().to_string();
    let id = Uuid::now_v7().to_string();
    let parse_words =
        |words: &[&str]| parse(&words.iter().map(|word| (*word).into()).collect::<Vec<_>>());
    for (mode, restore) in [("list", false), ("restore", true)] {
        assert!(matches!(
            parse_words(&[mode, "--actor", &actor, &id]),
            Ok(command) if command.restore == restore
                && command.actor.to_string() == actor && command.id.to_string() == id
        ));
    }
    let refused: [&[&str]; 5] = [
        &["restore", &actor, &id],
        &["restore", "--actor", &actor],
        &["restore", "--actor", &actor, "invalid"],
        &["purge", "--actor", &actor, &id],
        &["list", "--staff", &actor, &id],
    ];
    for words in refused {
        assert!(parse_words(words).is_err());
    }
}
