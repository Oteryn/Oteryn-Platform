use oteryn_admin::rbac::{Error, staff::operator_grant};
use oteryn_atlas::tiles::{TilePipeline, build_release};
use std::{path::Path, process::ExitCode};

const USAGE: &str = "Usage: oteryn-portal admin-cli staff grant-role --email <email> --role <role>";

const ATLAS_USAGE: &str = "Usage: OTERYN_ATLAS_ENABLED=true oteryn-portal admin-cli atlas build <world-commit> <minimap-dir> <placements.json> <output-dir>\n  placements.json is a JSON array of npc-placements records from the pinned commit.\n  Use a private Atlas output directory with no existing build for this commit.";

async fn atlas(args: &[String]) -> ExitCode {
    if args == ["--help"] {
        println!("{ATLAS_USAGE}");
        return ExitCode::SUCCESS;
    }
    let [command, commit, minimap, placements, output] = args else {
        eprintln!("{ATLAS_USAGE}");
        return ExitCode::from(2);
    };
    if command != "build" {
        eprintln!("{ATLAS_USAGE}");
        return ExitCode::from(2);
    }
    match build_release(
        TilePipeline::configured(),
        Path::new(minimap),
        Path::new(placements),
        Path::new(output),
        commit,
    )
    .await
    {
        Ok(report) => {
            println!(
                "{}",
                serde_json::json!({
                    "worldVersion": commit,
                    "floors": report.manifests.len(),
                    "filesWritten": report.files_written,
                })
            );
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("atlas build failed: {error}");
            ExitCode::FAILURE
        }
    }
}

fn grant_args(args: &[String]) -> Option<(&str, &str)> {
    let [area, command, first, first_value, second, second_value] = args else {
        return None;
    };
    if area != "staff" || command != "grant-role" {
        return None;
    }
    match (first.as_str(), second.as_str()) {
        ("--email", "--role") => Some((first_value, second_value)),
        ("--role", "--email") => Some((second_value, first_value)),
        _ => None,
    }
}

pub async fn main() -> ExitCode {
    let mut args = std::env::args_os().skip(2);
    if args.next().is_some_and(|group| group == "puzzles") {
        return crate::puzzles_cli::main(args.collect()).await;
    }
    let args: Vec<String> = std::env::args().skip(2).collect();
    if let [area, command, tail @ ..] = args.as_slice()
        && area == "wallet"
        && command == "reconcile-lots"
    {
        return oteryn_admin::console::wallet_reconcile::run(tail).await;
    }
    if let [area, tail @ ..] = args.as_slice()
        && area == "atlas"
    {
        return atlas(tail).await;
    }
    if args.as_slice() == ["--help"] {
        println!("{USAGE}");
        println!("{ATLAS_USAGE}");
        println!("{}", oteryn_admin::console::wallet_reconcile::USAGE);
        return ExitCode::SUCCESS;
    }
    let Some((email, role)) = grant_args(&args) else {
        eprintln!("{USAGE}");
        return ExitCode::from(2);
    };
    let Ok(config) = oteryn_core::Config::from_env() else {
        eprintln!("Portal configuration unavailable");
        return ExitCode::FAILURE;
    };
    let Ok(pool) = oteryn_db::lazy_pool(config.database_url()) else {
        eprintln!("Portal database unavailable");
        return ExitCode::FAILURE;
    };
    let result = operator_grant(&pool, email, role).await;
    pool.close().await;
    match result {
        Ok(granted) => {
            println!(
                "{}",
                if granted {
                    "Role granted"
                } else {
                    "Role already assigned"
                }
            );
            ExitCode::SUCCESS
        }
        Err(Error::Storage(_)) => {
            eprintln!("Portal database unavailable");
            ExitCode::FAILURE
        }
        Err(error) => {
            eprintln!("{error}");
            ExitCode::from(2)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_both_flag_orders_and_requires_each_flag_once() {
        let parse = |tail: [&str; 4]| {
            let args = ["staff", "grant-role"]
                .into_iter()
                .chain(tail)
                .map(String::from)
                .collect::<Vec<_>>();
            grant_args(&args).map(|(email, role)| (email.to_owned(), role.to_owned()))
        };
        let expected = Some(("staff@example.invalid".into(), "support".into()));
        assert_eq!(
            parse(["--email", "staff@example.invalid", "--role", "support"]),
            expected
        );
        assert_eq!(
            parse(["--role", "support", "--email", "staff@example.invalid"]),
            expected
        );
        assert_eq!(parse(["--role", "support", "--role", "moderator"]), None);
        assert_eq!(grant_args(&["staff".into(), "grant-role".into()]), None);
    }
}
