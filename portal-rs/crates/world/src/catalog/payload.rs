//! CATALOG_EXPORT_V1 public WorldProject profile, payload revision 1.
//! Other profiles retain the envelope's bounded-carrier rules.
use super::{CAPABILITIES, Entity, Error, Relation, Result, Snapshot};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

const PROFILE: &str = "oteryn:profile.public-content-view-v1";
const ENTITY_FIELDS: &[&str] = &["payload_revision", "definition_revision"];
const U32_MAX: i64 = u32::MAX as i64;
/// The wiki projection's key and name bounds: a longer value would silently
/// withhold the whole category, so it is refused here instead.
const PROJECTED_KEY_BYTES: usize = 512;
const PROJECTED_NAME_BYTES: usize = 256;

pub(super) fn validate(snapshot: &Snapshot, entities: &BTreeMap<&str, &str>) -> Result<()> {
    if snapshot.content_profile_id != PROFILE {
        return Ok(());
    }
    if !matches!(
        snapshot.authority_epoch.as_str(),
        "preproduction-unallocated" | super::TESTING_EPOCH
    ) || !states_every_capability(snapshot)
        || !snapshot.tombstones.is_empty()
    {
        return Err(Error::InvalidInput);
    }

    let mut emitted = BTreeSet::new();
    let mut towns = Towns::default();
    for entity in &snapshot.entities {
        validate_entity(entity)?;
        if entity.r#type == "town" {
            towns.admit(&entity.data)?;
        }
        emitted.insert(entity.capability_id.as_str());
    }
    for relation in &snapshot.relations {
        validate_relation(relation, entities)?;
        emitted.insert(relation.capability_id.as_str());
    }

    // The envelope already requires aligned, sorted manifests.
    for (support, completeness) in snapshot
        .capability_manifest
        .iter()
        .zip(&snapshot.completeness_manifest)
    {
        let present = emitted.contains(support.capability_id.as_str());
        if present != (support.support == "supported")
            || present != (completeness.state != "unknown")
        {
            return Err(Error::InvalidInput);
        }
    }
    Ok(())
}

/// The envelope already refuses unknown and repeated names. `town` joined the
/// profile later, so an export from before it may leave out exactly that one.
fn states_every_capability(snapshot: &Snapshot) -> bool {
    CAPABILITIES.iter().all(|name| {
        *name == "town"
            || snapshot
                .capability_manifest
                .iter()
                .any(|stated| stated.capability_id == *name)
    })
}

/// A town id, name and area each belong to one town of the snapshot.
#[derive(Default)]
struct Towns<'a> {
    ids: BTreeSet<i64>,
    names: BTreeSet<&'a str>,
    areas: BTreeSet<&'a str>,
}

impl<'a> Towns<'a> {
    fn admit(&mut self, data: &'a Value) -> Result<()> {
        if self
            .ids
            .insert(integer(&data["town_id"], 0, i64::from(u16::MAX))?)
            && self.names.insert(source_text(&data["name"])?)
            && data["area_key"]
                .as_str()
                .is_none_or(|area| self.areas.insert(area))
        {
            Ok(())
        } else {
            Err(Error::InvalidInput)
        }
    }
}

fn validate_entity(entity: &Entity) -> Result<()> {
    let data = &entity.data;
    if entity.r#type != entity.capability_id || data["payload_revision"].as_i64() != Some(1) {
        return Err(Error::InvalidInput);
    }
    let revision = text(&data["definition_revision"])?;
    let lower = revision.to_ascii_lowercase();
    if revision.len() > 512
        || !revision.bytes().all(|byte| byte.is_ascii_graphic())
        || ["fixture", "synthetic", "evidence", "test-only"]
            .iter()
            .any(|marker| lower.contains(marker))
        || lower
            .split([':', '.', '/', '_', '-'])
            .any(|part| part == "test")
    {
        return Err(Error::InvalidInput);
    }

    match entity.r#type.as_str() {
        "item" => {
            exact_fields(
                data,
                &[
                    "payload_revision",
                    "definition_revision",
                    "materializable",
                    "stack_class",
                ],
                &["name"],
            )?;
            let materializable = data["materializable"]
                .as_bool()
                .ok_or(Error::InvalidInput)?;
            match data["stack_class"].as_str() {
                Some("NonStackable" | "StackCapable") => {}
                Some("Unknown") if !materializable => {}
                _ => return Err(Error::InvalidInput),
            }
            if let Some(name) = data.get("name")
                && text(name)?.len() > 46
            {
                return Err(Error::InvalidInput);
            }
            Ok(())
        }
        "creature" => validate_creature(data),
        "npc" => exact_fields(data, ENTITY_FIELDS, &[]),
        "spell" => validate_spell(&entity.content_key, data),
        "town" => validate_town(&entity.content_key, data),
        _ => Err(Error::InvalidInput),
    }
}

fn validate_creature(data: &Value) -> Result<()> {
    exact_fields(
        data,
        ENTITY_FIELDS,
        &[
            "name",
            "health",
            "experience",
            "speed",
            "armor",
            "resistances",
            "immunities",
        ],
    )?;
    if let Some(name) = data.get("name") {
        source_text(name)?;
    }
    for (field, min, max) in [
        ("health", 1, i64::MAX),
        ("experience", 0, i64::MAX),
        ("speed", 0, U32_MAX),
        ("armor", 0, U32_MAX),
    ] {
        if let Some(value) = data.get(field) {
            integer(value, min, max)?;
        }
    }

    let mut previous = None;
    for resistance in optional_array(data, "resistances")? {
        exact_fields(resistance, &["damage_type", "percent"], &[])?;
        check_damage_type(&resistance["damage_type"], &mut previous)?;
        let percent = &resistance["percent"];
        exact_fields(percent, &["numerator", "denominator"], &[])?;
        let numerator = integer(&percent["numerator"], i64::MIN, i64::MAX)?;
        let denominator = integer(&percent["denominator"], 1, i64::MAX)?;
        let (mut a, mut b) = (numerator.unsigned_abs(), denominator.unsigned_abs());
        while b != 0 {
            (a, b) = (b, a % b);
        }
        if a != 1 {
            return Err(Error::InvalidInput);
        }
    }
    let mut previous = None;
    for immunity in optional_array(data, "immunities")? {
        check_damage_type(immunity, &mut previous)?;
    }
    Ok(())
}

/// The public view of one spell. `groups` keeps the producer's order (primary
/// first), so it is checked for unique names and never for sorting.
fn validate_spell(content_key: &str, data: &Value) -> Result<()> {
    exact_fields(
        data,
        &[
            "payload_revision",
            "definition_revision",
            "name",
            "carrier",
            "vocations",
            "level",
            "soul",
            "cooldown_ms",
            "premium",
            "wheel_unlock",
            "groups",
        ],
        &["words", "magic_level", "mana"],
    )?;
    let (prefix, carried, not_carried) = match data["carrier"].as_str() {
        Some("instant") => ("oteryn:spell.", "words", "magic_level"),
        Some("rune") => ("oteryn:spell.rune.", "magic_level", "words"),
        _ => return Err(Error::InvalidInput),
    };
    // The rune namespace sits inside `oteryn:spell.`, so only a rune may use it.
    if content_key.len() > PROJECTED_KEY_BYTES
        || !content_key
            .strip_prefix(prefix)
            .is_some_and(|slug| !slug.is_empty())
        || (prefix == "oteryn:spell." && content_key.starts_with("oteryn:spell.rune."))
        || data.get(carried).is_none()
        || data.get(not_carried).is_some()
        || source_text(&data["name"])?.len() > PROJECTED_NAME_BYTES
    {
        return Err(Error::InvalidInput);
    }
    if let Some(words) = data.get("words") {
        source_text(words)?;
    }
    for field in ["level", "soul", "cooldown_ms", "magic_level", "mana"] {
        if let Some(value) = data.get(field) {
            integer(value, 0, U32_MAX)?;
        }
    }
    if !data["premium"].is_boolean() || !data["wheel_unlock"].is_boolean() {
        return Err(Error::InvalidInput);
    }

    let vocations = data["vocations"].as_array().ok_or(Error::InvalidInput)?;
    let mut previous = None;
    for vocation in vocations {
        let vocation = source_text(vocation)?;
        if previous.is_some_and(|prior| prior >= vocation) {
            return Err(Error::InvalidInput);
        }
        previous = Some(vocation);
    }

    let groups = data["groups"].as_array().ok_or(Error::InvalidInput)?;
    let mut names = BTreeSet::new();
    for group in groups {
        exact_fields(group, &["group", "cooldown_ms"], &[])?;
        if !names.insert(source_text(&group["group"])?) {
            return Err(Error::InvalidInput);
        }
        integer(&group["cooldown_ms"], 0, U32_MAX)?;
    }
    if vocations.is_empty() || groups.is_empty() {
        return Err(Error::InvalidInput);
    }
    Ok(())
}

/// One town of the World map. The area link is optional: some towns have no area,
/// and the area's slug may differ from the town's name.
fn validate_town(content_key: &str, data: &Value) -> Result<()> {
    exact_fields(
        data,
        &["payload_revision", "definition_revision", "town_id", "name"],
        &["area_key"],
    )?;
    if content_key.len() > PROJECTED_KEY_BYTES
        || content_key
            .strip_prefix("oteryn:town.")
            .is_none_or(str::is_empty)
        || source_text(&data["name"])?.len() > PROJECTED_NAME_BYTES
        || data
            .get("area_key")
            .is_some_and(|area| !area.as_str().is_some_and(town_area))
    {
        return Err(Error::InvalidInput);
    }
    Ok(())
}

fn town_area(key: &str) -> bool {
    key.len() <= PROJECTED_KEY_BYTES
        && key
            .strip_prefix("oteryn:content.area.")
            .and_then(|rest| rest.split_once('.'))
            .is_some_and(|(level, slug)| {
                matches!(level, "city" | "region" | "subregion")
                    && !slug.is_empty()
                    && slug
                        .bytes()
                        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
            })
}

fn check_damage_type<'a>(value: &'a Value, previous: &mut Option<&'a str>) -> Result<()> {
    let damage_type = source_text(value)?;
    if previous.is_some_and(|prior| prior >= damage_type) {
        return Err(Error::InvalidInput);
    }
    *previous = Some(damage_type);
    Ok(())
}

fn validate_relation(relation: &Relation, entities: &BTreeMap<&str, &str>) -> Result<()> {
    let data = &relation.data;
    if relation.r#type != relation.capability_id
        || data["payload_revision"].as_i64() != Some(1)
        || relation
            .target
            .as_deref()
            .and_then(|key| entities.get(key))
            .copied()
            != Some("item")
    {
        return Err(Error::InvalidInput);
    }

    let (source_kind, ordinal_marker) = match relation.r#type.as_str() {
        "creature_loot" => ("creature", ".loot."),
        "npc_shop" => ("npc", ".row."),
        _ => return Err(Error::InvalidInput),
    };
    if entities.get(relation.source.as_str()).copied() != Some(source_kind) {
        return Err(Error::InvalidInput);
    }
    let (prefix, ordinal) = relation
        .relation_key
        .rsplit_once(ordinal_marker)
        .ok_or(Error::InvalidInput)?;
    if ordinal.is_empty()
        || (ordinal.len() > 1 && ordinal.starts_with('0'))
        || !ordinal.bytes().all(|byte| byte.is_ascii_digit())
    {
        return Err(Error::InvalidInput);
    }

    if source_kind == "creature" {
        if prefix != relation.source {
            return Err(Error::InvalidInput);
        }
        exact_fields(
            data,
            &[
                "payload_revision",
                "algorithm",
                "min_count",
                "max_count",
                "probability_ppm",
            ],
            &[],
        )?;
        if data["algorithm"].as_str() != Some("IndependentBernoulliPpm") {
            return Err(Error::InvalidInput);
        }
        let min = integer(&data["min_count"], 1, U32_MAX)?;
        integer(&data["max_count"], min, U32_MAX)?;
        integer(&data["probability_ppm"], 0, 1_000_000)?;
    } else {
        let service = prefix
            .strip_prefix(relation.source.as_str())
            .and_then(|suffix| suffix.strip_prefix(".shop."))
            .ok_or(Error::InvalidInput)?;
        if !service
            .bytes()
            .enumerate()
            .any(|(index, byte)| byte == b'.' && index > 0 && index + 1 < service.len())
        {
            return Err(Error::InvalidInput);
        }
        exact_fields(
            data,
            &[
                "payload_revision",
                "direction",
                "unit_price",
                "count",
                "sub_type",
                "currency",
            ],
            &[],
        )?;
        if !matches!(
            data["direction"].as_str(),
            Some("BuyFromPlayer" | "SellToPlayer")
        ) {
            return Err(Error::InvalidInput);
        }
        integer(&data["unit_price"], 0, i64::MAX)?;
        for (field, min, max) in [("count", 1, U32_MAX), ("sub_type", 0, i64::from(u16::MAX))] {
            if !data[field].is_null() {
                integer(&data[field], min, max)?;
            }
        }
        if !data["currency"].is_null()
            && data["currency"]
                .as_str()
                .and_then(|key| entities.get(key))
                .copied()
                != Some("item")
        {
            return Err(Error::InvalidInput);
        }
    }
    Ok(())
}

fn exact_fields(value: &Value, required: &[&str], optional: &[&str]) -> Result<()> {
    let object = value.as_object().ok_or(Error::InvalidInput)?;
    if required.iter().all(|key| object.contains_key(*key))
        && object
            .keys()
            .all(|key| required.contains(&key.as_str()) || optional.contains(&key.as_str()))
    {
        Ok(())
    } else {
        Err(Error::InvalidInput)
    }
}

fn optional_array<'a>(data: &'a Value, key: &str) -> Result<&'a [Value]> {
    match data.get(key) {
        None => Ok(&[]),
        Some(value) => value
            .as_array()
            .map(Vec::as_slice)
            .ok_or(Error::InvalidInput),
    }
}

fn integer(value: &Value, min: i64, max: i64) -> Result<i64> {
    value
        .as_i64()
        .filter(|n| (min..=max).contains(n))
        .ok_or(Error::InvalidInput)
}

fn text(value: &Value) -> Result<&str> {
    value
        .as_str()
        .filter(|text| !text.is_empty())
        .ok_or(Error::InvalidInput)
}

fn source_text(value: &Value) -> Result<&str> {
    let text = text(value)?;
    if text.trim() != text || text.chars().any(char::is_control) {
        return Err(Error::InvalidInput);
    }
    Ok(text)
}
