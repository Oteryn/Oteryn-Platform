use std::env;
use std::fs::File;
use std::io::{self, Write};
use std::process::ExitCode;

use oteryn_reference_content::{ExtractError, ExtractionMode, SourceProfile, extract};
use thiserror::Error;
use time::OffsetDateTime;

#[derive(Debug, Error)]
enum CommandError {
    #[error(
        "usage: reference-content-extract --enable-reference-content <data-global|data-crystal> <archive.zip>"
    )]
    Usage,
    #[error("cannot open a local reference archive file")]
    OpenArchive,
    #[error(transparent)]
    Extract(#[from] ExtractError),
    #[error("cannot write the reference snapshot")]
    Output,
}

fn run() -> Result<(), CommandError> {
    let args: Vec<_> = env::args_os().skip(1).collect();
    let [flag, profile, path] = args.as_slice() else {
        return Err(CommandError::Usage);
    };
    if flag != "--enable-reference-content" {
        return Err(CommandError::Usage);
    }
    let profile = match profile.to_str() {
        Some("data-global") => SourceProfile::Global,
        Some("data-crystal") => SourceProfile::Crystal,
        _ => return Err(CommandError::Usage),
    };
    if !std::fs::metadata(path).is_ok_and(|metadata| metadata.is_file()) {
        return Err(CommandError::OpenArchive);
    }
    let archive = File::open(path).map_err(|_| CommandError::OpenArchive)?;
    let snapshot = extract(
        ExtractionMode::Enabled,
        archive,
        profile,
        OffsetDateTime::now_utc(),
    )?;
    let mut json = serde_json::to_vec(&snapshot).map_err(|_| CommandError::Output)?;
    json.push(b'\n');
    io::stdout()
        .lock()
        .write_all(&json)
        .map_err(|_| CommandError::Output)
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{error}");
            ExitCode::FAILURE
        }
    }
}
