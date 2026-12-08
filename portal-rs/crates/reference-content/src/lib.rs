//! Offline, static extraction of pinned, non-authoritative reference facts.

mod archive;
mod items;

#[cfg(test)]
mod tests;

use std::io::Read;

use serde::Serialize;
use sha2::{Digest, Sha256};
use thiserror::Error;
use time::{OffsetDateTime, UtcOffset};

use crate::items::ItemFact;

const SOURCE_NAME: &str = "crystalserver-main.zip";
const SOURCE_SHA256: &str = "920a59e15175a5f53721f60b17f4bb37370bf0b61cd91abb4c909bf0d85e5f26";
const CONTRACT_VERSION: u32 = 1;
const EXTRACTOR_VERSION: u32 = 1;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum ExtractionMode {
    #[default]
    Disabled,
    Enabled,
}

#[derive(Clone, Copy, Debug, Serialize, Eq, PartialEq)]
pub enum SourceProfile {
    #[serde(rename = "data-global")]
    Global,
    #[serde(rename = "data-crystal")]
    Crystal,
}

impl SourceProfile {
    fn directory(self) -> &'static str {
        match self {
            Self::Global => "data-global",
            Self::Crystal => "data-crystal",
        }
    }
}

#[derive(Debug, Error)]
pub enum ExtractError {
    #[error("reference extraction is disabled")]
    Disabled,
    #[error("cannot read the local reference archive")]
    ReadArchive,
    #[error("reference archive SHA-256 does not match the pinned artifact")]
    ArtifactMismatch,
    #[error("reference archive exceeds an extraction limit")]
    ArchiveLimit,
    #[error("invalid or unsupported reference ZIP")]
    InvalidZip,
    #[error("unsafe, ambiguous, or unsupported reference ZIP entry")]
    InvalidEntry,
    #[error("reference archive does not contain the selected profile and shared item source")]
    MissingSource,
    #[error("item source exceeds an extraction limit")]
    ItemLimit,
    #[error("invalid or unsupported item XML")]
    InvalidItems,
    #[error("conflicting source-local item IDs")]
    ConflictingItems,
    #[error("cannot serialize the reference snapshot")]
    Serialization,
}

/// A sealed, offline snapshot with unverified publication rights.
#[derive(Debug, Serialize)]
pub struct Snapshot {
    #[serde(flatten)]
    provenance: Provenance,
    reference_snapshot_id: String,
    #[serde(with = "time::serde::rfc3339")]
    extracted_at: OffsetDateTime,
    facts: Vec<ItemFact>,
}

/// The stable part of the snapshot. Processing time is excluded from the identity.
#[derive(Debug, Serialize)]
struct Provenance {
    reference_contract_version: u32,
    source_evidence_class: &'static str,
    source_kind: &'static str,
    reference_source_id: &'static str,
    source_artifact_name: &'static str,
    source_artifact_sha256: String,
    source_profile_id: SourceProfile,
    fact_family: &'static str,
    source_paths: [String; 1],
    extractor_id: &'static str,
    extractor_version: u32,
    transformation_digest: String,
    coverage_scope: CoverageScope,
    completeness_state: &'static str,
    fact_family_classification: &'static str,
    semantic_state: &'static str,
    review_state: &'static str,
    applicability: &'static str,
    publication_rights_state: &'static str,
    payload_digest: String,
}

#[derive(Debug, Serialize)]
struct CoverageScope {
    source_selection: &'static str,
    fields: [&'static str; 5],
}

/// Extract shared item facts for exactly one profile from the pinned CrystalServer ZIP.
/// The caller supplies the processing time recorded in the snapshot.
pub fn extract(
    mode: ExtractionMode,
    archive: impl Read,
    profile: SourceProfile,
    extracted_at: OffsetDateTime,
) -> Result<Snapshot, ExtractError> {
    if mode == ExtractionMode::Disabled {
        return Err(ExtractError::Disabled);
    }
    extract_pinned(archive, SOURCE_SHA256, profile, extracted_at)
}

fn extract_pinned(
    archive: impl Read,
    expected_sha256: &str,
    profile: SourceProfile,
    extracted_at: OffsetDateTime,
) -> Result<Snapshot, ExtractError> {
    let bytes = archive::read_pinned(archive, expected_sha256)?;
    let (path, xml) = archive::read_item_source(&bytes, profile)?;
    let facts = items::normalize(&xml)?;
    let provenance = Provenance {
        reference_contract_version: CONTRACT_VERSION,
        source_evidence_class: "NON_AUTHORITATIVE_REFERENCE",
        source_kind: "CRYSTALSERVER_ZIP",
        reference_source_id: "crystalserver",
        source_artifact_name: SOURCE_NAME,
        source_artifact_sha256: expected_sha256.to_owned(),
        source_profile_id: profile,
        fact_family: "items",
        source_paths: [path],
        extractor_id: "crystalserver-item-xml",
        extractor_version: EXTRACTOR_VERSION,
        transformation_digest: transformation_digest(),
        coverage_scope: CoverageScope {
            source_selection: "SHARED_ITEM_XML",
            fields: ["id", "weight", "armor", "defense", "attack"],
        },
        completeness_state: "COMPLETE_FOR_DECLARED_SCOPE",
        fact_family_classification: "DIRECT_STRUCTURED",
        semantic_state: "TRANSFORMED",
        review_state: "STRUCTURALLY_VALIDATED",
        applicability: "UNKNOWN",
        publication_rights_state: "UNVERIFIED",
        payload_digest: canonical_digest(&facts)?,
    };
    let reference_snapshot_id = canonical_digest(&provenance)?;
    Ok(Snapshot {
        provenance,
        reference_snapshot_id,
        extracted_at: extracted_at
            .checked_to_offset(UtcOffset::UTC)
            .ok_or(ExtractError::Serialization)?,
        facts,
    })
}

fn transformation_digest() -> String {
    // Bind the extraction and serialization source to the recipe, in fixed order.
    let recipe: [&[u8]; 4] = [
        include_bytes!("../Cargo.toml"),
        include_bytes!("lib.rs"),
        include_bytes!("archive.rs"),
        include_bytes!("items.rs"),
    ];
    let mut hash = Sha256::new();
    for file in recipe {
        hash.update((file.len() as u64).to_be_bytes());
        hash.update(file);
    }
    hex::encode(hash.finalize())
}

fn canonical_digest(value: &impl Serialize) -> Result<String, ExtractError> {
    let bytes = serde_json_canonicalizer::to_vec(value).map_err(|_| ExtractError::Serialization)?;
    Ok(sha256(&bytes))
}

fn sha256(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}
