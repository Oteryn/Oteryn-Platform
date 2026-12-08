//! Private pinned Game catalogue for the G-4 achievement feed.
use super::{Error, Result, read_regular, sha};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use sqlx::{Postgres, Transaction};
use std::path::PathBuf;

const MAX_BYTES: usize = 2 * 1024 * 1024;

#[derive(Clone)]
pub struct Source {
    file: PathBuf,
    source_revision: String,
    expected_sha256: String,
}

impl std::fmt::Debug for Source {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Source")
            .field("source_revision", &self.source_revision)
            .finish_non_exhaustive()
    }
}

impl Source {
    pub fn configured() -> Result<Self> {
        let file =
            std::env::var_os("OTERYN_G4_ACHIEVEMENT_CATALOG_FILE").ok_or(Error::Unavailable)?;
        let pin = |key| std::env::var(key).map_err(|_| Error::Unavailable);
        Self::local(
            file.into(),
            pin("OTERYN_G4_ACHIEVEMENT_CATALOG_SOURCE_REVISION")?,
            pin("OTERYN_G4_ACHIEVEMENT_CATALOG_SHA256")?,
        )
    }

    pub fn local(file: PathBuf, source_revision: String, expected_sha256: String) -> Result<Self> {
        if file.as_os_str().is_empty() || !sha(&source_revision, 40) || !sha(&expected_sha256, 64) {
            return Err(Error::InvalidInput);
        }
        Ok(Self {
            file,
            source_revision,
            expected_sha256,
        })
    }

    pub fn read(&self) -> Result<Candidate> {
        let mut sidecar = self.file.as_os_str().to_os_string();
        sidecar.push(".sha256");
        verify(
            &read_regular(&self.file, MAX_BYTES)?,
            &read_regular(&PathBuf::from(sidecar), 65)?,
            &self.source_revision,
            &self.expected_sha256,
        )
    }

    pub async fn fetch(&self) -> Result<Candidate> {
        let source = self.clone();
        tokio::task::spawn_blocking(move || source.read())
            .await
            .map_err(|_| Error::Unavailable)?
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Artifact {
    contract_version: u32,
    source_revision: String,
    catalogue_revision: String,
    achievements: Vec<Entry>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    achievement_id: String,
    name: String,
    version: String,
    featureable: bool,
}

#[derive(Debug)]
pub struct Candidate {
    artifact: Artifact,
    digest: String,
}

pub fn revision(value: &str) -> bool {
    value
        .strip_prefix("sha256:")
        .is_some_and(|hex| sha(hex, 64))
}

fn achievement_id(value: &str) -> bool {
    value.len() <= 160
        && value.strip_prefix("oteryn:achievement/").is_some_and(|id| {
            id.split('_').all(|part| {
                !part.is_empty()
                    && part
                        .bytes()
                        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
            })
        })
}

pub fn verify(
    raw: &[u8],
    sidecar: &[u8],
    source_revision: &str,
    expected_sha256: &str,
) -> Result<Candidate> {
    if raw.len() > MAX_BYTES {
        return Err(Error::CapacityExceeded);
    }
    let digest = format!("{:x}", Sha256::digest(raw));
    if digest != expected_sha256 || sidecar.strip_suffix(b"\n") != Some(digest.as_bytes()) {
        return Err(Error::IntegrityMismatch);
    }
    let artifact: Artifact = serde_json::from_slice(raw).map_err(|_| Error::InvalidInput)?;
    if !sha(source_revision, 40) || artifact.source_revision != source_revision {
        return Err(Error::ProvenanceConflict);
    }
    if artifact.contract_version != 1 || !revision(&artifact.catalogue_revision) {
        return Err(Error::InvalidInput);
    }
    if !(1..=4096).contains(&artifact.achievements.len()) {
        return Err(Error::CapacityExceeded);
    }
    let mut previous = "";
    for entry in &artifact.achievements {
        let version = entry.version.as_bytes();
        if !achievement_id(&entry.achievement_id)
            || entry.achievement_id.as_str() <= previous
            || !(1..=128).contains(&entry.name.len())
            || entry.name.chars().any(char::is_control)
            || !(1..=128).contains(&version.len())
            || !version[0].is_ascii_alphanumeric()
            || !version
                .iter()
                .all(|b| b.is_ascii_alphanumeric() || b"._:-".contains(b))
        {
            return Err(Error::InvalidInput);
        }
        previous = &entry.achievement_id;
    }
    Ok(Candidate { artifact, digest })
}

impl Candidate {
    pub fn catalogue_revision(&self) -> &str {
        &self.artifact.catalogue_revision
    }

    /// Uses the caller's transaction so the candidate and the audit commit together.
    pub async fn persist_inactive(&self, tx: &mut Transaction<'_, Postgres>) -> Result<()> {
        let pin = &self.artifact;
        let insert = sqlx::query(
            "INSERT INTO achievement_catalogue_revisions(catalogue_revision,source_revision,artifact_sha256)
             VALUES($1,$2,$3) ON CONFLICT DO NOTHING",
        )
        .bind(&pin.catalogue_revision).bind(&pin.source_revision).bind(&self.digest)
        .execute(&mut **tx).await.map_err(|_| Error::Unavailable)?;
        if insert.rows_affected() == 0 {
            let matches: bool = sqlx::query_scalar(
                "SELECT source_revision=$2 AND artifact_sha256=$3
                 FROM achievement_catalogue_revisions WHERE catalogue_revision=$1",
            )
            .bind(&pin.catalogue_revision)
            .bind(&pin.source_revision)
            .bind(&self.digest)
            .fetch_one(&mut **tx)
            .await
            .map_err(|_| Error::Unavailable)?;
            return if matches {
                Ok(())
            } else {
                Err(Error::ProvenanceConflict)
            };
        }
        let mut entries = sqlx::QueryBuilder::new(
            "INSERT INTO achievement_catalogue_entries(catalogue_revision,achievement_id,name,version,featureable) ",
        );
        entries.push_values(&pin.achievements, |mut row, entry| {
            row.push_bind(&pin.catalogue_revision)
                .push_bind(&entry.achievement_id)
                .push_bind(&entry.name)
                .push_bind(&entry.version)
                .push_bind(entry.featureable);
        });
        entries
            .build()
            .execute(&mut **tx)
            .await
            .map_err(|_| Error::Unavailable)?;
        Ok(())
    }

    /// Select a previously imported exact pin. A real change fences all prior heads,
    /// including heads from the same digest before a rollback.
    pub async fn activate(&self, tx: &mut Transaction<'_, Postgres>) -> Result<()> {
        sqlx::query("SELECT id FROM public_projection_state WHERE id=1 FOR UPDATE")
            .fetch_one(&mut **tx)
            .await
            .map_err(|_| Error::Unavailable)?;
        let active: bool = sqlx::query_scalar(
            "SELECT activated_at IS NOT NULL FROM achievement_catalogue_revisions
             WHERE catalogue_revision=$1 AND source_revision=$2 AND artifact_sha256=$3",
        )
        .bind(self.catalogue_revision())
        .bind(&self.artifact.source_revision)
        .bind(&self.digest)
        .fetch_optional(&mut **tx)
        .await
        .map_err(|_| Error::Unavailable)?
        .ok_or(Error::ProvenanceConflict)?;
        if !active {
            sqlx::query("UPDATE achievement_catalogue_revisions SET activated_at=NULL,activation_id=NULL WHERE activated_at IS NOT NULL")
                .execute(&mut **tx).await.map_err(|_| Error::Unavailable)?;
            sqlx::query("UPDATE achievement_catalogue_revisions SET activated_at=clock_timestamp(),
                          activation_id=nextval('achievement_catalogue_activation_id') WHERE catalogue_revision=$1")
                .bind(self.catalogue_revision()).execute(&mut **tx).await.map_err(|_| Error::Unavailable)?;
        }
        Ok(())
    }
}
