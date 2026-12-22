//! Reserved signing ranges: parallel signatures, shared custody writes, crashes
//! and emergency revocation. Custody stays in memory and can stall or fail.
use super::*;
use crate::keys::{Cause, CauseKind, KeyError, KeyState, PublicKey, Settings};
use std::{
    collections::BTreeSet,
    sync::{Condvar, MutexGuard, PoisonError},
};
use tokio::{sync::Barrier, task::JoinSet};
use zeroize::Zeroizing;

type TestResult = Result<(), Box<dyn std::error::Error>>;
/// The issuer clock of every request; `TrustSnapshot` compares against it.
const NOW: u64 = 1_000_000;
const TTL: u64 = 20;
const BURST: usize = 32;
/// Provisioning: create, generate and activate.
const SETUP_WRITES: usize = 3;
const OVERLAP: u64 = 7;
/// Upper bound of a wait that a correct signer ends by an event.
const PATIENCE: Duration = Duration::from_secs(10);
/// A call that must not wait for the disk returns long before this.
const PROMPT: Duration = Duration::from_secs(2);

#[derive(Default)]
struct Contents {
    durable: Option<Zeroizing<Vec<u8>>>,
    started: usize,
    stalled: bool,
    failing: bool,
}
/// In-memory custody. A write is counted when it starts and durable only when
/// it returns.
#[derive(Clone, Default)]
struct Disk(Arc<(Mutex<Contents>, Condvar)>);
impl fmt::Debug for Disk {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Disk([redacted])")
    }
}
impl Disk {
    fn contents(&self) -> MutexGuard<'_, Contents> {
        self.0.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
    fn writes(&self) -> usize {
        self.contents().started
    }
    fn stall(&self) {
        self.contents().stalled = true;
    }
    fn resume(&self) {
        self.contents().stalled = false;
        self.0.1.notify_all();
    }
    fn fail(&self) {
        self.contents().failing = true;
        self.resume();
    }
    /// Waits until write number `count` has started.
    async fn started(&self, count: usize) -> TestResult {
        let disk = self.clone();
        let started = tokio::task::spawn_blocking(move || {
            let (contents, _) = disk
                .0
                .1
                .wait_timeout_while(disk.contents(), PATIENCE, |c| c.started < count)
                .unwrap_or_else(PoisonError::into_inner);
            contents.started
        })
        .await?;
        assert_eq!(started, count, "custody writes started");
        Ok(())
    }
    /// What a new process finds after this one stopped right now.
    fn crash(&self) -> Self {
        let disk = Self::default();
        disk.contents().durable = self.contents().durable.clone();
        disk
    }
}
impl KeyStorage for Disk {
    fn load(&self) -> Result<Option<Zeroizing<Vec<u8>>>, KeyError> {
        Ok(self.contents().durable.clone())
    }
    fn save(&self, plaintext: &[u8]) -> Result<(), KeyError> {
        let mut contents = self.contents();
        contents.started += 1;
        self.0.1.notify_all();
        let (mut contents, wait) = self
            .0
            .1
            .wait_timeout_while(contents, PATIENCE, |c| c.stalled)
            .unwrap_or_else(PoisonError::into_inner);
        if wait.timed_out() || contents.failing {
            return Err(KeyError::Unavailable(Cause::new(CauseKind::Storage)));
        }
        contents.durable = Some(Zeroizing::new(plaintext.to_vec()));
        Ok(())
    }
}

fn settings() -> Settings {
    Settings {
        enabled: true,
        key_purpose: "fresh_entry".into(),
        clock_uncertainty_seconds: 2,
    }
}
fn trust(now: u64, trusted: &[&PublicKey]) -> Result<TrustSnapshot, KeyError> {
    TrustSnapshot::fixed(&settings(), now, trusted)
}
type Signer = Arc<KeyringSigner<Disk>>;
/// Replaces the cached §9.2 self-check, as a registry refresh would.
fn observe(signer: &Signer, snapshot: TrustSnapshot) -> Result<(), Error> {
    *signer.trust.lock().map_err(|_| Error::Unavailable)? = Some((Instant::now(), snapshot));
    Ok(())
}
/// An issuer process over the custody on `disk`, trusting `key`. Its registry
/// points nowhere: a signature must not need the database.
fn issuer(disk: &Disk, key: &PublicKey) -> Result<Signer, Box<dyn std::error::Error>> {
    let registry = PublicTrustRegistry::new(
        oteryn_db::lazy_pool("postgres://127.0.0.1:1/unreachable")?,
        settings(),
        std::env::temp_dir(),
    )?;
    let ring = Keyring::open(settings(), disk.clone())?;
    let signer = Arc::new(KeyringSigner::new(ring, registry));
    observe(&signer, trust(NOW, &[key])?)?;
    Ok(signer)
}
fn provision() -> Result<(Disk, PublicKey, Signer), Box<dyn std::error::Error>> {
    let disk = Disk::default();
    let mut ring = Keyring::create(settings(), disk.clone())?;
    let key = ring.generate_next("active")?;
    ring.activate("active", NOW, &trust(NOW, &[&key])?)?;
    drop(ring);
    assert_eq!(disk.writes(), SETUP_WRITES);
    let signer = issuer(&disk, &key)?;
    Ok((disk, key, signer))
}
fn payload(id: usize, exp: u64) -> String {
    format!(r#"{{"exp":{exp},"jti":"{id}"}}"#)
}
async fn sign(signer: &Signer, id: usize, now: u64, ttl: u64) -> Result<String, Error> {
    signer
        .sign_async(payload(id, now + ttl).as_bytes(), now + ttl, now)
        .await
}
/// `count` requests for the same expiry, released together.
fn burst(signer: &Signer, count: usize, now: u64) -> JoinSet<Result<String, Error>> {
    let barrier = Arc::new(Barrier::new(count));
    let mut requests = JoinSet::new();
    for id in 0..count {
        let (signer, barrier) = (signer.clone(), barrier.clone());
        requests.spawn(async move {
            barrier.wait().await;
            sign(&signer, id, now, TTL).await
        });
    }
    requests
}
/// The signing input of `token`, after checking its signature.
fn input<'a>(key: &PublicKey, token: &'a str) -> Result<&'a str, Box<dyn std::error::Error>> {
    let (input, signature) = token.rsplit_once('.').ok_or("missing signature")?;
    let public: [u8; 32] = URL_SAFE_NO_PAD
        .decode(&key.public_key)?
        .try_into()
        .map_err(|_| "public key length")?;
    keys::verify(
        public,
        input.as_bytes(),
        &URL_SAFE_NO_PAD.decode(signature)?,
    )?;
    Ok(input)
}
async fn all(
    key: &PublicKey,
    requests: JoinSet<Result<String, Error>>,
) -> Result<BTreeSet<String>, Box<dyn std::error::Error>> {
    let mut tokens = BTreeSet::new();
    for token in requests.join_all().await {
        let token = token?;
        input(key, &token)?;
        tokens.insert(token);
    }
    Ok(tokens)
}
/// The `last_expiry` a new process loads from `disk`, read through the public
/// retirement boundary of the rotated key.
fn loaded_expiry(disk: &Disk, key: &PublicKey) -> Result<u64, KeyError> {
    let mut ring = Keyring::open(settings(), disk.crash())?;
    let next = ring.generate_next("next")?;
    ring.activate("next", NOW, &trust(NOW, &[key, &next])?)?;
    Ok(ring.retire_after("active")? - OVERLAP)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_exhausted_range_is_renewed_once_and_signs_nothing_before_it_is_durable() -> TestResult {
    let (disk, key, signer) = provision()?;
    disk.stall();
    let mut requests = burst(&signer, BURST, NOW);
    disk.started(SETUP_WRITES + 1).await?;
    // The write is in progress, so no request may have an answer yet.
    assert!(
        tokio::time::timeout(Duration::from_millis(250), requests.join_next())
            .await
            .is_err(),
        "a signature left before its expiry was durable"
    );
    assert_eq!(loaded_expiry(&disk, &key)?, 0);
    disk.resume();
    assert_eq!(all(&key, requests).await?.len(), BURST);
    assert_eq!(disk.writes(), SETUP_WRITES + 1);
    assert_eq!(loaded_expiry(&disk, &key)?, NOW + TTL + RESERVE_SECONDS);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_trust_refresh_during_the_write_does_not_refuse_the_waiting_request() -> TestResult {
    // One second passed for the registry while the request waited.
    let (disk, key, signer) = provision()?;
    disk.stall();
    let mut requests = burst(&signer, 1, NOW);
    disk.started(SETUP_WRITES + 1).await?;
    observe(&signer, trust(NOW + 1, &[&key])?)?;
    disk.resume();
    let token = requests.join_next().await.ok_or("request")???;
    input(&key, &token)?;

    // The shortest grant life is counted from the request, not from the refresh.
    let (disk, key, signer) = provision()?;
    disk.stall();
    let waiting = {
        let signer = signer.clone();
        tokio::spawn(async move { sign(&signer, 0, NOW, 5).await })
    };
    disk.started(SETUP_WRITES + 1).await?;
    observe(&signer, trust(NOW + 1, &[&key])?)?;
    disk.resume();
    input(&key, &waiting.await??)?;

    // A snapshot from further ahead than the wait explains is refused as before.
    let (disk, key, signer) = provision()?;
    disk.stall();
    let mut requests = burst(&signer, 1, NOW);
    disk.started(SETUP_WRITES + 1).await?;
    observe(&signer, trust(NOW + PATIENCE.as_secs() + 5, &[&key])?)?;
    disk.resume();
    let refused = requests.join_next().await.ok_or("request")??;
    assert_eq!(refused, Err(Error::Unavailable));

    // So is a key that lost its trust during the wait.
    let (disk, _, signer) = provision()?;
    disk.stall();
    let mut requests = burst(&signer, 1, NOW);
    disk.started(SETUP_WRITES + 1).await?;
    observe(&signer, trust(NOW + 1, &[])?)?;
    disk.resume();
    let refused = requests.join_next().await.ok_or("request")??;
    assert_eq!(refused, Err(Error::Unavailable));
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_cancelled_request_leaves_its_write_to_the_next_one() -> TestResult {
    let (disk, key, signer) = provision()?;
    disk.stall();
    let mut cancelled = burst(&signer, 1, NOW);
    disk.started(SETUP_WRITES + 1).await?;
    cancelled.shutdown().await;
    let waiting = burst(&signer, BURST, NOW);
    disk.resume();
    assert_eq!(all(&key, waiting).await?.len(), BURST);
    assert_eq!(disk.writes(), SETUP_WRITES + 1);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn signatures_inside_the_range_need_no_write_or_custody_lock() -> TestResult {
    let (disk, key, signer) = provision()?;
    sign(&signer, BURST, NOW, TTL).await?;
    let held = signer.ring.clone();
    let writes = disk.writes();
    // One full grant life after the write, with every custody lock taken.
    let later = NOW + keys::MAX_GRANT_SECONDS;
    observe(&signer, trust(later, &[&key])?)?;
    let permit = signer.storage_gate.clone().acquire_owned().await?;
    let (locked, ready) = tokio::sync::oneshot::channel();
    let (release, released) = std::sync::mpsc::channel::<()>();
    let holder = tokio::task::spawn_blocking(move || {
        let _ring = held.lock();
        let _ = locked.send(());
        let _ = released.recv_timeout(PATIENCE);
    });
    ready.await?;
    let tokens = tokio::time::timeout(PROMPT, all(&key, burst(&signer, BURST, later))).await??;
    assert_eq!(tokens.len(), BURST);
    let _ = release.send(());
    holder.await?;
    drop(permit);
    // The whole burst fits, so it did not even ask for a renewal.
    assert_eq!(disk.writes(), writes);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stalled_renewal_does_not_stop_signatures_inside_the_range() -> TestResult {
    let (disk, key, signer) = provision()?;
    sign(&signer, 0, NOW, TTL).await?;
    disk.stall();
    // The first second in which less than one grant life is left.
    let later = NOW + RESERVE_SECONDS - RENEW_BELOW_SECONDS + 1;
    observe(&signer, trust(later, &[&key])?)?;
    let tokens = tokio::time::timeout(PROMPT, all(&key, burst(&signer, BURST, later))).await??;
    assert_eq!(tokens.len(), BURST);
    disk.started(SETUP_WRITES + 2).await?;
    // The last second of the range still signs next to the stalled write.
    let last = NOW + RESERVE_SECONDS;
    observe(&signer, trust(last, &[&key])?)?;
    let token = tokio::time::timeout(PROMPT, sign(&signer, 1, last, TTL)).await??;
    let input = input(&key, &token)?;
    assert_eq!(signer.resign_async(input, last + TTL, last).await?, token);
    assert_eq!(disk.writes(), SETUP_WRITES + 2, "one renewal at a time");
    disk.resume();
    drop(signer.storage_gate.acquire().await?);
    assert_eq!(loaded_expiry(&disk, &key)?, later + TTL + RESERVE_SECONDS);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_failed_write_refuses_every_signature_until_restart() -> TestResult {
    // On demand: every waiting request is refused after the one write.
    let (disk, _, signer) = provision()?;
    disk.fail();
    for refused in burst(&signer, BURST, NOW).join_all().await {
        assert_eq!(refused, Err(Error::Unavailable));
    }
    assert_eq!(disk.writes(), SETUP_WRITES + 1);

    // In the background: the range that was durable before is refused too.
    let (disk, key, signer) = provision()?;
    let first = sign(&signer, 0, NOW, keys::MAX_GRANT_SECONDS).await?;
    disk.stall();
    let later = NOW + RESERVE_SECONDS;
    observe(&signer, trust(later, &[&key])?)?;
    let token = sign(&signer, 1, later, TTL).await?;
    disk.started(SETUP_WRITES + 2).await?;
    disk.fail();
    drop(signer.storage_gate.acquire().await?);
    assert_eq!(
        sign(&signer, 2, later, TTL).await,
        Err(Error::Unavailable),
        "poisoned custody must not sign"
    );
    let signed = input(&key, &token)?;
    assert_eq!(
        signer.resign_async(signed, later + TTL, later).await,
        Err(Error::ReconciliationRequired)
    );
    assert_eq!(disk.writes(), SETUP_WRITES + 2);

    // The earlier bound covers what had left, and a restart signs again.
    let restarted = disk.crash();
    assert!(loaded_expiry(&restarted, &key)? >= later + TTL);
    input(&key, &first)?;
    let signer = issuer(&restarted, &key)?;
    observe(&signer, trust(later, &[&key])?)?;
    assert_eq!(
        signer.resign_async(signed, later + TTL, later).await?,
        token
    );
    sign(&signer, 2, later, TTL).await?;
    Ok(())
}

/// Issues two bursts, the second at the end of the first range so that a renewal
/// starts, and returns the latest issued expiry.
async fn issue_until_renewal(
    signer: &Signer,
    key: &PublicKey,
) -> Result<u64, Box<dyn std::error::Error>> {
    all(key, burst(signer, BURST, NOW)).await?;
    let later = NOW + RESERVE_SECONDS;
    observe(signer, trust(later, &[key])?)?;
    all(key, burst(signer, BURST, later)).await?;
    Ok(later + TTL)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_crash_loads_a_bound_beyond_every_issued_grant() -> TestResult {
    // Before any renewal, without a shutdown step.
    let (disk, key, signer) = provision()?;
    all(&key, burst(&signer, BURST, NOW)).await?;
    let crashed = disk.crash();
    drop(signer);
    assert!(loaded_expiry(&crashed, &key)? >= NOW + TTL);

    // In the middle of a renewal write: only the previous bound is durable.
    let (disk, key, signer) = provision()?;
    all(&key, burst(&signer, BURST, NOW)).await?;
    disk.stall();
    let issued = issue_until_renewal(&signer, &key).await?;
    disk.started(SETUP_WRITES + 2).await?;
    let crashed = disk.crash();
    let bound = loaded_expiry(&crashed, &key)?;
    assert_eq!(bound, NOW + TTL + RESERVE_SECONDS);
    assert!(bound >= issued);

    // Right after that write became durable.
    disk.resume();
    drop(signer.storage_gate.acquire().await?);
    let crashed = disk.crash();
    drop(signer);
    let bound = loaded_expiry(&crashed, &key)?;
    assert_eq!(bound, issued + RESERVE_SECONDS);

    // The next process confirms its custody with one write before it signs.
    let restarted = issuer(&crashed, &key)?;
    assert_eq!(crashed.writes(), 0);
    all(&key, burst(&restarted, BURST, NOW)).await?;
    assert_eq!(crashed.writes(), 1);
    assert!(loaded_expiry(&crashed, &key)? >= bound);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_emergency_waits_for_neither_the_range_nor_a_renewal() -> TestResult {
    let (disk, key, signer) = provision()?;
    let token = sign(&signer, 0, NOW, TTL).await?;
    disk.stall();
    let later = NOW + RESERVE_SECONDS;
    observe(&signer, trust(later, &[&key])?)?;
    let live = sign(&signer, 1, later, TTL).await?;
    disk.started(SETUP_WRITES + 2).await?;

    // The registry no longer trusts the key, while the disk still works and the
    // reserved range would cover the request.
    observe(&signer, trust(later, &[])?)?;
    let refused = tokio::time::timeout(PROMPT, sign(&signer, 2, later, TTL)).await?;
    assert_eq!(refused, Err(Error::Unavailable));
    let live = input(&key, &live)?;
    let refused =
        tokio::time::timeout(PROMPT, signer.resign_async(live, later + TTL, later)).await?;
    assert_eq!(refused, Err(Error::ReconciliationRequired));
    assert_eq!(disk.writes(), SETUP_WRITES + 2);
    input(&key, &token)?;
    disk.resume();
    drop(signer.storage_gate.acquire().await?);
    drop(signer);

    // Custody destroys the seed at once in an emergency, far inside the range.
    assert!(loaded_expiry(&disk, &key)? > later + TTL);
    let mut ring = Keyring::open(settings(), disk.clone())?;
    let next = ring.generate_next("next")?;
    ring.activate("next", later, &trust(later, &[&key, &next])?)?;
    let revoked = trust(later, &[&next])?;
    assert_eq!(
        ring.retire("active", later, &revoked, false),
        Err(KeyError::TooEarly)
    );
    ring.retire("active", later, &revoked, true)?;
    assert_eq!(ring.state("active"), Some(KeyState::Retired));
    // Even a snapshot that still trusts the key cannot make it sign again.
    let stale = trust(later, &[&key, &next])?;
    assert_eq!(
        ring.resign("active", live.as_bytes(), later + TTL, later, &stale),
        Err(KeyError::InvalidState)
    );
    Ok(())
}

#[tokio::test]
async fn a_lost_self_check_stops_signing_inside_the_range() -> TestResult {
    let (disk, key, signer) = provision()?;
    let token = sign(&signer, 0, NOW, TTL).await?;
    let signed = input(&key, &token)?;
    let old = Instant::now()
        .checked_sub(TRUST_REFRESH * 2 + Duration::from_millis(1))
        .ok_or("host uptime")?;
    *signer.trust.lock().map_err(|_| Error::Unavailable)? = Some((old, trust(NOW, &[&key])?));
    assert_eq!(sign(&signer, 1, NOW, TTL).await, Err(Error::Unavailable));
    assert_eq!(
        signer.resign_async(signed, NOW + TTL, NOW).await,
        Err(Error::ReconciliationRequired)
    );
    // A snapshot past its own five second bound is refused as well.
    observe(&signer, trust(NOW, &[&key])?)?;
    assert_eq!(
        sign(&signer, 1, NOW + 5, TTL).await,
        Err(Error::Unavailable)
    );
    assert_eq!(disk.writes(), SETUP_WRITES + 1);
    Ok(())
}

#[tokio::test]
async fn retirement_waits_for_the_reserved_range_and_no_longer() -> TestResult {
    let (disk, key, signer) = provision()?;
    sign(&signer, 0, NOW, TTL).await?;
    drop(signer);
    let mut ring = Keyring::open(settings(), disk)?;
    let next = ring.generate_next("next")?;
    ring.activate("next", NOW, &trust(NOW, &[&key, &next])?)?;
    let boundary = ring.retire_after("active")?;
    assert_eq!(boundary, NOW + TTL + RESERVE_SECONDS + OVERLAP);
    let revoked = |now| trust(now, &[&next]);
    assert_eq!(
        ring.retire("active", boundary - 1, &revoked(boundary - 1)?, false),
        Err(KeyError::TooEarly)
    );
    ring.retire("active", boundary, &revoked(boundary)?, false)?;
    assert_eq!(ring.state("active"), Some(KeyState::Retired));
    Ok(())
}

#[tokio::test]
async fn re_signing_honours_the_signed_expiry_not_the_reserved_one() -> TestResult {
    let (disk, key, signer) = provision()?;
    let token = sign(&signer, 0, NOW, TTL).await?;
    let signed = input(&key, &token)?;
    // A stored attempt may have been cut short, never prolonged.
    for expires_at in [NOW + TTL, NOW + 1] {
        assert_eq!(signer.resign_async(signed, expires_at, NOW).await?, token);
    }
    let (header, _) = signed.split_once('.').ok_or("missing payload")?;
    let forged = |payload: &str| format!("{header}.{}", URL_SAFE_NO_PAD.encode(payload));
    let too_long = NOW + keys::MAX_GRANT_SECONDS + 1;
    for (input, expires_at) in [
        (signed.to_owned(), NOW + TTL + 1),
        (signed.to_owned(), NOW),
        (forged("{}"), NOW + TTL),
        (forged(&payload(0, too_long)), NOW + TTL),
    ] {
        assert_eq!(
            signer.resign_async(&input, expires_at, NOW).await,
            Err(Error::ReconciliationRequired)
        );
    }
    assert_eq!(disk.writes(), SETUP_WRITES + 1);
    Ok(())
}

#[tokio::test]
async fn a_refused_request_reserves_nothing() -> TestResult {
    let (disk, key, signer) = provision()?;
    for ttl in [4, keys::MAX_GRANT_SECONDS + 1] {
        assert_eq!(sign(&signer, 0, NOW, ttl).await, Err(Error::Unavailable));
    }
    observe(&signer, trust(NOW, &[])?)?;
    assert_eq!(sign(&signer, 0, NOW, TTL).await, Err(Error::Unavailable));
    assert_eq!(disk.writes(), SETUP_WRITES);
    assert_eq!(loaded_expiry(&disk, &key)?, 0);
    Ok(())
}
