//! All settings are required together and the facility is off by default. It
//! exists only in testing and pre-production; anything else refuses.
use super::wire;
use crate::control::signer::Validity;
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use ed25519_dalek::{SigningKey, VerifyingKey};
use oteryn_internal_api::guard::Identity;
use std::{io::Read, path::Path, sync::Arc};

pub const ENABLED: &str = "OTERYN_ADMIN_HOST_LIFECYCLE_ENABLED";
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

const ADMIN_SIGNER_KEY_FILE: &str = "PORTAL_ADMIN_CONTROL_SIGNER_KEY_FILE";

/// Validated settings. The ops key is used for host commands only.
pub struct Settings {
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
            return Self::Refused;
        }
        match Settings::from_lookup(lookup) {
            Some(settings) => Self::Ready(Arc::new(settings)),
            None => Self::Refused,
        }
    }

    pub fn ready(&self) -> Option<&Settings> {
        match self {
            Self::Ready(settings) => Some(settings),
            _ => None,
        }
    }
}

impl Settings {
    fn from_lookup(lookup: &dyn Fn(&str) -> Option<String>) -> Option<Self> {
        let id = |key: &str| lookup(key).filter(|value| wire::valid_id(value));
        let validity = |from: &str, until: &str| -> Option<Validity> {
            let validity = Validity {
                not_before: lookup(from)?.parse().ok()?,
                not_after: lookup(until)?.parse().ok()?,
            };
            (validity.not_before < validity.not_after).then_some(validity)
        };
        let relay = Identity::dns_san(&lookup(RELAY_SAN)?).ok()?;
        let path = lookup(OPS_KEY_FILE)?;
        let ops_key = load_seed(OPS_KEY_FILE, &path)?;
        let ops_key_id = id(OPS_KEY_ID)?;
        // Purpose separation from the admin-control request signer.
        if ops_key_id.starts_with("platform-admin-signer") {
            return None;
        }
        if let Some(admin) = lookup(ADMIN_SIGNER_KEY_FILE)
            && (admin == path
                || load_seed(ADMIN_SIGNER_KEY_FILE, &admin)?.verifying_key()
                    == ops_key.verifying_key())
        {
            return None;
        }
        let receipt_bytes: [u8; 32] = URL_SAFE_NO_PAD
            .decode(lookup(RECEIPT_PUBLIC_KEY)?)
            .ok()?
            .try_into()
            .ok()?;
        let receipt_key = VerifyingKey::from_bytes(&receipt_bytes).ok()?;
        if receipt_key.is_weak() || receipt_key == ops_key.verifying_key() {
            return None;
        }
        Some(Self {
            host_id: id(HOST_ID)?,
            node_id: id(NODE_ID)?,
            relay,
            ops_key,
            ops_key_id,
            ops_validity: validity(OPS_KEY_NOT_BEFORE, OPS_KEY_NOT_AFTER)?,
            receipt_key,
            receipt_key_id: id(RECEIPT_KEY_ID)?,
            receipt_validity: validity(RECEIPT_KEY_NOT_BEFORE, RECEIPT_KEY_NOT_AFTER)?,
        })
    }
}

/// A raw 32-byte Ed25519 seed in an owner-only file.
fn load_seed(variable: &'static str, path: &str) -> Option<SigningKey> {
    let file = oteryn_core::secret_file::open(variable, Path::new(path)).ok()?;
    let mut bytes = zeroize::Zeroizing::new(Vec::with_capacity(33));
    file.take(33).read_to_end(&mut bytes).ok()?;
    let seed = zeroize::Zeroizing::new(<[u8; 32]>::try_from(bytes.as_slice()).ok()?);
    Some(SigningKey::from_bytes(&seed))
}
