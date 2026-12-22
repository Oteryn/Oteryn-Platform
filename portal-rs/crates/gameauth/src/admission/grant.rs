//! FND-04 fresh-entry grant issuance (gateway login contract §7-§9, §17 mode
//! 34a): route selection over `game_channels` route records and fresh runtime
//! reports, the exact §8.1 header and §8.2 claims, and pure Ed25519 signing
//! through the §9 key custody. Testing and preproduction only, default off;
//! production issuance stays refused (U8).
use super::{AdmissionRequest, AuthorizedAccount, Endpoint, Error, Future};
use crate::keys::{self, KeyStorage, Keyring, LiveKeys, PublicTrustRegistry, TrustSnapshot};
use crate::runtime::{self, EvidenceState};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use oteryn_internal_api::canonical::{self, Value};
use sha2::{Digest, Sha256};
use sqlx::{PgConnection, PgPool, Row};
use std::{
    fmt,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use uuid::Uuid;

/// Default-off switch for grant issuance on top of `PORTAL_NATIVE_ADMISSIONS_ENABLED`.
pub const GRANTS_ENABLED: &str = "PORTAL_NATIVE_ADMISSION_GRANTS_ENABLED";
/// Grant TTL in seconds, 5..=30, default 20 (contract §8.2, U4).
pub const GRANT_TTL_SECONDS: &str = "PORTAL_NATIVE_ADMISSION_GRANT_TTL_SECONDS";
/// Encrypted key custody snapshot (`keys::EncryptedFileStorage`).
pub const KEY_CUSTODY_FILE: &str = "PORTAL_NATIVE_ADMISSION_KEY_CUSTODY_FILE";
/// 32-byte owner-only wrapping key of the custody snapshot.
pub const KEY_WRAPPING_FILE: &str = "PORTAL_NATIVE_ADMISSION_KEY_WRAPPING_KEY_FILE";
/// Platform clock uncertainty for key retirement, 0..=5, default 1.
pub const CLOCK_UNCERTAINTY_SECONDS: &str = "PORTAL_NATIVE_ADMISSION_CLOCK_UNCERTAINTY_SECONDS";
/// Fixed trust scope purpose shared with the native evidence producer (§9.1).
pub const KEY_PURPOSE: &str = "GAME_AUTH_NATIVE_EVIDENCE_FRESH_KEY_PURPOSE";
/// Encrypted custody of the §19.5 recovery key pair, a file distinct from the
/// fresh admission custody.
pub const RECOVERY_KEY_CUSTODY_FILE: &str = "PORTAL_NATIVE_RECOVERY_KEY_CUSTODY_FILE";
/// 32-byte owner-only wrapping key of the recovery custody snapshot.
pub const RECOVERY_KEY_WRAPPING_FILE: &str = "PORTAL_NATIVE_RECOVERY_KEY_WRAPPING_KEY_FILE";
/// Trust-registry witness directory shared with the native evidence producer.
pub const WITNESS_DIRECTORY: &str = "GAME_AUTH_NATIVE_EVIDENCE_HIGH_WATER_DIRECTORY";

pub const DEFAULT_TTL_SECONDS: u8 = 20;
const ALPN: &str = "oteryn-game/1";
const ISSUER: &str = keys::ISSUER;
const AUDIENCE: &str = "urn:oteryn:game:admission";
const PROFILE: &str = keys::PROFILE;
const TYPE: &str = "oteryn-admission+jwt";
/// §19.4 step 6: the recovery grant header type.
pub(super) const RECOVERY_TYPE: &str = "oteryn-recovery+jwt";
const PURPOSE: &str = "fresh_entry";
/// Query page size, never a limit on a World's candidate set.
const ROUTE_PAGE_SIZE: i64 = 64;
/// The §9.2 self-check result is cached for less than its 5 s bound.
const TRUST_REFRESH: Duration = Duration::from_secs(2);
/// How far past a needed expiry one custody write reserves. A key's retirement
/// waits this much longer at most (contract §9.3 step 5 sets the minimum).
const RESERVE_SECONDS: u64 = 60;
/// Renew in the background once less than this is left past a signed expiry: one
/// full grant life (§8.2), so a busy issuer keeps signing while the disk works.
const RENEW_BELOW_SECONDS: u64 = keys::MAX_GRANT_SECONDS;

/// Issuance policy. `signer` is composed by the binary only when the policy
/// permits issuance, so production never loads the private key.
#[derive(Debug, Clone)]
pub struct Issuance {
    pub enabled: bool,
    /// `OTERYN_ENV`.
    pub environment: String,
    pub ttl_seconds: u8,
    pub runtime: runtime::Settings,
    pub signer: Option<Arc<dyn GrantSigner>>,
}
impl Default for Issuance {
    fn default() -> Self {
        Self {
            enabled: false,
            environment: String::new(),
            ttl_seconds: DEFAULT_TTL_SECONDS,
            runtime: runtime::Settings::default(),
            signer: None,
        }
    }
}
impl Issuance {
    /// A malformed or out-of-range TTL disables issuance rather than defaulting.
    pub fn configured(lookup: impl Fn(&str) -> Option<String>) -> Self {
        Self {
            enabled: lookup(GRANTS_ENABLED).as_deref() == Some("true"),
            environment: lookup("OTERYN_ENV").unwrap_or_default(),
            ttl_seconds: lookup(GRANT_TTL_SECONDS).map_or(DEFAULT_TTL_SECONDS, |raw| {
                raw.parse::<u8>()
                    .ok()
                    .filter(|ttl| raw == ttl.to_string() && (5..=30).contains(ttl))
                    .unwrap_or(0)
            }),
            runtime: runtime::configured_settings(&lookup),
            signer: None,
        }
    }
    /// Contract §17 (N4P-3) allows issuance only in testing and preproduction.
    pub fn permitted(&self) -> bool {
        self.enabled
            && matches!(self.environment.as_str(), "testing" | "preprod")
            && (5..=30).contains(&self.ttl_seconds)
    }
    pub(super) fn signer(&self) -> Result<&dyn GrantSigner, Error> {
        match &self.signer {
            Some(signer) if self.permitted() => Ok(signer.as_ref()),
            _ => Err(Error::Unavailable),
        }
    }
}

/// The issuer's signing boundary. Implementations hold the private key; the
/// returned token is never persisted (contract §6.1).
pub trait GrantSigner: Send + Sync + fmt::Debug {
    /// Qualify the active signing key and durable custody without issuing a grant.
    fn release_ready(&self) -> Future<'_, ()> {
        Box::pin(async { Err(Error::Unavailable) })
    }
    /// Refresh the §9.2 trust self-check. Call before reading the issuer clock.
    fn prepare(&self) -> Future<'_, ()>;
    /// Refresh using the issuance transaction, without borrowing another pool slot.
    fn prepare_on<'a>(&'a self, _: &'a mut PgConnection) -> Future<'a, ()> {
        self.prepare()
    }
    /// Sign `base64url(header) "." base64url(payload)` with the current key and
    /// return the compact token.
    fn sign(&self, payload: &[u8], expires_at: u64, now: u64) -> Result<String, Error>;
    /// Async request boundary; storage-backed signers override this so that no
    /// custody I/O runs on the async worker.
    fn sign_async<'a>(
        &'a self,
        payload: &'a [u8],
        expires_at: u64,
        now: u64,
    ) -> Future<'a, String> {
        Box::pin(async move { self.sign(payload, expires_at, now) })
    }
    fn resign_async<'a>(&'a self, input: &'a str, expires_at: u64, now: u64) -> Future<'a, String> {
        Box::pin(async move { self.resign(input, expires_at, now) })
    }
    /// Re-sign a committed signing input with the key its header names (§6.2).
    /// Must not perform I/O: `resign_async` runs it on the async worker.
    fn resign(&self, input: &str, expires_at: u64, now: u64) -> Result<String, Error>;
}

/// Key custody (`keys::Keyring`) with the public trust registry as self-check.
pub struct KeyringSigner<S> {
    /// Every durable state change. Held during custody I/O, never for a signature.
    ring: Arc<Mutex<Keyring<S>>>,
    /// The last durable state of `ring`; signatures read it in parallel.
    live: LiveKeys,
    /// The header `typ` of the ring's scope (§8.1, §19.4 step 6).
    header_type: &'static str,
    registry: PublicTrustRegistry,
    trust: Mutex<Option<(Instant, TrustSnapshot)>>,
    refresh: tokio::sync::Mutex<()>,
    /// One custody write at a time. Callers that need one queue here and share it.
    storage_gate: Arc<tokio::sync::Semaphore>,
}
impl<S> fmt::Debug for KeyringSigner<S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("KeyringSigner([redacted])")
    }
}
impl<S: KeyStorage> KeyringSigner<S> {
    pub fn new(ring: Keyring<S>, registry: PublicTrustRegistry) -> Self {
        Self::typed(ring, registry, TYPE)
    }
    /// A signer for the §19.5 recovery scope: `ring` and `registry` must be
    /// opened in `keys::Scope::Recovery`, and headers carry `oteryn-recovery+jwt`.
    pub fn recovery(ring: Keyring<S>, registry: PublicTrustRegistry) -> Self {
        Self::typed(ring, registry, RECOVERY_TYPE)
    }
    fn typed(ring: Keyring<S>, registry: PublicTrustRegistry, header_type: &'static str) -> Self {
        Self {
            live: ring.live_keys(),
            ring: Arc::new(Mutex::new(ring)),
            header_type,
            registry,
            trust: Mutex::new(None),
            refresh: tokio::sync::Mutex::new(()),
            storage_gate: Arc::new(tokio::sync::Semaphore::new(1)),
        }
    }
    /// The cached §9.2 self-check, while it is inside its bound.
    fn trusted(&self, failure: Error) -> Result<TrustSnapshot, Error> {
        let trust = self.trust.lock().map_err(|_| failure)?;
        let (at, snapshot) = trust.as_ref().ok_or(failure)?;
        if at.elapsed() > TRUST_REFRESH * 2 {
            return Err(failure);
        }
        Ok(snapshot.clone())
    }
    /// Signs from the last durable state, without I/O and next to any other
    /// signature. `None` when the expiry must be reserved first. The flag tells
    /// that the reserved range runs out soon. `waited` is the time since the
    /// signer was called, when the call waited for a write in between.
    fn sign_live(
        &self,
        payload: &[u8],
        expires_at: u64,
        now: u64,
        waited: Option<Duration>,
    ) -> Result<Option<(String, bool)>, Error> {
        let refused = |error: keys::KeyError| signing_refusal(error, Error::Unavailable);
        let trust = self.trusted(Error::Unavailable)?;
        // Another request may have refreshed the trust during the wait. Its check
        // then follows that snapshot, by no more than the measured wait: both are whole
        // seconds, so one more second can lie between them.
        let checked_at = waited.map_or(now, |waited| {
            let latest = now.saturating_add(waited.as_secs()).saturating_add(1);
            now.max(trust.observed_at().min(latest))
        });
        self.live
            .with(|live| -> Result<Option<(String, bool)>, Error> {
                let kid = live.active_key_id().ok_or(Error::Unavailable)?;
                let input = signing_input(&typed_header(kid, self.header_type)?, payload)?;
                let Some(signed) = live
                    .sign(input.as_bytes(), expires_at, now, checked_at, &trust)
                    .map_err(refused)?
                else {
                    return Ok(None);
                };
                let low = !live
                    .covers(expires_at.saturating_add(RENEW_BELOW_SECONDS))
                    .map_err(refused)?;
                let token = format!("{input}.{}", URL_SAFE_NO_PAD.encode(signed.signature()));
                Ok(Some((token, low)))
            })
            .map_err(refused)?
    }
}
impl<S: KeyStorage + Send + 'static> KeyringSigner<S> {
    /// Waits until `expires_at` is durable. All callers waiting here share one
    /// write; a failed one refuses them all, because it poisons the keyring.
    async fn reserve(&self, expires_at: u64) -> Result<(), Error> {
        let permit = crate::blocking::serial(self.storage_gate.clone())
            .await
            .map_err(|_| Error::Unavailable)?;
        let refused = |error: keys::KeyError| signing_refusal(error, Error::Unavailable);
        let covered = self
            .live
            .with(|live| live.covers(expires_at))
            .map_err(refused)?
            .map_err(refused)?;
        if covered {
            return Ok(());
        }
        write_reservation(self.ring.clone(), permit, expires_at).await
    }
    /// Starts a write ahead of need. Nothing waits for it, and a write already in
    /// progress is enough. A failure poisons the keyring like any other write.
    fn renew(&self, expires_at: u64) {
        let Ok(permit) = self.storage_gate.clone().try_acquire_owned() else {
            return;
        };
        // The write that just released the gate may have moved the range already.
        let low = self
            .live
            .with(|live| live.covers(expires_at.saturating_add(RENEW_BELOW_SECONDS)));
        if matches!(low, Ok(Ok(false))) {
            tokio::spawn(write_reservation(self.ring.clone(), permit, expires_at));
        }
    }
}
/// The permit stays with the write when the request that started it is cancelled.
async fn write_reservation<S: KeyStorage + Send + 'static>(
    ring: Arc<Mutex<Keyring<S>>>,
    permit: tokio::sync::OwnedSemaphorePermit,
    expires_at: u64,
) -> Result<(), Error> {
    crate::blocking::run(move || {
        let _permit = permit;
        oteryn_db::burst::SIGN_WORK.work(|| {
            ring.lock()
                .map_err(|_| Error::Unavailable)?
                .reserve(expires_at.saturating_add(RESERVE_SECONDS))
                .map_err(|error| signing_refusal(error, Error::Unavailable))
        })
    })
    .await
    .map_err(|_| Error::Unavailable)?
}
impl<S: KeyStorage + Send + 'static> GrantSigner for KeyringSigner<S> {
    fn release_ready(&self) -> Future<'_, ()> {
        Box::pin(async move {
            let snapshot = self
                .registry
                .snapshot()
                .await
                .map_err(|error| signing_refusal(error, Error::Unavailable))?;
            let permit = crate::blocking::serial(self.storage_gate.clone())
                .await
                .map_err(|_| Error::Unavailable)?;
            let ring = self.ring.clone();
            crate::blocking::run(move || {
                let _permit = permit;
                ring.lock()
                    .map_err(|_| Error::Unavailable)?
                    .check_active(&snapshot)
                    .map_err(|error| signing_refusal(error, Error::Unavailable))
            })
            .await
            .map_err(|_| Error::Unavailable)?
        })
    }

    /// Signs on the async worker: two fixed-base Ed25519 multiplications take
    /// tens of microseconds, less than a trip through the blocking pool, and the
    /// bounded blocking slots stay free for file work.
    fn sign_async<'a>(
        &'a self,
        payload: &'a [u8],
        expires_at: u64,
        now: u64,
    ) -> Future<'a, String> {
        Box::pin(async move {
            let asked = Instant::now();
            let signed = match self.sign_live(payload, expires_at, now, None)? {
                Some(signed) => signed,
                None => {
                    self.reserve(expires_at).await?;
                    // Trust and key state are checked again after the wait.
                    self.sign_live(payload, expires_at, now, Some(asked.elapsed()))?
                        .ok_or(Error::Unavailable)?
                }
            };
            let (token, low) = signed;
            if low {
                self.renew(expires_at);
            }
            Ok(token)
        })
    }
    fn prepare(&self) -> Future<'_, ()> {
        Box::pin(async move {
            let _serial = self.refresh.lock().await;
            let current = self
                .trust
                .lock()
                .map_err(|_| Error::Unavailable)?
                .as_ref()
                .is_some_and(|(at, _)| at.elapsed() < TRUST_REFRESH);
            if !current {
                let snapshot = self
                    .registry
                    .snapshot()
                    .await
                    .map_err(|error| signing_refusal(error, Error::Unavailable))?;
                *self.trust.lock().map_err(|_| Error::Unavailable)? =
                    Some((Instant::now(), snapshot));
            }
            Ok(())
        })
    }
    fn prepare_on<'a>(&'a self, db: &'a mut PgConnection) -> Future<'a, ()> {
        Box::pin(async move {
            let _serial = self.refresh.lock().await;
            let current = self
                .trust
                .lock()
                .map_err(|_| Error::Unavailable)?
                .as_ref()
                .is_some_and(|(at, _)| at.elapsed() < TRUST_REFRESH);
            if !current {
                let snapshot = self
                    .registry
                    .snapshot_in(db)
                    .await
                    .map_err(|error| signing_refusal(error, Error::Unavailable))?;
                *self.trust.lock().map_err(|_| Error::Unavailable)? =
                    Some((Instant::now(), snapshot));
            }
            Ok(())
        })
    }
    /// Blocks on custody I/O when the expiry must be reserved first.
    fn sign(&self, payload: &[u8], expires_at: u64, now: u64) -> Result<String, Error> {
        let asked = Instant::now();
        if let Some((token, _)) = self.sign_live(payload, expires_at, now, None)? {
            return Ok(token);
        }
        self.ring
            .lock()
            .map_err(|_| Error::Unavailable)?
            .reserve(expires_at.saturating_add(RESERVE_SECONDS))
            .map_err(|error| signing_refusal(error, Error::Unavailable))?;
        self.sign_live(payload, expires_at, now, Some(asked.elapsed()))?
            .map(|(token, _)| token)
            .ok_or(Error::Unavailable)
    }
    fn resign(&self, input: &str, expires_at: u64, now: u64) -> Result<String, Error> {
        let refused = |error: keys::KeyError| signing_refusal(error, Error::ReconciliationRequired);
        let kid = typed_key_id(input, self.header_type).ok_or(Error::ReconciliationRequired)?;
        // The reserved `last_expiry` no longer tells which expiry was signed. The
        // signed bytes do: check their own `exp`, and never honour a longer one.
        // A stored attempt may expire earlier than its grant, never later.
        let exp = expiry(input)
            .filter(|exp| expires_at > now && expires_at <= *exp)
            .ok_or(keys::KeyError::InvalidState)
            .map_err(refused)?;
        let trust = self.trusted(Error::ReconciliationRequired)?;
        let signature = self
            .live
            .with(|live| live.resign(&kid, input.as_bytes(), exp, now, &trust))
            .map_err(refused)?
            .map_err(refused)?;
        Ok(format!("{input}.{}", URL_SAFE_NO_PAD.encode(signature)))
    }
}

fn signing_refusal(error: keys::KeyError, response: Error) -> Error {
    tracing::warn!(%error, "native admission signing refused");
    response
}

/// Opens existing custody (never provisions keys) only when `issuance` permits
/// issuance; `Ok(None)` otherwise. Errors carry no path or secret.
#[cfg(unix)]
pub fn configured_signer(
    pool: PgPool,
    issuance: &Issuance,
    lookup: impl Fn(&str) -> Option<String>,
) -> Result<Option<Arc<dyn GrantSigner>>, keys::KeyError> {
    if !issuance.permitted() {
        return Ok(None);
    }
    let clock = clock_uncertainty(&lookup)?;
    let settings = keys::Settings {
        enabled: true,
        key_purpose: lookup(KEY_PURPOSE).unwrap_or_default(),
        clock_uncertainty_seconds: clock,
    };
    let custody = lookup(KEY_CUSTODY_FILE).ok_or(keys::KeyError::BadInput)?;
    let wrapping = lookup(KEY_WRAPPING_FILE).ok_or(keys::KeyError::BadInput)?;
    let witness = lookup(WITNESS_DIRECTORY).ok_or(keys::KeyError::BadInput)?;
    let storage = keys::EncryptedFileStorage::from_named_key_file(
        std::path::PathBuf::from(custody),
        std::path::Path::new(&wrapping),
        KEY_CUSTODY_FILE,
        KEY_WRAPPING_FILE,
    )?;
    let ring = Keyring::open(settings.clone(), storage)?;
    let registry = PublicTrustRegistry::new(pool, settings, witness.into())?;
    Ok(Some(Arc::new(KeyringSigner::new(ring, registry))))
}
#[cfg(not(unix))]
pub fn configured_signer(
    _: PgPool,
    _: &Issuance,
    _: impl Fn(&str) -> Option<String>,
) -> Result<Option<Arc<dyn GrantSigner>>, keys::KeyError> {
    Ok(None)
}

/// §19.5: opens the existing recovery custody (never provisions keys) in the
/// recovery trust scope, only when `issuance` permits issuance; `Ok(None)`
/// otherwise. Its custody and wrapping files must differ from the fresh
/// admission ones. Errors carry no path or secret.
#[cfg(unix)]
pub fn configured_recovery_signer(
    pool: PgPool,
    issuance: &Issuance,
    lookup: impl Fn(&str) -> Option<String>,
) -> Result<Option<Arc<dyn GrantSigner>>, keys::KeyError> {
    if !issuance.permitted() {
        return Ok(None);
    }
    let settings = keys::Settings {
        enabled: true,
        key_purpose: keys::RECOVERY_KEY_PURPOSE.into(),
        clock_uncertainty_seconds: clock_uncertainty(&lookup)?,
    };
    let custody = lookup(RECOVERY_KEY_CUSTODY_FILE).ok_or(keys::KeyError::BadInput)?;
    let wrapping = lookup(RECOVERY_KEY_WRAPPING_FILE).ok_or(keys::KeyError::BadInput)?;
    let witness = lookup(WITNESS_DIRECTORY).ok_or(keys::KeyError::BadInput)?;
    if lookup(KEY_CUSTODY_FILE).as_deref() == Some(custody.as_str())
        || lookup(KEY_WRAPPING_FILE).as_deref() == Some(wrapping.as_str())
    {
        return Err(keys::KeyError::BadInput);
    }
    let storage = keys::EncryptedFileStorage::from_named_key_file(
        std::path::PathBuf::from(custody),
        std::path::Path::new(&wrapping),
        RECOVERY_KEY_CUSTODY_FILE,
        RECOVERY_KEY_WRAPPING_FILE,
    )?;
    let ring = Keyring::open_scoped(settings.clone(), keys::Scope::Recovery, storage)?;
    let registry =
        PublicTrustRegistry::new_scoped(pool, settings, keys::Scope::Recovery, witness.into())?;
    Ok(Some(Arc::new(KeyringSigner::recovery(ring, registry))))
}
#[cfg(not(unix))]
pub fn configured_recovery_signer(
    _: PgPool,
    _: &Issuance,
    _: impl Fn(&str) -> Option<String>,
) -> Result<Option<Arc<dyn GrantSigner>>, keys::KeyError> {
    Ok(None)
}
/// Platform clock uncertainty, 0..=5 seconds, default 1.
pub fn clock_uncertainty(lookup: impl Fn(&str) -> Option<String>) -> Result<u8, keys::KeyError> {
    match lookup(CLOCK_UNCERTAINTY_SECONDS) {
        None => Ok(1),
        Some(raw) => raw
            .parse::<u8>()
            .ok()
            .filter(|n| raw == n.to_string() && *n <= 5)
            .ok_or(keys::KeyError::BadInput),
    }
}

/// §8.1 header, exactly this member order and no whitespace.
pub fn header(kid: &str) -> Result<String, Error> {
    typed_header(kid, TYPE)
}
/// The §8.1 header shape with `typ` of the signing scope (§19.4 step 6).
fn typed_header(kid: &str, header_type: &str) -> Result<String, Error> {
    if !(1..=64).contains(&kid.len())
        || !kid
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
    {
        return Err(Error::Unavailable);
    }
    Ok(format!(
        r#"{{"alg":"Ed25519","kid":"{kid}","typ":"{header_type}"}}"#
    ))
}
fn signing_input(header: &str, payload: &[u8]) -> Result<String, Error> {
    if header.len() > 512 || payload.len() > 3072 {
        return Err(Error::Unavailable);
    }
    Ok(format!(
        "{}.{}",
        URL_SAFE_NO_PAD.encode(header),
        URL_SAFE_NO_PAD.encode(payload)
    ))
}
/// The `kid` of a stored signing input whose header is exactly §8.1.
pub(super) fn header_key_id(input: &str) -> Option<String> {
    typed_key_id(input, TYPE)
}
/// `header_key_id` for a header of type `header_type`.
pub(super) fn typed_key_id(input: &str, header_type: &str) -> Option<String> {
    let (encoded, _) = input.split_once('.')?;
    let raw = URL_SAFE_NO_PAD.decode(encoded).ok()?;
    let value = canonical::decode(&raw, 512, 2).ok()?;
    let Some(Value::String(kid)) = value.get("kid") else {
        return None;
    };
    (typed_header(kid, header_type).ok()?.as_bytes() == raw.as_slice()).then(|| kid.clone())
}
/// A claim of a stored signing input, for replay revalidation.
pub(super) fn claim(input: &str, name: &str) -> Option<String> {
    match claims(input)?.get(name) {
        Some(Value::String(value)) => Some(value.clone()),
        _ => None,
    }
}
/// The `exp` claim of a stored signing input.
fn expiry(input: &str) -> Option<u64> {
    match claims(input)?.get("exp") {
        Some(Value::Unsigned(value)) => Some(*value),
        _ => None,
    }
}
fn claims(input: &str) -> Option<Value> {
    let encoded = input.split('.').nth(1)?;
    let raw = URL_SAFE_NO_PAD.decode(encoded).ok()?;
    canonical::decode(&raw, 3072, 2).ok()
}

/// §7.3: `rt.<version>.<first 32 hex of SHA-256(JCS(route descriptor))>`.
pub fn route_revision(
    version: u64,
    world: Uuid,
    channel: Uuid,
    host: &str,
    port: u16,
    tls_server_name: &str,
) -> Result<String, Error> {
    // JCS of this all-ASCII descriptor: members sorted by name, no whitespace.
    let descriptor = Value::Object(vec![
        ("alpn".into(), Value::String(ALPN.into())),
        ("channel_id".into(), Value::String(channel.to_string())),
        ("host".into(), Value::String(host.into())),
        ("port".into(), Value::Unsigned(port.into())),
        ("protocol_major".into(), Value::Unsigned(1)),
        (
            "tls_server_name".into(),
            Value::String(tls_server_name.into()),
        ),
        ("transport_profile".into(), Value::Unsigned(1)),
        ("world_id".into(), Value::String(world.to_string())),
    ]);
    let bytes = canonical::encode(&descriptor).map_err(|_| Error::Unavailable)?;
    let digest: String = Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    Ok(format!("rt.{version}.{}", &digest[..32]))
}

/// The host and TLS server name a route record must carry to route anywhere
/// (§7.3): host is an IP literal or DNS name, server name a non-numeric DNS name.
pub fn route_names_valid(host: &str, tls_server_name: &str) -> bool {
    (host.parse::<std::net::IpAddr>().is_ok() || dns_name(host)) && server_name(tls_server_name)
}

fn dns_name(s: &str) -> bool {
    (1..=253).contains(&s.len())
        && s.split('.').all(|label| {
            let bytes = label.as_bytes();
            (1..=63).contains(&bytes.len())
                && bytes[0].is_ascii_alphanumeric()
                && bytes[bytes.len() - 1].is_ascii_alphanumeric()
                && bytes
                    .iter()
                    .all(|b| b.is_ascii_alphanumeric() || *b == b'-')
        })
}
fn server_name(s: &str) -> bool {
    dns_name(s)
        && !s
            .rsplit('.')
            .next()
            .is_some_and(|tld| tld.bytes().all(|b| b.is_ascii_digit()))
}

#[derive(Debug, Clone)]
pub(super) struct Route {
    pub channel: Uuid,
    pub endpoint: Endpoint,
    pub revision: String,
}
impl Endpoint {
    fn endpoint_key(&self) -> (String, u16) {
        let host = &self.host;
        let canonical = host
            .parse::<std::net::IpAddr>()
            .map_or_else(|_| host.to_ascii_lowercase(), |ip| ip.to_string());
        (canonical, self.port)
    }
}
/// A stored record that is incomplete, malformed or whose revision differs from
/// the one recomputed from its descriptor routes nowhere (§17 mode 34a).
fn record(world: Uuid, row: &sqlx::postgres::PgRow) -> Result<Option<Route>, Error> {
    let get = |_: sqlx::Error| Error::Unavailable;
    let channel: Uuid = row.try_get("channel_id").map_err(get)?;
    let host: Option<String> = row.try_get("native_route_host").map_err(get)?;
    let port: Option<i32> = row.try_get("native_route_port").map_err(get)?;
    let tls: Option<String> = row.try_get("native_route_tls_server_name").map_err(get)?;
    let version: Option<i64> = row.try_get("native_route_version").map_err(get)?;
    let stored: Option<String> = row.try_get("native_route_revision").map_err(get)?;
    let (Some(host), Some(port), Some(tls), Some(version), Some(stored)) =
        (host, port, tls, version, stored)
    else {
        return Ok(None);
    };
    let (Ok(port), Ok(version)) = (u16::try_from(port), u64::try_from(version)) else {
        return Ok(None);
    };
    if port == 0
        || version == 0
        || !route_names_valid(&host, &tls)
        || super::wire::uuid(&channel.to_string()).is_err()
        || route_revision(version, world, channel, &host, port, &tls)? != stored
    {
        return Ok(None);
    }
    Ok(Some(Route {
        channel,
        endpoint: Endpoint {
            host,
            port,
            tls_server_name: tls,
            alpn: ALPN.into(),
            protocol_major: 1,
            transport_profile: 1,
        },
        revision: stored,
    }))
}

/// Fence route publishing for this World until the caller commits or rolls
/// back. Take this before changing World metadata or locking any channel row.
pub async fn lock_route_publication(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    world: Uuid,
) -> Result<(), sqlx::Error> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended('native-world-routes:' || $1::uuid::text, 0))")
        .bind(world)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

/// Take the shared side of the publication fence before reading or locking
/// channel records. Concurrent issuers can hold it for the same World.
pub(super) async fn lock_world_routes(db: &mut PgConnection, world: Uuid) -> Result<(), Error> {
    sqlx::query("SELECT pg_advisory_xact_lock_shared(hashtextextended('native-world-routes:' || $1::uuid::text, 0))")
        .bind(world)
        .execute(db)
        .await
        .map_err(|_| Error::Unavailable)?;
    Ok(())
}

/// Read the complete World's route records in canonical order. Qualification
/// and endpoint collision checks must see every page, including disabled and
/// keyless records whose otherwise valid endpoints can collide (§19.2.1 M1).
async fn route_rows(
    db: &mut PgConnection,
    world: Uuid,
) -> Result<Vec<sqlx::postgres::PgRow>, Error> {
    let mut rows = Vec::new();
    let mut after: Option<Uuid> = None;
    loop {
        let page = sqlx::query("SELECT channel_id, channel_key, native_login_enabled, native_route_host, native_route_port, native_route_tls_server_name, native_route_version, native_route_revision FROM game_channels WHERE world_id=$1 AND native_route_revision IS NOT NULL AND ($2::uuid IS NULL OR channel_id>$2) ORDER BY channel_id LIMIT $3")
            .bind(world).bind(after).bind(ROUTE_PAGE_SIZE)
            .fetch_all(&mut *db).await.map_err(|_| Error::Unavailable)?;
        let complete = page.len() < ROUTE_PAGE_SIZE as usize;
        if let Some(last) = page.last() {
            after = Some(last.try_get("channel_id").map_err(|_| Error::Unavailable)?);
        }
        rows.extend(page);
        if complete {
            return Ok(rows);
        }
    }
}

/// §7.4 candidate set and selection. The requested channel is filtered before
/// qualification; only the selected route record is share-locked, re-read and kept
/// locked until commit so it cannot change under the grant.
pub(super) async fn select(
    db: &mut PgConnection,
    runtime: &runtime::Settings,
    world: Uuid,
    requested: Option<Uuid>,
    now: i64,
) -> Result<(Route, Value), Error> {
    let rows = route_rows(db, world).await?;
    for row in &rows {
        let enabled: bool = row
            .try_get("native_login_enabled")
            .map_err(|_| Error::Unavailable)?;
        let channel: Uuid = row.try_get("channel_id").map_err(|_| Error::Unavailable)?;
        if !enabled || requested.is_some_and(|id| id != channel) {
            continue;
        }
        let Some(route) = record(world, row)? else {
            continue;
        };
        let observation = runtime::read_in(db, runtime, world, route.channel, now)
            .await
            .map_err(|_| Error::Unavailable)?;
        let Some(report) = observation.content else {
            continue;
        };
        if observation.state == EvidenceState::Fresh
            && matches!(report.get("ready"), Some(Value::Bool(true)))
            && matches!(report.get("route_revision"), Some(Value::String(r)) if *r == route.revision)
            && matches!(report.get("protocol_major"), Some(Value::Unsigned(1)))
            && matches!(report.get("transport_profile"), Some(Value::Unsigned(1)))
        {
            match current(db, world, route.channel, &route.endpoint, &route.revision).await {
                Ok(()) => return Ok((route, report)),
                Err(Error::RouteUnavailable) => continue,
                Err(error) => return Err(error),
            }
        }
    }
    Err(Error::RouteUnavailable)
}
/// A §7.4 candidate under protocol 3 (§19.2): a keyed channel whose record and
/// fresh runtime report pass every per-channel condition.
pub(super) struct Candidate {
    pub route: Route,
    pub report: Value,
    pub key: String,
}
/// §19.2.1 and §19.2.3: the protocol 3 candidates of `world` in canonical
/// `channel_id` order. Decision M1: a record whose `(host, port)` equals another
/// valid route record of the World routes nowhere, for both records. A channel
/// without a valid Registry key is never a candidate. Nothing is locked.
pub(super) async fn candidates(
    db: &mut PgConnection,
    runtime: &runtime::Settings,
    world: Uuid,
    now: i64,
) -> Result<Vec<Candidate>, Error> {
    let rows = route_rows(db, world).await?;
    let mut records = Vec::with_capacity(rows.len());
    for row in &rows {
        let Some(route) = record(world, row)? else {
            continue;
        };
        let enabled: bool = row
            .try_get("native_login_enabled")
            .map_err(|_| Error::Unavailable)?;
        let key: Option<String> = row.try_get("channel_key").map_err(|_| Error::Unavailable)?;
        records.push((route, enabled, key));
    }
    let mut endpoints = std::collections::HashSet::new();
    let mut collisions = std::collections::HashSet::new();
    for (route, _, _) in &records {
        let endpoint = route.endpoint.endpoint_key();
        if !endpoints.insert(endpoint.clone()) {
            collisions.insert(endpoint);
        }
    }
    let mut found = Vec::new();
    for (route, enabled, key) in &records {
        let shared = collisions.contains(&route.endpoint.endpoint_key());
        let Some(key) = key.as_ref().filter(|k| super::wire::channel_key_valid(k)) else {
            continue;
        };
        if !enabled || shared {
            continue;
        }
        let observation = runtime::read_in(db, runtime, world, route.channel, now)
            .await
            .map_err(|_| Error::Unavailable)?;
        let Some(report) = observation.content else {
            continue;
        };
        if observation.state == EvidenceState::Fresh && runtime_matches(&report, &route.revision) {
            found.push(Candidate {
                route: route.clone(),
                report,
                key: key.clone(),
            });
        }
    }
    Ok(found)
}
/// Revalidate the selected report after trust refresh and again after signing.
/// Returns the database clock of this check, in seconds.
///
/// Call it only after `select`, `select3` or `candidates` with `current` chose
/// `route` in the same transaction. They hold the epoch, assignment and channel
/// row locks until commit, so nothing here can wait and one statement can check
/// everything again: route record, native login switch, report and its age.
pub(super) async fn revalidate(
    db: &mut PgConnection,
    settings: &runtime::Settings,
    world: Uuid,
    route: &Route,
    report: &Value,
) -> Result<i64, Error> {
    if !settings.enabled || !settings.valid() {
        return Err(Error::RouteUnavailable);
    }
    let row = sqlx::query("SELECT c.channel_id, c.native_route_host, c.native_route_port, c.native_route_tls_server_name, c.native_route_version, c.native_route_revision, r.content_json, r.observed_at, r.invalid, r.node_identity, a.assignment_epoch::text AS owner_epoch, a.ownership_generation::text AS owner_generation, a.node_identity AS owner_identity, (SELECT assignment_epoch::numeric::text FROM native_scope_assignments ORDER BY assignment_epoch::numeric DESC LIMIT 1) AS highest_epoch, floor(extract(epoch FROM clock_timestamp()))::bigint AS clock FROM game_channels c JOIN native_runtime_status_reports r ON r.world_id=c.world_id AND r.channel_id=c.channel_id LEFT JOIN native_scope_assignments a ON a.world_id=c.world_id AND a.channel_id=c.channel_id WHERE c.world_id=$1 AND c.channel_id=$2 AND c.native_login_enabled")
        .bind(world)
        .bind(route.channel)
        .fetch_optional(db)
        .await
        .map_err(|_| Error::Unavailable)?
        .ok_or(Error::RouteUnavailable)?;
    let observation = runtime::observe(settings, world, route.channel, 0, &row)
        .map_err(|_| Error::Unavailable)?;
    if observation.state != EvidenceState::Fresh || observation.content.as_ref() != Some(report) {
        return Err(Error::RouteUnavailable);
    }
    match record(world, &row)? {
        Some(stored) if stored.revision == route.revision && stored.endpoint == route.endpoint => {
            row.try_get("clock").map_err(|_| Error::Unavailable)
        }
        _ => Err(Error::RouteUnavailable),
    }
}
/// §19.2.3 M1 at signing: no other valid route record of the World may have
/// taken the selected endpoint. The World fence holds route publications until
/// the issuance transaction finishes.
pub(super) async fn unshared(
    db: &mut PgConnection,
    world: Uuid,
    channel: Uuid,
    endpoint: &Endpoint,
) -> Result<(), Error> {
    let rows = sqlx::query("SELECT channel_id, native_route_host, native_route_port, native_route_tls_server_name, native_route_version, native_route_revision FROM game_channels WHERE world_id=$1 AND channel_id<>$2 AND native_route_port=$3 AND native_route_revision IS NOT NULL")
        .bind(world)
        .bind(channel)
        .bind(i32::from(endpoint.port))
        .fetch_all(&mut *db)
        .await
        .map_err(|_| Error::Unavailable)?;
    for row in &rows {
        if record(world, row)?
            .is_some_and(|other| other.endpoint.endpoint_key() == endpoint.endpoint_key())
        {
            return Err(Error::RouteUnavailable);
        }
    }
    Ok(())
}
fn runtime_matches(report: &Value, revision: &str) -> bool {
    matches!(report.get("ready"), Some(Value::Bool(true)))
        && matches!(report.get("route_revision"), Some(Value::String(r)) if r == revision)
        && matches!(report.get("protocol_major"), Some(Value::Unsigned(1)))
        && matches!(report.get("transport_profile"), Some(Value::Unsigned(1)))
}
/// §19.2.3 selection. The selected record is share-locked until commit as in
/// protocol 2; a requested non-candidate is `ChannelUnavailable` while another
/// channel is a candidate and `RouteUnavailable` when none is.
pub(super) async fn select3(
    db: &mut PgConnection,
    runtime: &runtime::Settings,
    world: Uuid,
    requested: Option<Uuid>,
    now: i64,
) -> Result<(Route, Value), Error> {
    let found = candidates(db, runtime, world, now).await?;
    let mut locked = false;
    for candidate in &found {
        if requested.is_some_and(|id| id != candidate.route.channel) {
            continue;
        }
        let route = &candidate.route;
        match current(db, world, route.channel, &route.endpoint, &route.revision).await {
            Ok(()) => return Ok((route.clone(), candidate.report.clone())),
            Err(Error::RouteUnavailable) => locked = true,
            Err(error) => return Err(error),
        }
    }
    let others = found
        .iter()
        .any(|c| requested.is_some_and(|id| id != c.route.channel));
    if requested.is_some() && others && !locked {
        Err(Error::ChannelUnavailable)
    } else {
        Err(Error::RouteUnavailable)
    }
}
/// Replay revalidation (§17): the bound record must still be the one in the
/// grant, with native login still enabled.
pub(super) async fn current(
    db: &mut PgConnection,
    world: Uuid,
    channel: Uuid,
    endpoint: &Endpoint,
    revision: &str,
) -> Result<(), Error> {
    let row = sqlx::query("SELECT channel_id, native_route_host, native_route_port, native_route_tls_server_name, native_route_version, native_route_revision FROM game_channels WHERE world_id=$1 AND channel_id=$2 AND native_login_enabled FOR SHARE")
    .bind(world)
    .bind(channel)
    .fetch_optional(db)
    .await
    .map_err(|_| Error::Unavailable)?;
    match row.map(|row| record(world, &row)).transpose()?.flatten() {
        Some(route) if route.revision == revision && route.endpoint == *endpoint => Ok(()),
        _ => Err(Error::RouteUnavailable),
    }
}

/// Everything §8.2 binds, gathered after every §4-§7 check passed.
pub(super) struct Claims<'a> {
    pub iat: u64,
    pub ttl: u8,
    pub jti: String,
    pub request: &'a AdmissionRequest,
    pub account: AuthorizedAccount,
    pub world: Uuid,
    pub route: &'a Route,
    pub report: &'a Value,
}
/// FND-04 revision grammar as enforced at runtime-status ingestion; the issuer
/// re-checks before signing and fails closed.
pub(super) fn revision(report: &Value, name: &str) -> Result<Value, Error> {
    match report.get(name) {
        Some(Value::String(s))
            if (1..=64).contains(&s.len())
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._:-".contains(&b)) =>
        {
            Ok(Value::String(s.clone()))
        }
        _ => Err(Error::Unavailable),
    }
}
/// §8.2 claims, exactly in this order and without whitespace.
pub(super) fn payload(claims: &Claims<'_>) -> Result<Vec<u8>, Error> {
    let generation = match claims.report.get("scope_ownership_generation") {
        Some(Value::String(s))
            if s.parse::<u64>()
                .is_ok_and(|n| n != 0 && n.to_string() == *s) =>
        {
            s.clone()
        }
        _ => return Err(Error::Unavailable),
    };
    if claims.account.security_generation == 0
        || claims.jti.len() != 43
        || claims.route.revision.len() > 64
        || !(5..=30).contains(&claims.ttl)
    {
        return Err(Error::Unavailable);
    }
    let text = |s: &str| Value::String(s.into());
    let id = |id: Uuid| Value::String(id.to_string());
    let mut members = vec![
        ("iss", text(ISSUER)),
        ("aud", text(AUDIENCE)),
        ("iat", Value::Unsigned(claims.iat)),
        ("nbf", Value::Unsigned(claims.iat)),
        (
            "exp",
            Value::Unsigned(
                claims
                    .iat
                    .checked_add(claims.ttl.into())
                    .ok_or(Error::Unavailable)?,
            ),
        ),
        ("jti", text(&claims.jti)),
        ("profile", text(PROFILE)),
        ("purpose", text(PURPOSE)),
        ("attempt_ref", id(claims.request.attempt_ref)),
        ("account_id", id(claims.account.id)),
        ("character_id", id(claims.request.character_id)),
        ("world_id", id(claims.world)),
        ("channel_id", id(claims.route.channel)),
        (
            "account_security_generation",
            Value::String(claims.account.security_generation.to_string()),
        ),
        ("route_revision", text(&claims.route.revision)),
        (
            "runtime_observation_revision",
            revision(claims.report, "runtime_observation_revision")?,
        ),
        ("scope_ownership_generation", Value::String(generation)),
        ("protocol_major", Value::Unsigned(1)),
        ("transport_profile", Value::Unsigned(1)),
    ];
    for name in [
        "ruleset_revision",
        "content_revision",
        "map_revision",
        "world_policy_revision",
        "offer_revision",
    ] {
        members.push((name, revision(claims.report, name)?));
    }
    let bytes = canonical::encode(&Value::Object(
        members
            .into_iter()
            .map(|(name, value)| (name.to_owned(), value))
            .collect(),
    ))
    .map_err(|_| Error::Unavailable)?;
    if bytes.len() > 3072 {
        return Err(Error::Unavailable);
    }
    Ok(bytes)
}
/// 32 CSPRNG bytes, base64url without padding (43 characters).
pub(super) fn jti() -> Result<String, Error> {
    let mut bytes = [0; 32];
    getrandom::fill(&mut bytes).map_err(|_| Error::Unavailable)?;
    Ok(URL_SAFE_NO_PAD.encode(bytes))
}

#[cfg(test)]
#[path = "grant_signing_tests.rs"]
mod signing_tests;
#[cfg(test)]
#[path = "grant_tests.rs"]
mod tests;
