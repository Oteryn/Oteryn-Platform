use super::super::game_wire::{decimal, id};
use super::super::{Authority, AuthorityConfig, Error, PINNED_CONTRACT_SHA256, RecoveryFence};
use ed25519_dalek::VerifyingKey;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{net::SocketAddr, path::PathBuf};
use uuid::Uuid;

pub const ENABLED: &str = "OTERYN_BAZAAR_ENABLED";

pub(super) fn qualification_enabled(flag: Option<&str>, environment: Option<&str>) -> bool {
    flag == Some("true") && matches!(environment, Some("testing" | "preprod"))
}

const DEFAULT_LISTING_DEPOSIT_TC: i64 = 50;
const DEFAULT_FREE_FIRST_LISTING: bool = true;
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Fence {
    pub projection_epoch: u64,
    pub recovery_generation: u64,
    pub incarnation: Uuid,
    pub character_history_complete_since: Option<u64>,
}
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SnapshotKey {
    kid: String,
    public_key_hex: String,
}
#[derive(Debug, Clone)]
pub struct Config {
    pub authority: Authority,
    pub fence: Fence,
    pub fence_file: PathBuf,
    pub keys_file: PathBuf,
    keys_hash: [u8; 32],
    pub bind: SocketAddr,
    pub base_url: String,
    pub certificate: PathBuf,
    pub private_key: PathBuf,
    pub client_ca: PathBuf,
    pub bazaar_spki: [u8; 32],
    pub receipt_spki: [u8; 32],
    pub escrow_account: Option<Uuid>,
    pub public_origin: String,
    pub cooldown_seconds: u64,
    pub financial_retention_days: u64,
    /// Zero disables the character listing deposit.
    pub listing_deposit_tc: i64,
    pub free_first_listing: bool,
    pub tibia_funding: bool,
    pub coin_maturity: bool,
    pub payment_window_hours: u32,
}
fn env(key: &str) -> Result<String, Error> {
    std::env::var(key)
        .ok()
        .filter(|v| !v.is_empty())
        .ok_or(Error::Unavailable)
}
pub(super) fn hex(raw: &str) -> Result<[u8; 32], Error> {
    if raw.len() != 64
        || !raw
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return Err(Error::Invalid);
    }
    let mut result = [0; 32];
    for (i, byte) in result.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&raw[i * 2..i * 2 + 2], 16).map_err(|_| Error::Invalid)?;
    }
    Ok(result)
}
impl super::Runtime {
    /// Attach the existing Bazaar handlers to a TLS adapter that supplies a
    /// verified SPKI identity. The audit marker remains private to this crate.
    pub fn shared_private_router(&self) -> Result<axum::Router, Error> {
        use axum::{
            extract::Request,
            http::StatusCode,
            middleware::{self, Next},
        };
        use oteryn_internal_api::guard::{self, Binding, Identity, IdentityMap, VerifiedClient};
        let identities = IdentityMap::new(vec![Binding {
            identity: Identity::spki_sha256(self.config.bazaar_spki),
            group: super::super::authority_http::BAZAAR_GROUP.into(),
        }])
        .map_err(|_| Error::Invalid)?;
        let config = self.config.clone();
        Ok(self.private_router()?.layer(middleware::from_fn(
            move |mut request: Request, next: Next| {
                let config = config.clone();
                let audit_peer =
                    request
                        .extensions()
                        .get::<VerifiedClient>()
                        .is_some_and(|client| {
                            identities
                                .peer_in_group(client, super::super::authority_http::BAZAAR_GROUP)
                        });
                async move {
                    if config.current().is_err() {
                        return guard::failure(StatusCode::SERVICE_UNAVAILABLE);
                    }
                    if audit_peer {
                        request.extensions_mut().insert(super::transport::AuditPeer);
                    }
                    next.run(request).await
                }
            },
        )))
    }
}

impl Config {
    pub fn from_env() -> Result<Option<Self>, Error> {
        if !qualification_enabled(
            std::env::var(ENABLED).ok().as_deref(),
            std::env::var("OTERYN_ENV").ok().as_deref(),
        ) {
            return Ok(None);
        }
        let fence_file = PathBuf::from(env("OTERYN_BAZAAR_FENCE_FILE")?);
        let fence: Fence =
            serde_json::from_slice(&std::fs::read(&fence_file).map_err(|_| Error::Unavailable)?)
                .map_err(|_| Error::Invalid)?;
        id(&fence.incarnation.to_string())?;
        if fence.projection_epoch == 0 || fence.recovery_generation == 0 {
            return Err(Error::Unavailable);
        }
        let keys_file = PathBuf::from(env("OTERYN_BAZAAR_SNAPSHOT_KEYS_FILE")?);
        let keys_bytes = std::fs::read(&keys_file).map_err(|_| Error::Unavailable)?;
        let keys: Vec<SnapshotKey> =
            serde_json::from_slice(&keys_bytes).map_err(|_| Error::Invalid)?;
        let snapshot_keys = keys
            .into_iter()
            .map(|key| {
                Ok((
                    key.kid,
                    VerifyingKey::from_bytes(&hex(&key.public_key_hex)?)
                        .map_err(|_| Error::Invalid)?,
                ))
            })
            .collect::<Result<Vec<_>, Error>>()?;
        let mut authority = Authority {
            config: AuthorityConfig {
                enabled: true,
                contract_sha256: Some(PINNED_CONTRACT_SHA256),
                v2_receipts_accepted: true,
                eligibility_and_escrow_accepted: true,
                inbox_and_item_classes_accepted: true,
                gold_fee_and_headroom_accepted: true,
                common_recovery_scope_qualified: true,
                signing_and_retention_accepted: true,
                escrow_account_id: None,
                character_cooldown_seconds: None,
                character_history_complete_since: fence.character_history_complete_since,
                receipt_authority: env("OTERYN_BAZAAR_RECEIPT_AUTHORITY")?,
                projection_authority: env("OTERYN_BAZAAR_SOURCE_AUTHORITY")?,
                snapshot_keys,
                worlds: Vec::new(),
            },
            fence: RecoveryFence {
                projection_epoch: fence.projection_epoch,
                recovery_generation: fence.recovery_generation,
            },
        };
        authority.enabled()?;
        let bind = std::env::var("OTERYN_BAZAAR_INTERNAL_BIND")
            .unwrap_or_else(|_| "127.0.0.1:0".into())
            .parse::<SocketAddr>()
            .map_err(|_| Error::Invalid)?;
        let base_url = env("OTERYN_BAZAAR_INTERNAL_BASE_URL")?;
        let uri: axum::http::Uri = base_url.parse().map_err(|_| Error::Invalid)?;
        if uri.scheme_str() != Some("https")
            || uri.authority().is_none_or(|a| a.as_str().contains('@'))
            || uri.path() != "/"
            || uri.query().is_some()
        {
            return Err(Error::Invalid);
        }
        let escrow_account = std::env::var("OTERYN_BAZAAR_ESCROW_ACCOUNT_ID")
            .ok()
            .map(|v| id(&v))
            .transpose()?;
        authority.config.escrow_account_id = escrow_account;
        authority.config.character_cooldown_seconds = Some(
            std::env::var("OTERYN_BAZAAR_COOLDOWN_SECONDS")
                .map_or(Ok(30 * 86400), |v| decimal(&v, false, u64::MAX))?,
        );
        let mut worlds = env("OTERYN_BAZAAR_WORLD_IDS")?
            .split(',')
            .map(id)
            .collect::<Result<Vec<_>, _>>()?;
        worlds.sort();
        worlds.dedup();
        if worlds.is_empty() || worlds.len() > 32 {
            return Err(Error::Unavailable);
        }
        authority.config.worlds = worlds;
        let bazaar_spki = hex(&env("OTERYN_BAZAAR_CLIENT_SPKI_SHA256")?)?;
        let receipt_spki = hex(&env("OTERYN_BAZAAR_RECEIPT_CLIENT_SPKI_SHA256")?)?;
        if bazaar_spki == receipt_spki {
            return Err(Error::Denied);
        }
        Ok(Some(Self {
            authority,
            fence,
            fence_file,
            keys_file,
            keys_hash: Sha256::digest(keys_bytes).into(),
            bind,
            base_url,
            // These files are only used by the standalone listener API.
            certificate: std::env::var_os("OTERYN_BAZAAR_TLS_CERT_FILE")
                .unwrap_or_default()
                .into(),
            private_key: std::env::var_os("OTERYN_BAZAAR_TLS_KEY_FILE")
                .unwrap_or_default()
                .into(),
            client_ca: std::env::var_os("OTERYN_BAZAAR_CLIENT_CA_FILE")
                .unwrap_or_default()
                .into(),
            bazaar_spki,
            receipt_spki,
            escrow_account,
            public_origin: env("OTERYN_PUBLIC_ORIGIN")?,
            cooldown_seconds: std::env::var("OTERYN_BAZAAR_COOLDOWN_SECONDS")
                .map_or(Ok(30 * 86400), |v| decimal(&v, false, u64::MAX))?,
            listing_deposit_tc: std::env::var("OTERYN_BAZAAR_LISTING_DEPOSIT_TC")
                .map_or(Ok(DEFAULT_LISTING_DEPOSIT_TC), |v| {
                    decimal(&v, true, oteryn_wallet::MAX_BALANCE as u64).map(|n| n as i64)
                })?,
            free_first_listing: std::env::var("OTERYN_BAZAAR_FREE_FIRST_LISTING")
                .map_or(Ok(DEFAULT_FREE_FIRST_LISTING), |v| {
                    v.parse().map_err(|_| Error::Invalid)
                })?,
            tibia_funding: std::env::var("OTERYN_BAZAAR_TIBIA_FUNDING").as_deref() == Ok("true"),
            coin_maturity: oteryn_wallet::coin_maturity_enabled(),
            payment_window_hours: std::env::var("OTERYN_BAZAAR_PAYMENT_WINDOW_HOURS")
                .map_or(Ok(72), |v| {
                    decimal(&v, false, u32::MAX.into()).map(|n| n as u32)
                })?,
            financial_retention_days: std::env::var("OTERYN_BAZAAR_FINANCIAL_RETENTION_DAYS")
                .map_or(Ok(3650), |v| decimal(&v, false, 36500))?,
        }))
    }
    /// A trust/fence file change suspends this incarnation until a fresh process
    /// reconciles it. File contents never come from HTTP or a restored database.
    pub fn current(&self) -> Result<(), Error> {
        let fence: Fence = serde_json::from_slice(
            &std::fs::read(&self.fence_file).map_err(|_| Error::Unavailable)?,
        )
        .map_err(|_| Error::Invalid)?;
        let keys = std::fs::read(&self.keys_file).map_err(|_| Error::Unavailable)?;
        if fence != self.fence || <[u8; 32]>::from(Sha256::digest(keys)) != self.keys_hash {
            return Err(Error::Unavailable);
        }
        Ok(())
    }
}

#[cfg(test)]
#[test]
fn rollout_requires_opt_in_and_qualification_environment() {
    for environment in ["testing", "preprod"] {
        assert!(qualification_enabled(Some("true"), Some(environment)));
        for flag in [None, Some("false"), Some("TRUE")] {
            assert!(!qualification_enabled(flag, Some(environment)));
        }
    }
    for environment in [None, Some("local"), Some("production"), Some("unknown")] {
        assert!(!qualification_enabled(Some("true"), environment));
    }
}

#[cfg(test)]
impl Config {
    pub(crate) fn fixture(authority: Authority, directory: &std::path::Path) -> Self {
        let fence = Fence {
            projection_epoch: 3,
            recovery_generation: 3,
            incarnation: Uuid::now_v7(),
            character_history_complete_since: None,
        };
        let fence_file = directory.join("fence.json");
        let keys_file = directory.join("keys.json");
        let fence_bytes = serde_json::to_vec(&serde_json::json!({
            "projection_epoch":3,"recovery_generation":3,"incarnation":fence.incarnation,
            "character_history_complete_since":null
        }))
        .unwrap_or_default();
        assert!(std::fs::write(&fence_file, fence_bytes).is_ok());
        let public_keys = authority
            .config
            .snapshot_keys
            .iter()
            .map(|(kid, key)| {
                let public_key_hex = key
                    .as_bytes()
                    .iter()
                    .map(|byte| format!("{byte:02x}"))
                    .collect::<String>();
                serde_json::json!({"kid":kid,"public_key_hex":public_key_hex})
            })
            .collect::<Vec<_>>();
        let keys_bytes = serde_json::to_vec(&public_keys).unwrap_or_default();
        assert!(std::fs::write(&keys_file, &keys_bytes).is_ok());
        Self {
            authority,
            fence,
            fence_file,
            keys_file,
            keys_hash: Sha256::digest(&keys_bytes).into(),
            bind: ([127, 0, 0, 1], 0).into(),
            base_url: "https://game.invalid".into(),
            certificate: directory.join("cert"),
            private_key: directory.join("key"),
            client_ca: directory.join("ca"),
            bazaar_spki: [1; 32],
            receipt_spki: [2; 32],
            escrow_account: None,
            public_origin: "https://portal.test".into(),
            cooldown_seconds: 86400,
            financial_retention_days: 3650,
            listing_deposit_tc: DEFAULT_LISTING_DEPOSIT_TC,
            free_first_listing: DEFAULT_FREE_FIRST_LISTING,
            tibia_funding: false,
            coin_maturity: false,
            payment_window_hours: 72,
        }
    }
}
