use std::io::{Cursor, Write};

use serde_json::json;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipWriter};

use super::*;

const SIMPLE_ITEMS: &[u8] = br#"<items><item id="1"/></items>"#;
const ITEM_PATH: &str = "data/items/items.xml";

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

type Zip = ZipWriter<Cursor<Vec<u8>>>;

fn archive(write_entries: impl FnOnce(&mut Zip) -> TestResult) -> TestResult<Vec<u8>> {
    let mut zip = ZipWriter::new(Cursor::new(Vec::new()));
    write_entries(&mut zip)?;
    Ok(zip.finish()?.into_inner())
}

fn file(zip: &mut Zip, path: &str, bytes: &[u8]) -> TestResult {
    let options = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
    zip.start_file(path, options)?;
    zip.write_all(bytes)?;
    Ok(())
}

fn fixture(xml: &[u8]) -> TestResult<Vec<u8>> {
    archive(|zip| {
        file(zip, ITEM_PATH, xml)?;
        // The profile files are only inventoried.
        file(zip, "data-global/profile.lua", b"this is not valid Lua!")?;
        Ok(())
    })
}

fn snapshot(bytes: &[u8], profile: SourceProfile, seconds: i64) -> Result<Snapshot, ExtractError> {
    extract_pinned(
        bytes,
        &sha256(bytes),
        profile,
        OffsetDateTime::UNIX_EPOCH + time::Duration::seconds(seconds),
    )
}

#[test]
fn disabled_and_mismatched_artifacts_fail_before_zip_parsing() {
    let time = OffsetDateTime::UNIX_EPOCH;
    assert!(matches!(
        extract(
            ExtractionMode::default(),
            std::io::repeat(0),
            SourceProfile::Global,
            time,
        ),
        Err(ExtractError::Disabled)
    ));
    assert!(matches!(
        extract(
            ExtractionMode::Enabled,
            &b"not a zip"[..],
            SourceProfile::Global,
            time,
        ),
        Err(ExtractError::ArtifactMismatch)
    ));
    assert!(matches!(
        snapshot(b"not a zip", SourceProfile::Global, 0),
        Err(ExtractError::InvalidZip)
    ));
}

#[test]
fn normalizes_ranges_and_numeric_fields_without_copying_or_defaulting() -> TestResult {
    let bytes = fixture(
        br#"<items>
            <item id="91" name="private source label">
                <attribute key="description" value="private source prose"/>
                <attribute key="weight" value="1200"/>
                <attribute key="attack" value="-3"/>
                <attribute key="armor" value="6"/>
                <attribute key="defense" value="0"/>
            </item>
            <item fromid="0004" toid="5"><attribute key="unselected" value="7"/></item>
        </items>"#,
    )?;
    let output = serde_json::to_value(snapshot(&bytes, SourceProfile::Global, 0)?)?;
    assert_eq!(
        output["facts"],
        json!([
            {"source_local_key": 4, "source_path_index": 0},
            {"source_local_key": 5, "source_path_index": 0},
            {"source_local_key": 91, "source_path_index": 0, "weight": 1200,
             "attack": -3, "armor": 6, "defense": 0}
        ])
    );
    assert_eq!(output["source_paths"], json!([ITEM_PATH]));
    assert_eq!(
        output["coverage_scope"]["source_selection"],
        "SHARED_ITEM_XML"
    );
    assert_eq!(output["completeness_state"], "COMPLETE_FOR_DECLARED_SCOPE");
    assert_eq!(output["fact_family_classification"], "DIRECT_STRUCTURED");
    assert_eq!(output["semantic_state"], "TRANSFORMED");
    assert_eq!(output["review_state"], "STRUCTURALLY_VALIDATED");
    assert_eq!(output["applicability"], "UNKNOWN");
    assert_eq!(output["publication_rights_state"], "UNVERIFIED");
    Ok(())
}

#[test]
fn pins_provenance_and_isolates_profile_and_processing_time() -> TestResult {
    let bytes = archive(|zip| {
        zip.add_directory("crystalserver-main", SimpleFileOptions::default())?;
        file(zip, "crystalserver-main/data/items/items.xml", SIMPLE_ITEMS)?;
        file(
            zip,
            "crystalserver-main/data-global/items/items.xml",
            b"wrong item source",
        )?;
        file(
            zip,
            "crystalserver-main/data-crystal/items/items.xml",
            b"another wrong source",
        )?;
        Ok(())
    })?;
    let global = snapshot(&bytes, SourceProfile::Global, 0)?;
    let same = snapshot(&bytes, SourceProfile::Global, 0)?;
    assert_eq!(serde_json::to_vec(&global)?, serde_json::to_vec(&same)?);

    let output = serde_json::to_value(&global)?;
    let later = serde_json::to_value(snapshot(&bytes, SourceProfile::Global, 1)?)?;
    let crystal = serde_json::to_value(snapshot(&bytes, SourceProfile::Crystal, 0)?)?;
    assert_eq!(output["reference_contract_version"], 1);
    assert_eq!(
        output["source_evidence_class"],
        "NON_AUTHORITATIVE_REFERENCE"
    );
    assert_eq!(output["source_kind"], "CRYSTALSERVER_ZIP");
    assert_eq!(output["reference_source_id"], "crystalserver");
    assert_eq!(output["source_artifact_name"], SOURCE_NAME);
    assert_eq!(output["source_artifact_sha256"], sha256(&bytes));
    assert_eq!(output["fact_family"], "items");
    assert_eq!(output["extractor_id"], "crystalserver-item-xml");
    assert_eq!(output["extractor_version"], 1);
    assert_eq!(output["transformation_digest"], transformation_digest());
    assert_eq!(
        output["source_paths"],
        json!(["crystalserver-main/data/items/items.xml"])
    );
    assert_eq!(output["source_profile_id"], "data-global");
    assert_eq!(crystal["source_profile_id"], "data-crystal");
    assert_eq!(output["facts"], crystal["facts"]);
    assert_eq!(output["payload_digest"], crystal["payload_digest"]);
    assert_ne!(
        output["reference_snapshot_id"],
        crystal["reference_snapshot_id"]
    );
    assert_ne!(output["extracted_at"], later["extracted_at"]);
    assert_eq!(
        output["reference_snapshot_id"],
        later["reference_snapshot_id"]
    );

    let mut metadata = output
        .as_object()
        .ok_or("expected snapshot object")?
        .clone();
    let id = metadata
        .remove("reference_snapshot_id")
        .ok_or("missing snapshot ID")?;
    metadata.remove("extracted_at");
    let facts = metadata.remove("facts").ok_or("missing snapshot facts")?;
    assert_eq!(metadata["payload_digest"], canonical_digest(&facts)?);
    assert_eq!(id, canonical_digest(&metadata)?);
    Ok(())
}

#[test]
fn serializes_processing_time_as_utc_rfc3339() -> TestResult {
    let bytes = fixture(SIMPLE_ITEMS)?;
    let extracted_at = OffsetDateTime::UNIX_EPOCH
        .replace_nanosecond(123_456_789)?
        .to_offset(UtcOffset::from_hms(5, 30, 0)?);
    let output = serde_json::to_value(extract_pinned(
        bytes.as_slice(),
        &sha256(&bytes),
        SourceProfile::Global,
        extracted_at,
    )?)?;
    assert_eq!(output["extracted_at"], "1970-01-01T00:00:00.123456789Z");
    Ok(())
}

#[test]
fn requires_selected_profile_and_exact_shared_path() -> TestResult {
    let bytes = fixture(SIMPLE_ITEMS)?;
    assert!(matches!(
        snapshot(&bytes, SourceProfile::Crystal, 0),
        Err(ExtractError::MissingSource)
    ));
    let bytes = archive(|zip| file(zip, "data-global/items/items.xml", SIMPLE_ITEMS))?;
    assert!(matches!(
        snapshot(&bytes, SourceProfile::Global, 0),
        Err(ExtractError::MissingSource)
    ));
    let bytes = archive(|zip| {
        file(zip, ITEM_PATH, SIMPLE_ITEMS)?;
        file(zip, "crystalserver-main/data/items/items.xml", SIMPLE_ITEMS)?;
        file(zip, "data-global/marker", b"")?;
        Ok(())
    })?;
    assert!(matches!(
        snapshot(&bytes, SourceProfile::Global, 0),
        Err(ExtractError::InvalidEntry)
    ));
    Ok(())
}

#[test]
fn rejects_unsafe_archive_paths_and_entry_types() -> TestResult {
    for bad_path in [
        "../outside",
        "/absolute",
        "data/../alias",
        "data/./alias",
        "data//alias",
        "data\\windows",
        "D:drive",
        "data/items", // Occupies a directory as a file.
    ] {
        let bytes = archive(|zip| {
            file(zip, ITEM_PATH, SIMPLE_ITEMS)?;
            file(zip, "data-global/marker", b"")?;
            file(zip, bad_path, b"")?;
            Ok(())
        })?;
        assert!(
            matches!(
                snapshot(&bytes, SourceProfile::Global, 0),
                Err(ExtractError::InvalidEntry)
            ),
            "{bad_path}"
        );
    }

    let bytes = archive(|zip| {
        file(zip, ITEM_PATH, SIMPLE_ITEMS)?;
        zip.add_symlink("data-global/link", "target", SimpleFileOptions::default())?;
        Ok(())
    })?;
    assert!(matches!(
        snapshot(&bytes, SourceProfile::Global, 0),
        Err(ExtractError::InvalidEntry)
    ));
    Ok(())
}

#[test]
fn rejects_duplicate_zip_names_and_mismatched_local_headers() -> TestResult {
    let mut bytes = archive(|zip| {
        file(zip, ITEM_PATH, SIMPLE_ITEMS)?;
        file(zip, "data-global/a", b"")?;
        file(zip, "data-global/b", b"")?;
        Ok(())
    })?;
    let names = b"data-global/b";
    let positions: Vec<_> = bytes
        .windows(names.len())
        .enumerate()
        .filter_map(|(index, window)| (window == names).then_some(index))
        .collect();
    let [local, central] = positions.as_slice() else {
        return Err("expected local and central fixture paths".into());
    };
    bytes[local + names.len() - 1] = b'a';
    assert!(matches!(
        snapshot(&bytes, SourceProfile::Global, 0),
        Err(ExtractError::InvalidZip)
    ));
    bytes[central + names.len() - 1] = b'a';
    assert!(matches!(
        snapshot(&bytes, SourceProfile::Global, 0),
        Err(ExtractError::InvalidEntry)
    ));
    Ok(())
}

#[test]
fn rejects_archive_inventory_and_expansion_over_limits() -> TestResult {
    let long_path = format!("data-global/{}", "x".repeat(512));
    let deep_path = format!("data-global/{}x", "d/".repeat(24));
    for path in [&long_path, &deep_path] {
        let bytes = archive(|zip| {
            file(zip, ITEM_PATH, SIMPLE_ITEMS)?;
            file(zip, path, b"")?;
            Ok(())
        })?;
        assert!(matches!(
            snapshot(&bytes, SourceProfile::Global, 0),
            Err(ExtractError::ArchiveLimit)
        ));
    }

    let bytes = archive(|zip| {
        for id in 0..12_001 {
            zip.start_file(format!("data-global/{id}"), SimpleFileOptions::default())?;
        }
        Ok(())
    })?;
    assert!(matches!(
        snapshot(&bytes, SourceProfile::Global, 0),
        Err(ExtractError::ArchiveLimit)
    ));

    // Use central-directory size claims to exercise policy without creating a large archive.
    let bytes = archive(|zip| {
        file(zip, ITEM_PATH, SIMPLE_ITEMS)?;
        for id in 0..9 {
            file(zip, &format!("data-global/{id}"), b"x")?;
        }
        Ok(())
    })?;
    for size in [64_u32 * 1024 * 1024, 64 * 1024 * 1024 + 1] {
        let mut bad_sizes = bytes.clone();
        let records: Vec<_> = bytes
            .windows(4)
            .enumerate()
            .filter_map(|(i, magic)| (magic == b"PK\x01\x02").then_some(i))
            .collect();
        assert_eq!(records.len(), 10);
        for offset in &records[1..] {
            bad_sizes[offset + 24..offset + 28].copy_from_slice(&size.to_le_bytes());
        }
        assert!(matches!(
            snapshot(&bad_sizes, SourceProfile::Global, 0),
            Err(ExtractError::ArchiveLimit)
        ));
    }
    Ok(())
}

#[test]
fn rejects_malformed_xml_and_any_dtd() -> TestResult {
    for xml in [
        &b"\xff"[..],
        b"<items><item id='1'></items>",
        b"<items><item id='1'/></items><extra/>",
        b"<items><item id='1'/><surprise/></items>",
        b"<items><item id='1'><attribute key='armor' value='1.5'/></item></items>",
        b"<items><item id='1'><attribute key='armor' value='1'/><attribute key='armor' value='2'/></item></items>",
        b"<items><item fromid='7' toid='5'/></items>",
        b"<items><item fromid='7'/></items>",
        b"<items><item id='4294967296'/></items>",
        b"<items><item id='0'/></items>",
        b"<items/>",
        b"<!DOCTYPE items [<!ENTITY id '1'>]><items><item id='&id;'/></items>",
        b"<!DOCTYPE items SYSTEM 'external.dtd'><items><item id='1'/></items>",
    ] {
        assert!(matches!(
            snapshot(&fixture(xml)?, SourceProfile::Global, 0),
            Err(ExtractError::InvalidItems)
        ));
    }
    Ok(())
}

#[test]
fn rejects_range_overlap_and_bounds_xml_depth_and_fact_expansion() -> TestResult {
    let duplicate = fixture(b"<items><item fromid='1' toid='3'/><item id='3'/></items>")?;
    assert!(matches!(
        snapshot(&duplicate, SourceProfile::Global, 0),
        Err(ExtractError::ConflictingItems)
    ));
    let huge_range = fixture(b"<items><item fromid='1' toid='4294967295'/></items>")?;
    assert!(matches!(
        snapshot(&huge_range, SourceProfile::Global, 0),
        Err(ExtractError::ItemLimit)
    ));
    let deep = format!(
        "<items><item id='1'><attribute key='unselected'>{}{}</attribute></item></items>",
        "<child>".repeat(17),
        "</child>".repeat(17)
    );
    assert!(matches!(
        snapshot(&fixture(deep.as_bytes())?, SourceProfile::Global, 0),
        Err(ExtractError::ItemLimit)
    ));
    Ok(())
}

#[test]
fn ignores_source_order_when_hashing_normalized_facts() -> TestResult {
    let a = fixture(b"<items><item id='4'/><item id='5'/></items>")?;
    let b = fixture(b"<items><item id='5'/><item id='4'/></items>")?;
    let c = fixture(b"<items><item id='4'/><item id='6'/></items>")?;
    let a = snapshot(&a, SourceProfile::Global, 0)?;
    let b = snapshot(&b, SourceProfile::Global, 0)?;
    let c = snapshot(&c, SourceProfile::Global, 0)?;
    assert_eq!(a.provenance.payload_digest, b.provenance.payload_digest);
    assert_ne!(a.reference_snapshot_id, b.reference_snapshot_id);
    assert_ne!(a.provenance.payload_digest, c.provenance.payload_digest);
    Ok(())
}

#[test]
fn rejects_item_member_size_lies_and_bad_crc() -> TestResult {
    let original = fixture(SIMPLE_ITEMS)?;
    let central = original
        .windows(4)
        .position(|magic| magic == b"PK\x01\x02")
        .ok_or("missing central-directory entry")?;
    for (local, directory, value) in [
        (22, central + 24, 1_u32), // Declared uncompressed size.
        (14, central + 16, 0),     // CRC-32.
    ] {
        let mut bytes = original.clone();
        bytes[local..local + 4].copy_from_slice(&value.to_le_bytes());
        bytes[directory..directory + 4].copy_from_slice(&value.to_le_bytes());
        assert!(matches!(
            snapshot(&bytes, SourceProfile::Global, 0),
            Err(ExtractError::InvalidZip)
        ));
    }
    Ok(())
}
