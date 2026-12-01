use std::collections::BTreeMap;
use std::io::{Cursor, Read};

use zip::{CompressionMethod, ZipArchive};

use crate::{ExtractError, SourceProfile, sha256};

const MIB: u64 = 1024 * 1024;
const MAX_ARCHIVE_BYTES: u64 = 128 * MIB;
const MAX_EXPANDED_BYTES: u64 = 512 * MIB;
const MAX_ENTRY_BYTES: u64 = 64 * MIB;
const MAX_ITEM_XML_BYTES: u64 = 16 * MIB;
const MAX_ENTRIES: usize = 12_000;
const MAX_PATH_BYTES: usize = 512;
const MAX_PATH_DEPTH: usize = 24;
const ITEM_PATH: &str = "data/items/items.xml";
const ARCHIVE_ROOT: &str = "crystalserver-main";

pub(super) fn read_pinned(
    reader: impl Read,
    expected_sha256: &str,
) -> Result<Vec<u8>, ExtractError> {
    let mut bytes = Vec::new();
    reader
        .take(MAX_ARCHIVE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| ExtractError::ReadArchive)?;
    if bytes.len() as u64 > MAX_ARCHIVE_BYTES {
        return Err(ExtractError::ArchiveLimit);
    }
    if sha256(&bytes) != expected_sha256 {
        return Err(ExtractError::ArtifactMismatch);
    }
    Ok(bytes)
}

pub(super) fn read_item_source(
    bytes: &[u8],
    profile: SourceProfile,
) -> Result<(String, Vec<u8>), ExtractError> {
    let mut zip = ZipArchive::new(Cursor::new(bytes)).map_err(|_| ExtractError::InvalidZip)?;
    let (index, path) = locate_item_source(&zip, profile)?;
    zip.validate_header_consistency()
        .map_err(|_| ExtractError::InvalidZip)?;
    let entry = zip.by_index(index).map_err(|_| ExtractError::InvalidZip)?;
    let declared_size = entry.size();
    if declared_size > MAX_ITEM_XML_BYTES {
        return Err(ExtractError::ArchiveLimit);
    }

    let mut xml = Vec::new();
    entry
        .take(declared_size + 1)
        .read_to_end(&mut xml)
        .map_err(|_| ExtractError::InvalidZip)?;
    if xml.len() as u64 != declared_size {
        return Err(ExtractError::InvalidZip);
    }
    Ok((path, xml))
}

fn locate_item_source(
    zip: &ZipArchive<Cursor<&[u8]>>,
    profile: SourceProfile,
) -> Result<(usize, String), ExtractError> {
    if zip.len() > MAX_ENTRIES {
        return Err(ExtractError::ArchiveLimit);
    }
    if zip.has_duplicate_names() || zip.offset() != 0 {
        return Err(ExtractError::InvalidEntry);
    }

    let mut expanded_bytes = 0;
    let mut entries = BTreeMap::new();
    for (index, raw) in zip.file_names_raw().enumerate() {
        let entry = zip
            .by_index_data(index)
            .map_err(|_| ExtractError::InvalidZip)?;
        let raw = std::str::from_utf8(raw).map_err(|_| ExtractError::InvalidEntry)?;
        let name = entry.name().map_err(|_| ExtractError::InvalidEntry)?;
        if raw != name || entry.encrypted() {
            return Err(ExtractError::InvalidEntry);
        }
        let (path, directory) = validate_path(raw)?;

        let file_type = entry.unix_mode().unwrap_or_default() & 0o170000;
        let expected_type = if directory { 0o040000 } else { 0o100000 };
        if (file_type != 0 && file_type != expected_type) || (directory && entry.size() != 0) {
            return Err(ExtractError::InvalidEntry);
        }
        if !matches!(
            entry.compression(),
            CompressionMethod::Stored | CompressionMethod::Deflated
        ) {
            return Err(ExtractError::InvalidEntry);
        }
        if entry.size() > MAX_ENTRY_BYTES {
            return Err(ExtractError::ArchiveLimit);
        }
        expanded_bytes += entry.size();
        if expanded_bytes > MAX_EXPANDED_BYTES {
            return Err(ExtractError::ArchiveLimit);
        }

        let file = (!directory).then_some(index);
        if entries.insert(path, file).is_some() {
            return Err(ExtractError::InvalidEntry);
        }
    }

    for path in entries.keys().copied() {
        // Reject a file occupying a parent directory, regardless of ZIP entry order.
        for (end, _) in path.match_indices('/') {
            if entries.get(&path[..end]).is_some_and(Option::is_some) {
                return Err(ExtractError::InvalidEntry);
            }
        }
    }

    let wrapped_items = format!("{ARCHIVE_ROOT}/{ITEM_PATH}");
    let (index, item_path, prefix) =
        match (entries.get(ITEM_PATH), entries.get(wrapped_items.as_str())) {
            (Some(Some(index)), None) => (*index, ITEM_PATH, ""),
            (None, Some(Some(index))) => (*index, wrapped_items.as_str(), "crystalserver-main/"),
            (None, None) => return Err(ExtractError::MissingSource),
            _ => return Err(ExtractError::InvalidEntry),
        };
    // Accept one layout. A wrapped archive must have no sibling tree; a flat archive
    // must not also carry a wrapper which could shadow profile files.
    let has_mixed_roots = entries.keys().any(|path| {
        let in_wrapper = *path == ARCHIVE_ROOT
            || path
                .strip_prefix(ARCHIVE_ROOT)
                .is_some_and(|suffix| suffix.starts_with('/'));
        in_wrapper == prefix.is_empty()
    });
    if has_mixed_roots {
        return Err(ExtractError::InvalidEntry);
    }

    let profile_prefix = format!("{prefix}{}/", profile.directory());
    if !entries
        .range(profile_prefix.as_str()..)
        .take_while(|(path, _)| path.starts_with(&profile_prefix))
        .any(|(_, file)| file.is_some())
    {
        return Err(ExtractError::MissingSource);
    }
    Ok((index, item_path.to_owned()))
}

fn validate_path(raw: &str) -> Result<(&str, bool), ExtractError> {
    let path = raw.strip_suffix('/').unwrap_or(raw);
    if raw.len() > MAX_PATH_BYTES || path.split('/').count() > MAX_PATH_DEPTH {
        return Err(ExtractError::ArchiveLimit);
    }
    if raw.contains(['\\', ':'])
        || raw.chars().any(char::is_control)
        || path
            .split('/')
            .any(|part| part.is_empty() || part == "." || part == "..")
    {
        return Err(ExtractError::InvalidEntry);
    }
    Ok((path, path.len() != raw.len()))
}
