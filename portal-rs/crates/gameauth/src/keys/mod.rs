//! Fresh-admission signing-key custody (gateway contract §9). No grant semantics
//! from the proposed admission amendment are implemented here.
//!
//! Run only in the private issuer process. Persist the encrypted custody file
//! outside the application database and its restore/backup domain. Public keys
//! from `publication_keys` are inputs to the native signing-trust publisher, not
//! a substitute for ReadFreshSigningTrustV1 or its retained revision witnesses.
//! File custody enforces one writer. Other storage implementations must provide
//! the same exclusion. Never restore an older custody snapshot.
//!
//! `Record::last_expiry` is an upper bound of every expiry a key has signed. It
//! is durable before a signature leaves. An issuer may reserve it ahead, so that
//! signatures inside the reserved range need no write and run in parallel.
mod storage;
mod trust;
pub use storage::{EncryptedFileStorage, KeyStorage};
pub use trust::{AdmissionKeyAction, PublicTrustRegistry, TrustSnapshot};

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use serde::{Deserialize, Serialize};
use std::{
    fmt, io,
    panic::Location,
    sync::{Arc, RwLock},
};
use zeroize::{Zeroize, ZeroizeOnDrop, Zeroizing};

pub const ISSUER: &str = "urn:oteryn:platform:game-admission";
pub const PROFILE: &str = "oteryn-pre-admission-v1";
/// Gateway login contract §19.5: the existing-actor recovery trust scope.
pub const RECOVERY_ISSUER: &str = "urn:oteryn:platform:game-recovery";
pub const RECOVERY_PROFILE: &str = "oteryn-reauth-recovery-v1";
/// The recovery trust key purpose, fixed by Game (§19.5).
pub const RECOVERY_KEY_PURPOSE: &str = "existing_actor_recovery";

/// The signing-trust scope a key pair belongs to (§19.5). The two scopes use
/// separate key pairs; a custody file or registry serves exactly one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Scope {
    /// `oteryn-pre-admission-v1` under the configured fresh key purpose.
    #[default]
    Fresh,
    /// `oteryn-reauth-recovery-v1` under `existing_actor_recovery`.
    Recovery,
}
impl Scope {
    pub fn issuer(self) -> &'static str {
        match self {
            Self::Fresh => ISSUER,
            Self::Recovery => RECOVERY_ISSUER,
        }
    }
    pub fn profile(self) -> &'static str {
        match self {
            Self::Fresh => PROFILE,
            Self::Recovery => RECOVERY_PROFILE,
        }
    }
    /// The recovery purpose is fixed, and no fresh scope may borrow it.
    fn check(self, settings: &Settings) -> Result<(), KeyError> {
        let recovery = settings.key_purpose == RECOVERY_KEY_PURPOSE;
        if recovery == (self == Self::Recovery) {
            Ok(())
        } else {
            Err(KeyError::BadInput)
        }
    }
}

/// Deliberately contains no underlying I/O, configuration or secret values. The
/// `Unavailable` cause holds only a source location and a closed kind, never I/O
/// payloads, paths, configuration or secret values.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyError {
    Disabled,
    SecretFile(&'static str, std::io::ErrorKind),
    BadInput,
    Unavailable(Cause),
    Untrusted,
    InvalidState,
    TooEarly,
}
impl fmt::Display for KeyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Self::SecretFile(key, kind) = self {
            return write!(f, "{key}: credential file refused ({kind})");
        }
        write!(f, "Signing-key operation refused: {self:?}")
    }
}
impl std::error::Error for KeyError {}

/// Where an `Unavailable` refusal arose: the source line that built it and a
/// closed, non-secret kind.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Cause {
    site: &'static Location<'static>,
    kind: CauseKind,
}
impl Cause {
    /// Records the caller's source line; build it inside each `map_err` closure.
    #[track_caller]
    pub fn new(kind: CauseKind) -> Self {
        Self {
            site: Location::caller(),
            kind,
        }
    }
    pub fn site(&self) -> &'static Location<'static> {
        self.site
    }
    pub fn kind(&self) -> CauseKind {
        self.kind
    }
}
impl fmt::Debug for Cause {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Cause")
            .field(
                "site",
                &format_args!("\"{}:{}\"", self.site.file(), self.site.line()),
            )
            .field("kind", &self.kind)
            .finish()
    }
}

/// Closed set of `Unavailable` causes. `Sqlstate` holds the 5 ASCII characters
/// of a PostgreSQL error code; `Io` holds only the standard error kind.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum CauseKind {
    PoolTimeout,
    PoolClosed,
    Sqlstate([u8; 5]),
    Database,
    Io(io::ErrorKind),
    LockBusy,
    Deadline,
    Blocking,
    /// The trust snapshot is older than its 5 second bound, or from the future.
    Stale,
    /// The trust snapshot serves another issuer, profile or purpose.
    Mismatch,
    Decode,
    Encode,
    Entropy,
    Crypto,
    Integrity,
    /// An earlier uncertain custody write; the keyring must be reopened.
    Poisoned,
    /// Custody storage refused a write without an `Unavailable` cause of its own.
    Storage,
}
impl CauseKind {
    pub fn from_sqlx(error: &sqlx::Error) -> Self {
        match error {
            sqlx::Error::PoolTimedOut => Self::PoolTimeout,
            sqlx::Error::PoolClosed => Self::PoolClosed,
            sqlx::Error::Io(e) => Self::Io(e.kind()),
            sqlx::Error::Database(e) => e
                .code()
                .and_then(|code| <[u8; 5]>::try_from(code.as_bytes()).ok())
                .filter(|code| code.iter().all(u8::is_ascii_alphanumeric))
                .map_or(Self::Database, Self::Sqlstate),
            _ => Self::Database,
        }
    }
    pub fn from_io(error: &io::Error) -> Self {
        Self::Io(error.kind())
    }
}
/// `KeyError::Unavailable` with a cause at the caller's source line.
#[track_caller]
fn unavailable(kind: CauseKind) -> KeyError {
    KeyError::Unavailable(Cause::new(kind))
}
/// `unavailable` for a sqlx error; call it inside the `map_err` closure.
#[track_caller]
fn sql(error: &sqlx::Error) -> KeyError {
    KeyError::Unavailable(Cause::new(CauseKind::from_sqlx(error)))
}
/// `unavailable` for an I/O error; call it inside the `map_err` closure.
#[track_caller]
fn io_error(error: &io::Error) -> KeyError {
    KeyError::Unavailable(Cause::new(CauseKind::from_io(error)))
}
impl fmt::Debug for CauseKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::PoolTimeout => f.write_str("PoolTimeout"),
            Self::PoolClosed => f.write_str("PoolClosed"),
            Self::Sqlstate(code) => f
                .debug_tuple("Sqlstate")
                .field(&std::str::from_utf8(code).unwrap_or("?????"))
                .finish(),
            Self::Database => f.write_str("Database"),
            Self::Io(kind) => f.debug_tuple("Io").field(kind).finish(),
            Self::LockBusy => f.write_str("LockBusy"),
            Self::Deadline => f.write_str("Deadline"),
            Self::Blocking => f.write_str("Blocking"),
            Self::Stale => f.write_str("Stale"),
            Self::Mismatch => f.write_str("Mismatch"),
            Self::Decode => f.write_str("Decode"),
            Self::Encode => f.write_str("Encode"),
            Self::Entropy => f.write_str("Entropy"),
            Self::Crypto => f.write_str("Crypto"),
            Self::Integrity => f.write_str("Integrity"),
            Self::Poisoned => f.write_str("Poisoned"),
            Self::Storage => f.write_str("Storage"),
        }
    }
}

/// Longest life a grant may have when it is signed (contract §8.2).
pub(crate) const MAX_GRANT_SECONDS: u64 = 30;

#[derive(Debug, Clone, Default)]
pub struct Settings {
    pub enabled: bool,
    pub key_purpose: String,
    pub clock_uncertainty_seconds: u8,
}

/// Read the authoritative, non-revoked fixed-scope trust set on every operation.
/// Implementations must fail on ambiguous state and enforce the evidence contract
/// retained revision witnesses. `trusted_since` is the publication time, not read time.
pub trait SigningTrust: fmt::Debug + Send + Sync {
    fn trusted_key(
        &self,
        issuer: &str,
        profile: &str,
        purpose: &str,
        kid: &str,
        now: u64,
    ) -> Result<Option<TrustedKey>, KeyError>;
}
#[derive(Debug, Clone, Copy)]
pub struct TrustedKey {
    pub public_key: [u8; 32],
    pub trusted_since: u64,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KeyState {
    Active,
    Next,
    Retiring,
    Retired,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PublicKey {
    pub key_id: String,
    /// Canonical unpadded base64url, exactly 32 decoded bytes.
    pub public_key: String,
}
#[derive(Clone, Serialize, Deserialize, Zeroize, ZeroizeOnDrop)]
struct Seed([u8; 32]);
impl fmt::Debug for Seed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Seed([redacted])")
    }
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Record {
    kid: String,
    public_key: [u8; 32],
    seed: Option<Seed>,
    state: KeyState,
    /// Never below the expiry of a grant this key signed; it may be higher.
    last_expiry: u64,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct State {
    version: u8,
    purpose: String,
    records: Vec<Record>,
}

/// Ephemeral signing result. Persist only the key id, exact signing input and
/// expiry with the admission attempt, never this signature or a complete token.
#[derive(Clone)]
pub struct SignedInput {
    key_id: String,
    input: Vec<u8>,
    signature: Vec<u8>,
    expires_at: u64,
}
impl fmt::Debug for SignedInput {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SignedInput")
            .field("key_id", &self.key_id)
            .field("expires_at", &self.expires_at)
            .finish_non_exhaustive()
    }
}
impl SignedInput {
    pub fn key_id(&self) -> &str {
        &self.key_id
    }
    pub fn signing_input(&self) -> &[u8] {
        &self.input
    }
    pub fn expires_at(&self) -> u64 {
        self.expires_at
    }
    pub fn signature(&self) -> &[u8] {
        &self.signature
    }
}

/// The last durable key state. It is replaced as a whole, never changed in place.
#[derive(Debug, Clone)]
pub(crate) struct Live {
    settings: Settings,
    scope: Scope,
    state: State,
    /// This process completed a write. An opened file alone does not prove that
    /// its bytes survive a crash: an earlier writer may have failed late.
    confirmed: bool,
    poisoned: bool,
}
impl Live {
    fn enabled(&self) -> Result<(), KeyError> {
        if self.poisoned {
            return Err(unavailable(CauseKind::Poisoned));
        }
        check_settings(&self.settings)
    }
    fn overlap(&self) -> u64 {
        5 + u64::from(self.settings.clock_uncertainty_seconds)
    }
    fn record(&self, kid: &str) -> Result<&Record, KeyError> {
        self.state
            .records
            .iter()
            .find(|r| r.kid == kid)
            .ok_or(KeyError::InvalidState)
    }
    fn active_record(&self) -> Option<&Record> {
        self.state
            .records
            .iter()
            .find(|r| r.state == KeyState::Active)
    }
    pub(crate) fn active_key_id(&self) -> Option<&str> {
        self.active_record().map(|record| record.kid.as_str())
    }
    /// Whether the active key may sign up to `expires_at` without a write.
    pub(crate) fn covers(&self, expires_at: u64) -> Result<bool, KeyError> {
        self.enabled()?;
        let record = self.active_record().ok_or(KeyError::InvalidState)?;
        Ok(self.confirmed && record.last_expiry >= expires_at)
    }
    /// See `Keyring::sign`. `None` means that the request is valid but its expiry
    /// is not durable yet; nothing was signed. The grant life runs from `now`. The
    /// trust and the remaining life are checked at `checked_at`, which is later
    /// than `now` when the request waited for a write.
    pub(crate) fn sign(
        &self,
        input: &[u8],
        expires_at: u64,
        now: u64,
        checked_at: u64,
        trust: &dyn SigningTrust,
    ) -> Result<Option<SignedInput>, KeyError> {
        self.enabled()?;
        let ttl = expires_at.checked_sub(now).ok_or(KeyError::BadInput)?;
        if !(5..=MAX_GRANT_SECONDS).contains(&ttl)
            || checked_at < now
            || expires_at <= checked_at
            || input.is_empty()
            || input.len() + 87 > 4096
            || !input.is_ascii()
        {
            return Err(KeyError::BadInput);
        }
        let record = self.trusted_active(checked_at, trust)?;
        // Durable expiry tracking is required before returning a usable signature.
        if !self.covers(expires_at)? {
            return Ok(None);
        }
        Ok(Some(SignedInput {
            key_id: record.kid.clone(),
            input: input.into(),
            signature: sign(record, input)?.to_vec(),
            expires_at,
        }))
    }
    /// See `Keyring::resign`.
    pub(crate) fn resign(
        &self,
        key_id: &str,
        input: &[u8],
        expires_at: u64,
        now: u64,
        trust: &dyn SigningTrust,
    ) -> Result<Vec<u8>, KeyError> {
        self.enabled()?;
        let record = self.record(key_id)?;
        // `last_expiry` may lie past every signed grant, so a re-signature also
        // never lives longer than a first signature made now could.
        if !matches!(record.state, KeyState::Active | KeyState::Retiring)
            || expires_at <= now
            || expires_at - now > MAX_GRANT_SECONDS
            || expires_at > record.last_expiry
        {
            return Err(KeyError::InvalidState);
        }
        if input.is_empty() || !input.is_ascii() || input.len() + 87 > 4096 {
            return Err(KeyError::BadInput);
        }
        self.check_trust(record, now, trust)?;
        Ok(sign(record, input)?.to_vec())
    }
    fn trusted_active(&self, now: u64, trust: &dyn SigningTrust) -> Result<&Record, KeyError> {
        let record = self.active_record().ok_or(KeyError::InvalidState)?;
        self.check_trust(record, now, trust)?;
        Ok(record)
    }
    fn check_trust(
        &self,
        record: &Record,
        now: u64,
        trust: &dyn SigningTrust,
    ) -> Result<TrustedKey, KeyError> {
        let t = trust
            .trusted_key(
                self.scope.issuer(),
                self.scope.profile(),
                &self.settings.key_purpose,
                &record.kid,
                now,
            )?
            .ok_or(KeyError::Untrusted)?;
        if t.public_key != record.public_key || t.trusted_since > now {
            return Err(KeyError::Untrusted);
        }
        Ok(t)
    }
}

/// Shares a keyring's last durable state with signatures. Readers run at the
/// same time and never wait for storage; `Keyring` alone replaces the state.
#[derive(Debug, Clone)]
pub(crate) struct LiveKeys(Arc<RwLock<Arc<Live>>>);
impl LiveKeys {
    /// A state change waits for the readers in progress, so no signature made
    /// from the old state is still running once the change returns.
    pub(crate) fn with<T>(&self, f: impl FnOnce(&Live) -> T) -> Result<T, KeyError> {
        let live = self
            .0
            .read()
            .map_err(|_| unavailable(CauseKind::Poisoned))?;
        Ok(f(&live))
    }
}

#[derive(Debug)]
pub struct Keyring<S> {
    storage: S,
    live: Arc<Live>,
    shared: LiveKeys,
}
impl<S: KeyStorage> Keyring<S> {
    /// Explicit first-time provisioning. Never use this to recover lost custody.
    pub fn create(settings: Settings, storage: S) -> Result<Self, KeyError> {
        Self::create_scoped(settings, Scope::Fresh, storage)
    }
    /// `create` for a key pair of `scope` (§19.5).
    pub fn create_scoped(settings: Settings, scope: Scope, storage: S) -> Result<Self, KeyError> {
        check_settings(&settings)?;
        scope.check(&settings)?;
        if storage.load()?.is_some() {
            return Err(KeyError::InvalidState);
        }
        let state = State {
            version: 1,
            purpose: settings.key_purpose.clone(),
            records: vec![],
        };
        let mut ring = Self::assemble(settings, scope, storage, state);
        ring.commit(ring.live.state.clone())?;
        Ok(ring)
    }
    /// Existing custody must be present, authenticated and internally consistent.
    pub fn open(settings: Settings, storage: S) -> Result<Self, KeyError> {
        Self::open_scoped(settings, Scope::Fresh, storage)
    }
    /// `open` for a key pair of `scope` (§19.5).
    pub fn open_scoped(settings: Settings, scope: Scope, storage: S) -> Result<Self, KeyError> {
        check_settings(&settings)?;
        scope.check(&settings)?;
        let bytes = storage.load()?.ok_or(KeyError::InvalidState)?;
        let state = serde_json::from_slice(&bytes).map_err(|_| KeyError::InvalidState)?;
        validate(&state, &settings)?;
        Ok(Self::assemble(settings, scope, storage, state))
    }
    fn assemble(settings: Settings, scope: Scope, storage: S, state: State) -> Self {
        let live = Arc::new(Live {
            settings,
            scope,
            state,
            confirmed: false,
            poisoned: false,
        });
        Self {
            storage,
            shared: LiveKeys(Arc::new(RwLock::new(live.clone()))),
            live,
        }
    }
    pub(crate) fn live_keys(&self) -> LiveKeys {
        self.shared.clone()
    }
    /// Generate inside issuer custody. Persist before revealing public material.
    /// A never-used id remains reserved even after emergency retirement.
    pub fn generate_next(&mut self, kid: &str) -> Result<PublicKey, KeyError> {
        self.enabled()?;
        if !valid_id(kid) {
            return Err(KeyError::BadInput);
        }
        if self.live.state.records.iter().any(|r| r.kid == kid)
            || self
                .live
                .state
                .records
                .iter()
                .any(|r| matches!(r.state, KeyState::Next | KeyState::Retiring))
            || self
                .live
                .state
                .records
                .iter()
                .filter(|r| r.state != KeyState::Retired)
                .count()
                >= 2
        {
            return Err(KeyError::InvalidState);
        }
        let mut seed = Seed([0; 32]);
        getrandom::fill(&mut seed.0).map_err(|_| unavailable(CauseKind::Entropy))?;
        let public_key = SigningKey::from_bytes(&seed.0).verifying_key().to_bytes();
        let mut next = self.live.state.clone();
        next.records.push(Record {
            kid: kid.into(),
            public_key,
            seed: Some(seed),
            state: KeyState::Next,
            last_expiry: 0,
        });
        self.commit(next)?;
        Ok(PublicKey {
            key_id: kid.into(),
            public_key: URL_SAFE_NO_PAD.encode(public_key),
        })
    }
    /// Includes Next for publication. Never includes retired ids or private bytes.
    pub fn publication_keys(&self) -> Result<Vec<PublicKey>, KeyError> {
        self.enabled()?;
        Ok(self
            .live
            .state
            .records
            .iter()
            .filter(|r| r.state != KeyState::Retired)
            .map(|r| PublicKey {
                key_id: r.kid.clone(),
                public_key: URL_SAFE_NO_PAD.encode(r.public_key),
            })
            .collect())
    }
    /// Key id of the current signing key, placed in the grant header before signing.
    pub fn active_key_id(&self) -> Option<&str> {
        self.live.active_key_id()
    }
    pub(crate) fn check_signing_ready(
        &self,
        now: u64,
        trust: &dyn SigningTrust,
    ) -> Result<(), KeyError> {
        self.enabled()?;
        self.live.trusted_active(now, trust)?;
        // Exercise the same atomic write as issuance with the existing custody
        // bytes. A failed rewrite cannot leave a different key state or expiry.
        let bytes = self.storage.load()?.ok_or(KeyError::InvalidState)?;
        self.storage.save(&bytes)
    }
    pub fn state(&self, kid: &str) -> Option<KeyState> {
        self.live
            .state
            .records
            .iter()
            .find(|r| r.kid == kid)
            .map(|r| r.state)
    }
    /// Publish separately through the trust authority before calling this method.
    pub fn activate(
        &mut self,
        kid: &str,
        now: u64,
        trust: &dyn SigningTrust,
    ) -> Result<(), KeyError> {
        self.enabled()?;
        let record = self.record(kid)?;
        if record.state != KeyState::Next {
            return Err(KeyError::InvalidState);
        }
        let published = self.live.check_trust(record, now, trust)?;
        if now.saturating_sub(published.trusted_since) < self.live.overlap() {
            return Err(KeyError::TooEarly);
        }
        // A rotation cannot hide an already revoked or ambiguous current key.
        for active in self
            .live
            .state
            .records
            .iter()
            .filter(|r| r.state == KeyState::Active)
        {
            self.live.check_trust(active, now, trust)?;
        }
        let mut next = self.live.state.clone();
        for r in &mut next.records {
            if r.state == KeyState::Active {
                r.state = KeyState::Retiring;
            }
            if r.kid == kid {
                r.state = KeyState::Active;
            }
        }
        self.commit(next)
    }
    /// Low-level pure Ed25519 over the exact validated JWS signing input. The
    /// admission authority owns canonical header/claim validation and commit order.
    /// Writes only when `expires_at` is above the durable `last_expiry`.
    pub fn sign(
        &mut self,
        input: &[u8],
        expires_at: u64,
        now: u64,
        trust: &dyn SigningTrust,
    ) -> Result<SignedInput, KeyError> {
        // Refusals come before the write, so a refused request moves no expiry.
        if let Some(signed) = self.live.sign(input, expires_at, now, now, trust)? {
            return Ok(signed);
        }
        self.reserve(expires_at)?;
        self.live
            .sign(input, expires_at, now, now, trust)?
            .ok_or(KeyError::InvalidState)
    }
    /// Makes `until` durable as the active key's `last_expiry`, in one write or
    /// none. Every signature up to `until` may then leave without a write.
    pub(crate) fn reserve(&mut self, until: u64) -> Result<(), KeyError> {
        if self.live.covers(until)? {
            return Ok(());
        }
        let mut next = self.live.state.clone();
        let active = next
            .records
            .iter_mut()
            .find(|r| r.state == KeyState::Active)
            .ok_or(KeyError::InvalidState)?;
        active.last_expiry = active.last_expiry.max(until);
        self.commit(next)
    }
    /// Re-sign exact bytes from a committed admission attempt. Before calling,
    /// the admission authority must revalidate canonical claims, expiry, ticket,
    /// account and route bindings (§6.2); this low-level key service does not
    /// authorize admission. No stored signature or complete token is required.
    /// `last_expiry` may include a reservation, so passing its check does not
    /// prove that a grant with this expiry was signed.
    pub fn resign(
        &self,
        key_id: &str,
        input: &[u8],
        expires_at: u64,
        now: u64,
        trust: &dyn SigningTrust,
    ) -> Result<Vec<u8>, KeyError> {
        self.live.resign(key_id, input, expires_at, now, trust)
    }
    /// Earliest safe public revocation time for a normal rotation. Later than the
    /// last signed grant needs by at most the issuer's reservation.
    pub fn retire_after(&self, kid: &str) -> Result<u64, KeyError> {
        self.enabled()?;
        let record = self.record(kid)?;
        if record.state != KeyState::Retiring {
            return Err(KeyError::InvalidState);
        }
        record
            .last_expiry
            .checked_add(self.live.overlap())
            .ok_or(KeyError::InvalidState)
    }
    /// Normal retirement is permitted only after every tracked grant has retired.
    /// The caller must revoke public trust before this method destroys the seed.
    /// An emergency never waits for `last_expiry`.
    pub fn retire(
        &mut self,
        kid: &str,
        now: u64,
        trust: &dyn SigningTrust,
        emergency: bool,
    ) -> Result<(), KeyError> {
        self.enabled()?;
        let record = self.record(kid)?;
        if record.state == KeyState::Retired {
            return Err(KeyError::InvalidState);
        }
        if !emergency
            && (record.state != KeyState::Retiring
                || now
                    < record
                        .last_expiry
                        .checked_add(self.live.overlap())
                        .ok_or(KeyError::InvalidState)?)
        {
            return Err(KeyError::TooEarly);
        }
        if trust
            .trusted_key(
                self.live.scope.issuer(),
                self.live.scope.profile(),
                &self.live.settings.key_purpose,
                kid,
                now,
            )?
            .is_some()
        {
            return Err(KeyError::Untrusted);
        }
        let mut next = self.live.state.clone();
        let r = next
            .records
            .iter_mut()
            .find(|r| r.kid == kid)
            .ok_or(KeyError::InvalidState)?;
        r.state = KeyState::Retired;
        r.seed = None;
        self.commit(next)
    }
    fn enabled(&self) -> Result<(), KeyError> {
        self.live.enabled()
    }
    fn record(&self, kid: &str) -> Result<&Record, KeyError> {
        self.live.record(kid)
    }
    /// Check whether custody holds an active key trusted by the current snapshot.
    pub(crate) fn check_active(&self, trust: &TrustSnapshot) -> Result<(), KeyError> {
        self.check_signing_ready(trust.observed_at(), trust)
    }
    fn commit(&mut self, next: State) -> Result<(), KeyError> {
        validate(&next, &self.live.settings)?;
        let bytes =
            Zeroizing::new(serde_json::to_vec(&next).map_err(|_| unavailable(CauseKind::Encode))?);
        let saved = self.storage.save(&bytes).map_err(|error| match error {
            KeyError::Unavailable(cause) => KeyError::Unavailable(cause),
            _ => unavailable(CauseKind::Storage),
        });
        let mut live = Live::clone(&self.live);
        if saved.is_ok() {
            live.state = next;
            live.confirmed = true;
        } else {
            // An I/O failure may have committed a snapshot. Require a fresh load,
            // also for signatures inside the range that was durable before.
            live.poisoned = true;
        }
        saved.and(self.publish(live))
    }
    fn publish(&mut self, live: Live) -> Result<(), KeyError> {
        self.live = Arc::new(live);
        let mut shared = self
            .shared
            .0
            .write()
            .map_err(|_| unavailable(CauseKind::Poisoned))?;
        *shared = self.live.clone();
        Ok(())
    }
}
fn sign(record: &Record, input: &[u8]) -> Result<[u8; 64], KeyError> {
    let seed = record.seed.as_ref().ok_or(KeyError::InvalidState)?;
    Ok(SigningKey::from_bytes(&seed.0).sign(input).to_bytes())
}
pub fn verify(public_key: [u8; 32], input: &[u8], signature: &[u8]) -> Result<(), KeyError> {
    let key = VerifyingKey::from_bytes(&public_key).map_err(|_| KeyError::BadInput)?;
    let signature = Signature::from_slice(signature).map_err(|_| KeyError::BadInput)?;
    key.verify_strict(input, &signature)
        .map_err(|_| KeyError::Untrusted)
}
fn valid_id(kid: &str) -> bool {
    (1..=64).contains(&kid.len())
        && kid
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}
fn check_settings(settings: &Settings) -> Result<(), KeyError> {
    if !settings.enabled {
        return Err(KeyError::Disabled);
    }
    if settings.clock_uncertainty_seconds > 5
        || settings.key_purpose.is_empty()
        || settings.key_purpose.len() > 256
        || !settings
            .key_purpose
            .bytes()
            .all(|b| (0x20..=0x7e).contains(&b))
    {
        return Err(KeyError::BadInput);
    }
    Ok(())
}
fn validate(state: &State, settings: &Settings) -> Result<(), KeyError> {
    let live = state
        .records
        .iter()
        .filter(|r| r.state != KeyState::Retired)
        .count();
    let count = |s| state.records.iter().filter(|r| r.state == s).count();
    if state.version != 1
        || state.purpose != settings.key_purpose
        || live > 2
        || count(KeyState::Active) > 1
        || count(KeyState::Next) > 1
        || count(KeyState::Retiring) > 1
        || (count(KeyState::Next) > 0 && count(KeyState::Retiring) > 0)
    {
        return Err(KeyError::InvalidState);
    }
    for (index, r) in state.records.iter().enumerate() {
        if !valid_id(&r.kid)
            || state.records[..index]
                .iter()
                .any(|old| old.kid == r.kid || old.public_key == r.public_key)
            || (r.state == KeyState::Retired) != r.seed.is_none()
        {
            return Err(KeyError::InvalidState);
        }
        if let Some(seed) = &r.seed
            && SigningKey::from_bytes(&seed.0).verifying_key().to_bytes() != r.public_key
        {
            return Err(KeyError::InvalidState);
        }
    }
    Ok(())
}
#[cfg(test)]
mod tests;
