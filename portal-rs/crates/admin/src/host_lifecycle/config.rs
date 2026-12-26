//! All settings are required together and the facility is off by default. It
//! exists only in testing and pre-production; anything else refuses.
use super::wire;
use crate::control::signer::Validity;
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use ed25519_dalek::{SigningKey, VerifyingKey};
use oteryn_internal_api::{guard::Identity, identity_config};
use std::{io::Read, path::Path, sync::Arc};

pub const ENABLED: &str = "OTERYN_ADMIN_HOST_LIFECYCLE_ENABLED";
/// Also allows `stop` and `restart`; off unless exactly `true`.
pub const TRANSITIONS_ENABLED: &str = "OTERYN_ADMIN_HOST_LIFECYCLE_TRANSITIONS_ENABLED";
pub const HOST_ID: &str = "OTERYN_ADMIN_HOST_LIFECYCLE_HOST_ID";
pub const NODE_ID: &str = "OTERYN_ADMIN_HOST_LIFECYCLE_NODE_ID";
pub const RELAY_SAN: &str = "OTERYN_ADMIN_HOST_LIFECYCLE_RELAY_SAN";
pub const OPS_KEY_FILE: &str = "OTERYN_ADMIN_HOST_LIFECYCLE_OPS_KEY_FILE";
pub const OPS_KEY_ID: &str = "OTERYN_ADMIN_HOST_LIFECYCLE_OPS_KEY_ID";
pub const OPS_KEY_NOT_BEFORE: &str = "OTERYN_ADMIN_HOST_LIFECYCLE_OPS_KEY_NOT_BEFORE";
pub const OPS_KEY_NOT_AFTER: &str = "OTERYN_ADMIN_HOST_LIFECYCLE_OPS_KEY_NOT_AFTER";
pub const RECEIPT_PUBLIC_KEY: &str = "OTERYN_ADMIN_HOST_LIFECYCLE_RECEIPT_PUBLIC_KEY";
pub const RECEIPT_KEY_ID: &str = "OTERYN_ADMIN_HOST_LIFECYCLE_RECEIPT_KEY_ID";
pub const RECEIPT_KEY_NOT_BEFORE: &str = "OTERYN_ADMIN_HOST_LIFECYCLE_RECEIPT_KEY_NOT_BEFORE";
pub const RECEIPT_KEY_NOT_AFTER: &str = "OTERYN_ADMIN_HOST_LIFECYCLE_RECEIPT_KEY_NOT_AFTER";

const ADMIN_AGENTS: &str = "PORTAL_ADMIN_CONTROL_AGENTS_JSON";
const ADMIN_SIGNER_KEY_FILE: &str = "PORTAL_ADMIN_CONTROL_SIGNER_KEY_FILE";

/// Validated settings. The ops key is used for host commands only.
pub struct Settings {
    pub transitions: bool,
    pub host_id: String,
    pub node_id: String,
    pub relay: Identity,
    pub ops_key: SigningKey,
    pub ops_key_id: String,
    pub ops_validity: Validity,
    pub receipt_key: VerifyingKey,
    pub receipt_key_id: String,
    pub receipt_validity: Validity,
}
impl std::fmt::Debug for Settings {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Settings")
            .field("transitions", &self.transitions)
            .field("host_id", &self.host_id)
            .field("node_id", &self.node_id)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Clone)]
pub enum Config {
    /// No route exists.
    Disabled,
    /// Routes exist and answer unavailable: wrong environment or bad settings.
    Refused,
    Ready(Arc<Settings>),
}

impl Config {
    pub fn from_lookup(lookup: &dyn Fn(&str) -> Option<String>) -> Self {
        if lookup(ENABLED).as_deref() != Some("true") {
            return Self::Disabled;
        }
        if !oteryn_core::restricted_environment(lookup) {
            return Self::refused("environment");
        }
        match Settings::from_lookup(lookup) {
            Ok(settings) => Self::Ready(Arc::new(settings)),
            Err(category) => Self::refused(category),
        }
    }

    /// `category` names the group of settings at fault, never a value.
    fn refused(category: &'static str) -> Self {
        tracing::warn!(category, "host lifecycle refused because of its settings");
        Self::Refused
    }

    pub fn ready(&self) -> Option<&Settings> {
        match self {
            Self::Ready(settings) => Some(settings),
            _ => None,
        }
    }
}

impl Settings {
    fn from_lookup(lookup: &dyn Fn(&str) -> Option<String>) -> Result<Self, &'static str> {
        let id = |key: &str, category: &'static str| {
            lookup(key)
                .filter(|value| wire::valid_id(value))
                .ok_or(category)
        };
        let validity =
            |from: &str, until: &str, category: &'static str| -> Result<Validity, &'static str> {
                let time = |key: &str| -> Option<i64> { lookup(key)?.parse().ok() };
                let validity = Validity {
                    not_before: time(from).ok_or(category)?,
                    not_after: time(until).ok_or(category)?,
                };
                (validity.not_before < validity.not_after)
                    .then_some(validity)
                    .ok_or(category)
            };
        let relay = lookup(RELAY_SAN)
            .and_then(|san| Identity::dns_san(&san).ok())
            .ok_or("relay_identity")?;
        if shared_identity(lookup, &relay) {
            return Err("relay_identity_shared");
        }
        let path = lookup(OPS_KEY_FILE).ok_or("ops_key")?;
        let ops_key = load_seed(OPS_KEY_FILE, &path).ok_or("ops_key")?;
        let ops_key_id = id(OPS_KEY_ID, "ops_key_id")?;
        // Purpose separation from the admin-control request signer.
        if ops_key_id.starts_with("platform-admin-signer") {
            return Err("ops_key_purpose");
        }
        if let Some(admin) = lookup(ADMIN_SIGNER_KEY_FILE)
            && (admin == path
                || load_seed(ADMIN_SIGNER_KEY_FILE, &admin)
                    .ok_or("ops_key_purpose")?
                    .verifying_key()
                    == ops_key.verifying_key())
        {
            return Err("ops_key_purpose");
        }
        let receipt_key = lookup(RECEIPT_PUBLIC_KEY)
            .and_then(|value| URL_SAFE_NO_PAD.decode(value).ok())
            .and_then(|bytes| <[u8; 32]>::try_from(bytes).ok())
            .and_then(|bytes| VerifyingKey::from_bytes(&bytes).ok())
            .filter(|key| !key.is_weak() && *key != ops_key.verifying_key())
            .ok_or("receipt_key")?;
        Ok(Self {
            transitions: lookup(TRANSITIONS_ENABLED).as_deref() == Some("true"),
            host_id: id(HOST_ID, "host_id")?,
            node_id: id(NODE_ID, "node_id")?,
            relay,
            ops_key,
            ops_key_id,
            ops_validity: validity(OPS_KEY_NOT_BEFORE, OPS_KEY_NOT_AFTER, "ops_key_validity")?,
            receipt_key,
            receipt_key_id: id(RECEIPT_KEY_ID, "receipt_key_id")?,
            receipt_validity: validity(
                RECEIPT_KEY_NOT_BEFORE,
                RECEIPT_KEY_NOT_AFTER,
                "receipt_key_validity",
            )?,
        })
    }
}

/// Whether another purpose on the internal listener names the relay's identity.
fn shared_identity(lookup: &dyn Fn(&str) -> Option<String>, relay: &Identity) -> bool {
    let same = |san: &str| Identity::san(san).is_ok_and(|other| other == *relay);
    let locator_enabled = identity_config::locator_enabled(lookup);
    let other_setting = identity_config::keys()
        .filter(|key| *key != RELAY_SAN)
        .any(|key| {
            let Some((shape, raw)) = identity_config::shape(key, locator_enabled).zip(lookup(key))
            else {
                return false;
            };
            match shape {
                identity_config::Shape::Single => same(&raw),
                identity_config::Shape::Map => {
                    serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(&raw)
                        .is_ok_and(|members| members.keys().any(|san| same(san)))
                }
            }
        });
    other_setting
        || lookup(ADMIN_AGENTS)
            .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok())
            .is_some_and(|agents| {
                agents.as_array().is_some_and(|agents| {
                    agents
                        .iter()
                        .any(|agent| agent["identity"]["san"].as_str().is_some_and(same))
                })
            })
}

/// A raw 32-byte Ed25519 seed in an owner-only file.
fn load_seed(variable: &'static str, path: &str) -> Option<SigningKey> {
    let file = oteryn_core::secret_file::open(variable, Path::new(path)).ok()?;
    let mut bytes = zeroize::Zeroizing::new(Vec::with_capacity(33));
    file.take(33).read_to_end(&mut bytes).ok()?;
    let seed = zeroize::Zeroizing::new(<[u8; 32]>::try_from(bytes.as_slice()).ok()?);
    Some(SigningKey::from_bytes(&seed))
}
