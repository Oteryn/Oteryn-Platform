//! Counters of the login limits measurement. Measurement branch only, never merged.
use std::{
    collections::BTreeMap,
    fmt::Write,
    future::{Future, poll_fn},
    sync::{
        Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use rustix::time::{ClockId, clock_gettime};

/// The source commit of this binary.
pub const BUILD: &str = match option_env!("GITHUB_SHA") {
    Some(commit) => commit,
    None => "local",
};

/// Four wall time buckets per power of two microseconds, up to minutes.
const BUCKETS: usize = 112;

fn cpu_ns(clock: ClockId) -> u64 {
    let time = clock_gettime(clock);
    u64::try_from(time.tv_sec).unwrap_or(0) * 1_000_000_000
        + u64::try_from(time.tv_nsec).unwrap_or(0)
}

fn nanos(time: Duration) -> u64 {
    u64::try_from(time.as_nanos()).unwrap_or(u64::MAX)
}

/// One step of a login: how often it ran, its elapsed time and its own CPU time.
#[derive(Debug)]
pub struct Phase {
    count: AtomicU64,
    wall_ns: AtomicU64,
    cpu_ns: AtomicU64,
    buckets: [AtomicU64; BUCKETS],
}

impl Phase {
    const fn new() -> Self {
        Self {
            count: AtomicU64::new(0),
            wall_ns: AtomicU64::new(0),
            cpu_ns: AtomicU64::new(0),
            buckets: [const { AtomicU64::new(0) }; BUCKETS],
        }
    }

    fn add(&self, wall: Duration, cpu: u64) {
        let micros = wall.as_micros().max(1) as f64;
        let bucket = ((micros.log2() * 4.0) as usize).min(BUCKETS - 1);
        self.count.fetch_add(1, Ordering::Relaxed);
        self.wall_ns.fetch_add(nanos(wall), Ordering::Relaxed);
        self.cpu_ns.fetch_add(cpu, Ordering::Relaxed);
        self.buckets[bucket].fetch_add(1, Ordering::Relaxed);
    }

    /// Records a wait that has no CPU work of its own.
    pub fn waited(&self, wall: Duration) {
        self.add(wall, 0);
    }

    /// Runs CPU work on this thread.
    pub fn work<T>(&self, work: impl FnOnce() -> T) -> T {
        let started = Instant::now();
        let from = cpu_ns(ClockId::ThreadCPUTime);
        let result = work();
        let cpu = cpu_ns(ClockId::ThreadCPUTime).saturating_sub(from);
        self.add(started.elapsed(), cpu);
        result
    }

    /// Awaits a future; its CPU time is the CPU time of its polls.
    pub async fn watch<T>(&self, future: impl Future<Output = T>) -> T {
        let (result, wall, cpu) = timed(future).await;
        self.add(wall, cpu);
        result
    }

    fn write(&self, output: &mut String) {
        let _ = write!(
            output,
            "{{\"count\":{},\"wallNs\":{},\"cpuNs\":{},\"buckets\":{{",
            self.count.load(Ordering::Relaxed),
            self.wall_ns.load(Ordering::Relaxed),
            self.cpu_ns.load(Ordering::Relaxed),
        );
        let mut comma = "";
        for (index, bucket) in self.buckets.iter().enumerate() {
            let count = bucket.load(Ordering::Relaxed);
            if count > 0 {
                let _ = write!(output, "{comma}\"{index}\":{count}");
                comma = ",";
            }
        }
        output.push_str("}}");
    }
}

/// The result of a future, its elapsed time and the CPU time of its polls.
pub async fn timed<T>(future: impl Future<Output = T>) -> (T, Duration, u64) {
    let started = Instant::now();
    let mut cpu = 0;
    let mut future = std::pin::pin!(future);
    let result = poll_fn(|context| {
        let from = cpu_ns(ClockId::ThreadCPUTime);
        let polled = future.as_mut().poll(context);
        cpu += cpu_ns(ClockId::ThreadCPUTime).saturating_sub(from);
        polled
    })
    .await;
    (result, started.elapsed(), cpu)
}

/// Password verification, on its blocking thread.
pub static HASH: Phase = Phase::new();
/// From asking for a verification until it starts, a wait for a slot included.
pub static HASH_START: Phase = Phase::new();
/// The wait for a hash slot. A build without slots never counts here.
pub static HASH_SLOT: Phase = Phase::new();
/// New hashes made by a sign-in.
pub static REHASH: Phase = Phase::new();
/// The whole admission request of the gateway.
pub static ADMISSION: Phase = Phase::new();
/// The wait for the connection that charges the budget.
pub static BUDGET_POOL: Phase = Phase::new();
/// Every charge: its number in the window, the server time at which it held the
/// row, and in microseconds its wait for the row, its whole statement and its
/// wait for a connection.
static CHARGES: Mutex<Vec<[i64; 5]>> = Mutex::new(Vec::new());

/// Records one charge of the shared budget row.
pub fn charge(count: i64, at_us: i64, locked_us: i64, statement: Duration, pool: Duration) {
    let micros = |time: Duration| i64::try_from(time.as_micros()).unwrap_or(i64::MAX);
    CHARGES
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .push([count, at_us, locked_us, micros(statement), micros(pool)]);
}

/// The connection slots of the device TLS listener.
pub static TLS_LIMIT: AtomicU64 = AtomicU64::new(0);
/// The most slots in use at once since the start of the process.
pub static TLS_PEAK: AtomicU64 = AtomicU64::new(0);
/// Connections that got a slot.
pub static TLS_ACCEPTED: AtomicU64 = AtomicU64::new(0);
/// Connections that were closed because no slot was free.
pub static TLS_DROPPED: AtomicU64 = AtomicU64::new(0);
/// Handshakes that failed or passed their deadline.
pub static TLS_HANDSHAKE_FAILED: AtomicU64 = AtomicU64::new(0);
/// Connections that reached the limit of their whole life.
pub static TLS_EXPIRED: AtomicU64 = AtomicU64::new(0);
/// How long a connection kept its slot.
pub static TLS_HELD: Phase = Phase::new();
/// The handshake, while the slot is taken.
pub static TLS_HANDSHAKE: Phase = Phase::new();

/// Records on drop how long a slot was taken.
#[derive(Debug)]
pub struct Slot(Instant);

impl Slot {
    /// Counts a connection that got a slot; `used` includes this one.
    pub fn taken(used: usize) -> Self {
        TLS_ACCEPTED.fetch_add(1, Ordering::Relaxed);
        TLS_PEAK.fetch_max(used as u64, Ordering::Relaxed);
        Self(Instant::now())
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        TLS_HELD.waited(self.0.elapsed());
    }
}
/// The trust check before a signature.
pub static TRUST: Phase = Phase::new();
/// The signature, waiting for its turn included. CPU of the async part only.
pub static SIGN: Phase = Phase::new();
/// The part of signing that runs on a blocking thread.
pub static SIGN_WORK: Phase = Phase::new();
/// The statement that stores the admission.
pub static INSERT: Phase = Phase::new();
/// The commit of the admission.
pub static COMMIT: Phase = Phase::new();
/// The wait for a database connection.
pub static CONNECTION: Phase = Phase::new();
/// Effective settings, 0 when the build has none.
pub static HASH_LIMIT: AtomicU64 = AtomicU64::new(0);
pub static CONNECTION_LIMIT: AtomicU64 = AtomicU64::new(0);

static ROUTES: Mutex<BTreeMap<String, Phase>> = Mutex::new(BTreeMap::new());

/// Records one HTTP request of the public or the internal listener.
pub fn route(method: &str, path: &str, wall: Duration, cpu: u64) {
    let mut routes = ROUTES.lock().unwrap_or_else(|error| error.into_inner());
    routes
        .entry(format!("{method} {path}"))
        .or_insert_with(Phase::new)
        .add(wall, cpu);
}

fn report() -> String {
    let mut output = format!(
        "{{\"build\":\"{BUILD}\",\"processCpuNs\":{},\"hashLimit\":{},\"connectionLimit\":{},\"tlsLimit\":{},\"tlsPeak\":{},\"counts\":{{\"tlsAccepted\":{},\"tlsDropped\":{},\"tlsHandshakeFailed\":{},\"tlsExpired\":{}}},\"phases\":{{",
        cpu_ns(ClockId::ProcessCPUTime),
        HASH_LIMIT.load(Ordering::Relaxed),
        CONNECTION_LIMIT.load(Ordering::Relaxed),
        TLS_LIMIT.load(Ordering::Relaxed),
        TLS_PEAK.load(Ordering::Relaxed),
        TLS_ACCEPTED.load(Ordering::Relaxed),
        TLS_DROPPED.load(Ordering::Relaxed),
        TLS_HANDSHAKE_FAILED.load(Ordering::Relaxed),
        TLS_EXPIRED.load(Ordering::Relaxed),
    );
    let phases = [
        ("hash", &HASH),
        ("hashStart", &HASH_START),
        ("hashSlot", &HASH_SLOT),
        ("rehash", &REHASH),
        ("admission", &ADMISSION),
        ("budgetPool", &BUDGET_POOL),
        ("tlsHeld", &TLS_HELD),
        ("tlsHandshake", &TLS_HANDSHAKE),
        ("trust", &TRUST),
        ("sign", &SIGN),
        ("signWork", &SIGN_WORK),
        ("insert", &INSERT),
        ("commit", &COMMIT),
        ("connection", &CONNECTION),
    ];
    let mut comma = "";
    for (name, phase) in phases {
        let _ = write!(output, "{comma}\"{name}\":");
        phase.write(&mut output);
        comma = ",";
    }
    output.push_str("},\"routes\":{");
    comma = "";
    let routes = ROUTES.lock().unwrap_or_else(|error| error.into_inner());
    for (name, phase) in routes.iter() {
        let _ = write!(output, "{comma}{name:?}:");
        phase.write(&mut output);
        comma = ",";
    }
    output.push_str("},\"charges\":[");
    comma = "";
    for charge in CHARGES
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .iter()
    {
        let _ = write!(output, "{comma}{charge:?}");
        comma = ",";
    }
    output.push_str("]}");
    output
}

/// Writes the counters of this role to a file five times a second when the
/// measurement asks for it. A file needs no listener, token or database.
pub fn start(role: Option<&str>) {
    let (Some(role @ ("serve" | "worker" | "gateway")), Ok(file)) =
        (role, std::env::var("OTERYN_BURST_FILE"))
    else {
        return;
    };
    let file = format!("{file}.{role}");
    std::thread::spawn(move || {
        let draft = format!("{file}.draft");
        loop {
            if std::fs::write(&draft, report()).is_ok() {
                let _ = std::fs::rename(&draft, &file);
            }
            std::thread::sleep(Duration::from_millis(200));
        }
    });
}
