//! The bound on Argon2 work, on injected gates so tests share no process state.
use super::*;
use std::sync::mpsc;
pub(crate) type TestResult = Result<(), Box<dyn std::error::Error>>;

/// Work that reports its start and then runs until the test releases it.
pub(crate) struct Held {
    pub(crate) started: tokio::sync::mpsc::UnboundedReceiver<()>,
    pub(crate) release: mpsc::Sender<()>,
}
pub(crate) fn held() -> (Held, impl FnOnce() + Send + 'static) {
    let (report, started) = tokio::sync::mpsc::unbounded_channel();
    let (release, wait) = mpsc::channel::<()>();
    (Held { started, release }, move || {
        let _ = report.send(());
        // A dropped sender also ends the work, so a failing test never hangs.
        let _ = wait.recv();
    })
}
pub(crate) async fn until(gate: &HashGate, state: impl Fn(HashStats) -> bool) -> TestResult {
    tokio::time::timeout(Duration::from_secs(10), async {
        while !state(gate.stats()) {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_burst_never_exceeds_the_bound_and_every_job_finishes() -> TestResult {
    const LIMIT: usize = 3;
    const JOBS: usize = 200;
    let gate = Arc::new(HashGate::new(LIMIT));
    let running = Arc::new(AtomicUsize::new(0));
    let peak = Arc::new(AtomicUsize::new(0));
    // Every worker of the first group waits for the others: the bound is reached,
    // not merely respected.
    let full = Arc::new(std::sync::Barrier::new(LIMIT));
    let mut jobs = tokio::task::JoinSet::new();
    for job in 0..JOBS {
        let (gate, running, peak, full) = (
            Arc::clone(&gate),
            Arc::clone(&running),
            Arc::clone(&peak),
            Arc::clone(&full),
        );
        jobs.spawn(async move {
            gate.run(move || {
                let now = running.fetch_add(1, Ordering::SeqCst) + 1;
                peak.fetch_max(now, Ordering::SeqCst);
                // JOBS - JOBS % LIMIT jobs form complete groups; the rest pass through.
                if job < JOBS - JOBS % LIMIT {
                    full.wait();
                }
                running.fetch_sub(1, Ordering::SeqCst);
                job
            })
            .await
        });
    }
    let mut finished = std::collections::BTreeSet::new();
    while let Some(job) = tokio::time::timeout(Duration::from_secs(30), jobs.join_next()).await? {
        finished.insert(job??);
    }
    assert_eq!(finished, (0..JOBS).collect());
    assert_eq!(peak.load(Ordering::SeqCst), LIMIT);
    let stats = gate.stats();
    assert_eq!((stats.limit, stats.in_use, stats.waiting), (LIMIT, 0, 0));
    assert_eq!(stats.started, u64::try_from(JOBS)?);
    Ok(())
}

#[tokio::test]
async fn a_dropped_request_keeps_its_permit_until_the_work_ends() -> TestResult {
    let gate = Arc::new(HashGate::new(1));
    let (mut held, work) = held();
    let request = tokio::spawn({
        let gate = Arc::clone(&gate);
        async move { gate.run(work).await }
    });
    held.started.recv().await.ok_or("work did not start")?;
    request.abort();
    assert!(request.await.is_err_and(|error| error.is_cancelled()));
    assert_eq!(gate.stats().in_use, 1);

    let next = tokio::spawn({
        let gate = Arc::clone(&gate);
        async move { gate.run(|| ()).await }
    });
    until(&gate, |stats| stats.waiting == 1).await?;
    assert_eq!(gate.stats().started, 1);
    held.release.send(())?;
    tokio::time::timeout(Duration::from_secs(10), next).await???;
    assert_eq!(gate.stats().in_use, 0);
    Ok(())
}

#[tokio::test]
async fn a_dropped_waiter_leaves_the_queue_without_taking_a_permit() -> TestResult {
    let gate = Arc::new(HashGate::new(1));
    let (mut held, work) = held();
    let running = tokio::spawn({
        let gate = Arc::clone(&gate);
        async move { gate.run(work).await }
    });
    held.started.recv().await.ok_or("work did not start")?;
    let waiter = tokio::spawn({
        let gate = Arc::clone(&gate);
        async move { gate.run(|| ()).await }
    });
    until(&gate, |stats| stats.waiting == 1).await?;
    waiter.abort();
    assert!(waiter.await.is_err_and(|error| error.is_cancelled()));
    assert_eq!(gate.stats().waiting, 0);
    held.release.send(())?;
    running.await??;
    assert_eq!(gate.stats().in_use, 0);
    assert_eq!(gate.stats().started, 1);
    Ok(())
}

#[tokio::test]
async fn failed_work_reports_unavailable_and_returns_its_permit() -> TestResult {
    let gate = HashGate::new(1);
    let failed = gate
        .run::<()>(|| std::panic::resume_unwind(Box::new("worker failed")))
        .await;
    assert!(failed.is_err());
    assert_eq!(gate.run(|| 7).await?, 7);
    assert_eq!(gate.stats().in_use, 0);
    Ok(())
}

#[test]
fn concurrency_defaults_to_the_machine_and_refuses_bad_values() {
    let parse = |value: &str| concurrency(|_| Some(value.into()));
    let cores = std::thread::available_parallelism().map_or(1, std::num::NonZeroUsize::get);
    let default = concurrency(|_| None);
    assert_eq!(default, Ok(cores.clamp(2, MAX_CONCURRENCY)));
    assert_eq!(parse("1"), Ok(1));
    assert_eq!(parse("12"), Ok(12));
    assert_eq!(parse(&MAX_CONCURRENCY.to_string()), Ok(MAX_CONCURRENCY));
    for bad in ["", "0", "-1", " 4", "4.0", "all"] {
        assert_eq!(parse(bad), Err(InvalidConcurrency), "{bad:?}");
    }
    let above = (MAX_CONCURRENCY + 1).to_string();
    assert_eq!(parse(&above), Err(InvalidConcurrency));
    assert!(InvalidConcurrency.to_string().contains(CONCURRENCY_KEY));
}

#[tokio::test]
async fn hashing_and_verifying_use_the_process_gate() -> TestResult {
    let before = hash_stats().started;
    let stored = hash_blocking("bounded password".into()).await?;
    assert!(verify_blocking("bounded password".into(), stored.clone()).await?);
    assert!(!verify_blocking("another password".into(), stored).await?);
    assert!(hash_stats().started >= before + 3);
    Ok(())
}
