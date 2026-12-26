//! Argon2id policy, Laravel PHC compatibility and the process-wide bound on hashing work.
use argon2::{Algorithm, Argon2, Params, PasswordHash, PasswordHasher, PasswordVerifier, Version};
use std::{
    sync::{
        Arc, OnceLock,
        atomic::{AtomicU64, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::sync::Semaphore;

/// Optional override of how many Argon2 computations run at once in this process.
pub const CONCURRENCY_KEY: &str = "OTERYN_PASSWORD_HASH_CONCURRENCY";
/// Leaves half of Tokio's default blocking pool (512 threads) to file and catalog work.
const MAX_CONCURRENCY: usize = 256;

/// The hashing worker failed; never a wrong password.
#[derive(Debug, thiserror::Error)]
#[error("password hashing unavailable")]
pub struct Unavailable;
impl From<Unavailable> for sqlx::Error {
    fn from(error: Unavailable) -> Self {
        Self::Protocol(error.to_string())
    }
}

/// The configured bound is not usable; startup refuses it.
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
#[error(
    "{} must be a whole number from 1 to {}",
    CONCURRENCY_KEY,
    MAX_CONCURRENCY
)]
pub struct InvalidConcurrency;

/// One value per core keeps every core busy without oversubscribing memory
/// bandwidth. Two is the floor, so one slow hash never stalls every login.
fn default_concurrency() -> usize {
    std::thread::available_parallelism()
        .map_or(2, std::num::NonZeroUsize::get)
        .clamp(2, MAX_CONCURRENCY)
}
fn concurrency(
    lookup: impl Fn(&str) -> Option<std::ffi::OsString>,
) -> Result<usize, InvalidConcurrency> {
    let Some(raw) = lookup(CONCURRENCY_KEY) else {
        return Ok(default_concurrency());
    };
    raw.to_str()
        .and_then(|raw| raw.parse().ok())
        .filter(|limit| (1..=MAX_CONCURRENCY).contains(limit))
        .ok_or(InvalidConcurrency)
}

/// Bounds Argon2 work. Waiters queue in arrival order and are never refused; a
/// waiter whose request is dropped leaves the queue. Do not hold a database
/// connection, transaction or lock across a call: the wait can outlast it.
#[derive(Debug)]
pub(crate) struct HashGate {
    slots: Arc<Semaphore>,
    limit: usize,
    waiting: AtomicUsize,
    started: AtomicU64,
    waited_micros: AtomicU64,
}
/// Counts a queued caller until it gets a permit or its request is dropped.
struct Waiting<'a>(&'a AtomicUsize);
impl<'a> Waiting<'a> {
    fn enter(count: &'a AtomicUsize) -> Self {
        count.fetch_add(1, Ordering::Relaxed);
        Self(count)
    }
}
impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}
impl HashGate {
    pub(crate) fn new(limit: usize) -> Self {
        Self {
            slots: Arc::new(Semaphore::new(limit)),
            limit,
            waiting: AtomicUsize::new(0),
            started: AtomicU64::new(0),
            waited_micros: AtomicU64::new(0),
        }
    }
    /// Runs `work` on the blocking pool once a permit is free.
    pub(crate) async fn run<T: Send + 'static>(
        &self,
        work: impl FnOnce() -> T + Send + 'static,
    ) -> Result<T, Unavailable> {
        let queued = Instant::now();
        let permit = {
            let _waiting = Waiting::enter(&self.waiting);
            Arc::clone(&self.slots)
                .acquire_owned()
                .await
                .map_err(|_| Unavailable)?
        };
        let waited = u64::try_from(queued.elapsed().as_micros()).unwrap_or(u64::MAX);
        self.waited_micros.fetch_add(waited, Ordering::Relaxed);
        self.started.fetch_add(1, Ordering::Relaxed);
        tokio::task::spawn_blocking(move || {
            // The worker owns the permit: dropping the request cannot stop the
            // computation, so it must not free the slot either.
            let _permit = permit;
            work()
        })
        .await
        .map_err(|_| Unavailable)
    }
    pub(crate) fn stats(&self) -> HashStats {
        HashStats {
            limit: self.limit,
            in_use: self.limit.saturating_sub(self.slots.available_permits()),
            waiting: self.waiting.load(Ordering::Relaxed),
            started: self.started.load(Ordering::Relaxed),
            waited: Duration::from_micros(self.waited_micros.load(Ordering::Relaxed)),
        }
    }
}

/// Process-wide hashing load for the metrics endpoint.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HashStats {
    pub limit: usize,
    pub in_use: usize,
    pub waiting: usize,
    /// Computations that got a permit since the process started.
    pub started: u64,
    /// Total time those computations spent queued.
    pub waited: Duration,
}

static GATE: OnceLock<HashGate> = OnceLock::new();

/// The one gate for all Argon2 work in this process. Processes that never call
/// [`configure`] read the same setting on first use.
pub(crate) fn gate() -> &'static HashGate {
    GATE.get_or_init(|| {
        HashGate::new(
            concurrency(|key| std::env::var_os(key)).unwrap_or_else(|_| default_concurrency()),
        )
    })
}
/// Validates the setting at startup and returns the bound in force.
pub fn configure() -> Result<usize, InvalidConcurrency> {
    let limit = concurrency(|key| std::env::var_os(key))?;
    Ok(GATE.get_or_init(|| HashGate::new(limit)).limit)
}
pub fn hash_stats() -> HashStats {
    gate().stats()
}
/// Runs a closure that computes one or more Argon2 values under the process bound.
pub async fn run_blocking<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, Unavailable> {
    gate().run(work).await
}
pub async fn hash_blocking(password: String) -> Result<String, Unavailable> {
    run_blocking(move || hash(&password))
        .await?
        .map_err(|_| Unavailable)
}
pub async fn verify_blocking(password: String, stored: String) -> Result<bool, Unavailable> {
    run_blocking(move || verify(&password, &stored)).await
}
/// OWASP minimum Argon2id profile: 19 MiB, two iterations, one lane.
#[derive(Debug, Clone, Copy)]
pub struct PasswordConfig {
    pub memory_kib: u32,
    pub iterations: u32,
    pub parallelism: u32,
}
impl Default for PasswordConfig {
    fn default() -> Self {
        Self {
            memory_kib: 19456,
            iterations: 2,
            parallelism: 1,
        }
    }
}
impl PasswordConfig {
    fn engine(self, length: usize) -> Result<Argon2<'static>, String> {
        let params = Params::new(
            self.memory_kib,
            self.iterations,
            self.parallelism,
            Some(length),
        )
        .map_err(|e| e.to_string())?;
        Ok(Argon2::new(Algorithm::Argon2id, Version::V0x13, params))
    }
    pub fn hash(self, password: &str) -> Result<String, String> {
        self.hash_with_length(password, 32)
    }
    pub(crate) fn hash_with_length(self, password: &str, length: usize) -> Result<String, String> {
        let mut salt = [0u8; 16];
        getrandom::fill(&mut salt).map_err(|_| "secure randomness unavailable".to_owned())?;
        self.engine(length)?
            .hash_password_with_salt(password.as_bytes(), &salt)
            .map(|h| h.to_string())
            .map_err(|e| e.to_string())
    }
    // A different profile (including PHP's stronger default) is not necessarily
    // due for replacement. Preserve every stronger parameter when upgrading.
    fn replacement(self, hash: &str) -> Option<(Self, usize, bool)> {
        let h = PasswordHash::new(hash).ok()?;
        if h.algorithm.as_str() != "argon2id" || h.version.is_some_and(|v| v > 19) {
            return None;
        }
        let memory = h.params.get_decimal("m")?;
        let iterations = h.params.get_decimal("t")?;
        let lanes = h.params.get_decimal("p")?;
        let length = h.hash?.len();
        let due = memory < self.memory_kib
            || iterations < self.iterations
            || lanes < self.parallelism
            || length < 32
            || h.version != Some(19);
        Some((
            Self {
                memory_kib: self.memory_kib.max(memory),
                iterations: self.iterations.max(iterations),
                parallelism: self.parallelism.max(lanes),
            },
            length.max(32),
            due,
        ))
    }

    pub(crate) fn upgrade(self, hash: &str) -> Option<(Self, usize)> {
        let (config, length, due) = self.replacement(hash)?;
        due.then_some((config, length))
    }

    pub(crate) fn reset(self, hash: &str, password: &str) -> Result<String, String> {
        let (config, length, _) = self.replacement(hash).unwrap_or((self, 32, false));
        config.hash_with_length(password, length)
    }

    pub fn needs_rehash(self, hash: &str) -> bool {
        let Ok(h) = PasswordHash::new(hash) else {
            return true;
        };
        h.algorithm.as_str() != "argon2id"
            || h.version != Some(19)
            || h.params.get_decimal("m") != Some(self.memory_kib)
            || h.params.get_decimal("t") != Some(self.iterations)
            || h.params.get_decimal("p") != Some(self.parallelism)
            || h.hash.is_none_or(|v| v.len() != 32)
    }
}
pub fn valid(password: &str) -> bool {
    password.chars().count() >= 10 && password.len() <= 256
}
/// Synchronous; asynchronous callers use [`hash_blocking`].
pub fn hash(password: &str) -> Result<String, String> {
    PasswordConfig::default().hash(password)
}
/// Synchronous; asynchronous callers use [`verify_blocking`].
pub fn verify(password: &str, hash: &str) -> bool {
    let Ok(hash) = PasswordHash::new(hash) else {
        return false;
    };
    hash.algorithm.as_str() == "argon2id"
        && Argon2::default()
            .verify_password(password.as_bytes(), &hash)
            .is_ok()
}
pub fn needs_rehash(hash: &str) -> bool {
    PasswordConfig::default().needs_rehash(hash)
}

#[cfg(test)]
mod tests {
    use super::{needs_rehash, verify};

    #[test]
    fn sign_in_upgrade_preserves_stronger_parameters() -> Result<(), String> {
        let policy = super::PasswordConfig::default();
        let current = super::hash("profile test")?;
        assert!(policy.upgrade(&current).is_none());
        assert!(policy.upgrade("invalid").is_none());
        for stronger in ["m=65536,t=4,p=1", "m=19456,t=2,p=2"] {
            assert!(
                policy
                    .upgrade(&current.replace("m=19456,t=2,p=1", stronger))
                    .is_none()
            );
        }
        let long = policy.hash_with_length("test", 48)?;
        let reset = policy.reset(&long, "another password")?;
        assert!(verify("another password", &reset));
        assert_eq!(
            policy.replacement(&reset).map(|(_, length, _)| length),
            Some(48)
        );
        let mixed = current.replace("m=19456,t=2,p=1", "m=32768,t=1,p=2");
        let (upgrade, _) = policy.upgrade(&mixed).ok_or("iteration upgrade")?;
        assert_eq!(
            (upgrade.memory_kib, upgrade.iterations, upgrade.parallelism),
            (32768, 2, 2)
        );
        Ok(())
    }

    #[test]
    fn argon2_05_hash_verifies_without_rehash() {
        // Generated by the default password policy with argon2 0.5.3.
        let hash = "$argon2id$v=19$m=19456,t=2,p=1$qeKJfqQ34BdQX06QCyi/ug$tYkKIyTpG5wtCSO2EBuzx1EL98nXQlup2Hy2BDcBu2E";
        assert!(verify("legacy-password", hash));
        assert!(!verify("wrong-password", hash));
        assert!(!needs_rehash(hash));
    }
}

#[cfg(test)]
#[path = "password_gate_tests.rs"]
pub(crate) mod gate_tests;
