use super::Error;
use oteryn_internal_api::canonical::{self, Value};
use sha2::{Digest, Sha256};
use sqlx::{Row, postgres::PgRow};
use subtle::ConstantTimeEq;
use uuid::Uuid;

const FIELDS: &[&str] = &[
    "contract_version",
    "variant",
    "issuer_authority",
    "issuer_decision_id",
    "source_revision",
    "operation_id",
    "operation",
    "account_id",
    "target_world_id",
    "requested_name",
    "requested_sex",
    "requested_vocation",
    "interpretation_context",
    "issued_at_source",
    "expires_at_source",
    "audience",
];
/// v5 is v4 without `requested_vocation`; absence is its only spelling.
fn fields(version: u64) -> Result<Vec<&'static str>, Error> {
    match version {
        4 => Ok(FIELDS.to_vec()),
        5 => Ok(FIELDS
            .iter()
            .copied()
            .filter(|field| *field != "requested_vocation")
            .collect()),
        _ => Err(Error::Unavailable),
    }
}
/// Versions 1-3 are retired: their stored intents are not current.
pub(super) fn version(value: &Value) -> Result<u64, Error> {
    match value.get("contract_version") {
        Some(Value::Unsigned(version @ (4 | 5))) => Ok(*version),
        _ => Err(Error::Unavailable),
    }
}
const CONTEXT: &[&str] = &[
    "profile_revision",
    "ruleset_revision",
    "content_revision",
    "starter_template_revision",
];

fn keys(value: &Value, fields: &[&str]) -> Result<(), Error> {
    match value {
        Value::Object(members)
            if members.len() == fields.len()
                && members.iter().all(|(k, _)| fields.contains(&k.as_str())) =>
        {
            Ok(())
        }
        _ => Err(Error::Unavailable),
    }
}
pub(super) fn string<'a>(value: &'a Value, key: &str) -> Result<&'a str, Error> {
    match value.get(key) {
        Some(Value::String(s)) => Ok(s),
        _ => Err(Error::Unavailable),
    }
}
pub(super) fn uuid(raw: &str) -> Result<Uuid, Error> {
    let value = Uuid::parse_str(raw).map_err(|_| Error::Unavailable)?;
    if value.to_string() != raw
        || !(1..=8).contains(&value.get_version_num())
        || value.get_variant() != uuid::Variant::RFC4122
    {
        return Err(Error::Unavailable);
    }
    Ok(value)
}
pub(super) fn operation_id(raw: &str) -> Result<Uuid, Error> {
    let id = uuid(raw)?;
    if id.get_version_num() != 7 {
        return Err(Error::Unavailable);
    }
    Ok(id)
}
pub(super) fn decimal(raw: &str, min: i64) -> Result<i64, Error> {
    let value = raw.parse::<i64>().map_err(|_| Error::Unavailable)?;
    if value < min || value.to_string() != raw {
        return Err(Error::Unavailable);
    }
    Ok(value)
}
/// Game naming policy revision 1: 2..29 ASCII letters in single-spaced words.
pub(super) fn name(value: &str) -> bool {
    (2..=29).contains(&value.len())
        && value
            .split(' ')
            .all(|word| !word.is_empty() && word.bytes().all(|b| b.is_ascii_alphabetic()))
}
/// Interpretation revision: 1-128 bytes of `[A-Za-z0-9][A-Za-z0-9._:-]*`.
pub(super) fn revision(value: &str) -> bool {
    value.len() <= 128
        && value
            .as_bytes()
            .first()
            .is_some_and(|b| b.is_ascii_alphanumeric())
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._:-".contains(&b))
}
/// The requested intent version and operation id.
pub(super) fn request(value: &Value) -> Result<(u64, &str), Error> {
    let parse = || -> Result<(u64, &str), Error> {
        keys(value, &["contract_version", "operation_id"])?;
        let version = version(value)?;
        let operation = string(value, "operation_id")?;
        operation_id(operation)?;
        Ok((version, operation))
    };
    parse().map_err(|_| Error::BadInput)
}
/// The five Game vocations, case-sensitive (contract v4); no numeric form, no `None`.
pub(super) const VOCATIONS: [&str; 5] = ["Knight", "Paladin", "Sorcerer", "Druid", "Monk"];
pub(super) fn vocation(value: &str) -> bool {
    VOCATIONS.contains(&value)
}
/// Verifies a stored intent against its row: digest, the intent itself, then the
/// binding columns, which must equal the hashed JSON exactly.
pub(super) fn stored(row: &PgRow, raw: &[u8]) -> Result<Value, Error> {
    let digest = hex::encode(Sha256::digest(raw));
    let stored: String = row.try_get("intent_sha256")?;
    if !bool::from(digest.as_bytes().ct_eq(stored.as_bytes())) {
        return Err(Error::Unavailable);
    }
    let value = intent(raw)?;
    for key in [
        "operation_id",
        "issuer_decision_id",
        "account_id",
        "target_world_id",
        "requested_name",
        "requested_sex",
        "source_revision",
        "issued_at_source",
        "expires_at_source",
    ] {
        if row.try_get::<String, _>(key)? != string(&value, key)? {
            return Err(Error::Unavailable);
        }
    }
    let vocation = match version(&value)? {
        5 => None,
        _ => Some(string(&value, "requested_vocation")?),
    };
    if row
        .try_get::<Option<String>, _>("requested_vocation")?
        .as_deref()
        != vocation
    {
        return Err(Error::Unavailable);
    }
    let context = value
        .get("interpretation_context")
        .ok_or(Error::Unavailable)?;
    for key in CONTEXT {
        if row.try_get::<String, _>(*key)? != string(context, key)? {
            return Err(Error::Unavailable);
        }
    }
    Ok(value)
}
/// Verifies one current intent body without storage: exact members, constants,
/// field syntax, expiry bounds and the canonical compact encoding.
pub(super) fn intent(raw: &[u8]) -> Result<Value, Error> {
    let value = canonical::decode(raw, 4096, 3).map_err(|_| Error::Unavailable)?;
    let version = version(&value)?;
    keys(&value, &fields(version)?)?;
    for (key, expected) in [
        ("variant", "OPERATOR_CONTROL_PLANE_BOOTSTRAP"),
        ("issuer_authority", "OTERYN_PLATFORM_CHARACTER_AUTHORITY"),
        ("operation", "INITIAL_CHARACTER_BOOTSTRAP"),
        ("audience", "OTERYN_GAME_CHARACTER_AUTHORITY"),
    ] {
        if string(&value, key)? != expected {
            return Err(Error::Unavailable);
        }
    }
    operation_id(string(&value, "operation_id")?)?;
    for key in ["issuer_decision_id", "target_world_id"] {
        uuid(string(&value, key)?)?;
    }
    crate::lcfa::AccountId::parse(string(&value, "account_id")?).map_err(|_| Error::Unavailable)?;
    if !name(string(&value, "requested_name")?) {
        return Err(Error::Unavailable);
    }
    if !matches!(string(&value, "requested_sex")?, "Female" | "Male") {
        return Err(Error::Unavailable);
    }
    if version == 4 && !vocation(string(&value, "requested_vocation")?) {
        return Err(Error::Unavailable);
    }
    let context = value
        .get("interpretation_context")
        .ok_or(Error::Unavailable)?;
    keys(context, CONTEXT)?;
    for key in CONTEXT {
        if !revision(string(context, key)?) {
            return Err(Error::Unavailable);
        }
    }
    decimal(string(&value, "source_revision")?, 1)?;
    let issued = decimal(string(&value, "issued_at_source")?, 0)?;
    let expires = decimal(string(&value, "expires_at_source")?, 0)?;
    if expires <= issued || expires - issued > 300 {
        return Err(Error::Unavailable);
    }
    // Issuance uses compact ordered JSON; never silently repair corrupt storage.
    if canonical::encode(&value).map_err(|_| Error::Unavailable)? != raw {
        return Err(Error::Unavailable);
    }
    Ok(value)
}
