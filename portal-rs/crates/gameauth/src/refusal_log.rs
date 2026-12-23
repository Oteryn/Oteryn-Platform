//! Throttled operator log lines for refused native logins and reads.
//! A line carries only static codes and counts, never request or account data.
use std::{
    collections::BTreeMap,
    sync::Mutex,
    time::{Duration, Instant},
};

/// At most one line per surface and reason in this window.
const WINDOW: Duration = Duration::from_secs(30);

type Key = (&'static str, &'static str);

/// Keys are compile-time codes, so the map stays small under any request flood.
#[derive(Debug)]
struct Throttle(Mutex<BTreeMap<Key, (Instant, u64)>>);
impl Throttle {
    const fn new() -> Self {
        Self(Mutex::new(BTreeMap::new()))
    }

    /// `Some(refusals not logged since the last line)` when a line is due.
    fn admit(&self, key: Key, now: Instant) -> Option<u64> {
        // A poisoned lock only loses the line, never the request.
        let mut entries = self.0.lock().ok()?;
        match entries.get_mut(&key) {
            Some((last, suppressed)) if now.saturating_duration_since(*last) < WINDOW => {
                *suppressed = suppressed.saturating_add(1);
                None
            }
            Some((last, suppressed)) => {
                *last = now;
                Some(std::mem::take(suppressed))
            }
            None => {
                entries.insert(key, (now, 0));
                Some(0)
            }
        }
    }
}

static REFUSALS: Throttle = Throttle::new();

/// Records why a native client was refused. `age_seconds` is the age of the
/// character feed watermark, where the refusal knows it.
pub fn warn(surface: &'static str, reason: &'static str, age_seconds: Option<i64>) {
    if let Some(suppressed) = REFUSALS.admit((surface, reason), Instant::now()) {
        tracing::warn!(
            surface,
            reason,
            age_seconds,
            suppressed,
            "native request refused"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use tracing::{
        Event,
        field::{Field, Visit},
    };
    use tracing_subscriber::{
        Layer, Registry,
        layer::{Context, SubscriberExt},
    };

    #[test]
    fn one_line_per_reason_and_window_counts_the_rest() {
        let throttle = Throttle::new();
        let start = Instant::now();
        let key = ("ticket", "a");
        assert_eq!(throttle.admit(key, start), Some(0));
        for _ in 0..3 {
            assert_eq!(throttle.admit(key, start), None);
        }
        assert_eq!(throttle.admit(("ticket", "b"), start), Some(0));
        assert_eq!(throttle.admit(("directory", "a"), start), Some(0));
        assert_eq!(throttle.admit(key, start + WINDOW / 2), None);
        assert_eq!(throttle.admit(key, start + WINDOW), Some(4));
        assert_eq!(throttle.admit(key, start + WINDOW), None);
        assert_eq!(throttle.admit(key, start + WINDOW * 2), Some(1));
    }

    struct Text<'a>(&'a mut Vec<String>);
    impl Visit for Text<'_> {
        fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
            self.0.push(format!("{}={value:?}", field.name()));
        }
    }
    #[derive(Clone, Default)]
    struct Lines(Arc<Mutex<Vec<Vec<String>>>>);
    impl Layer<Registry> for Lines {
        fn on_event(&self, event: &Event<'_>, _: Context<'_, Registry>) {
            let mut fields = Vec::new();
            event.record(&mut Text(&mut fields));
            if let Ok(mut lines) = self.0.lock() {
                lines.push(fields);
            }
        }
    }

    #[test]
    fn a_line_holds_only_the_codes_and_counts() {
        let lines = Lines::default();
        // A second dispatcher keeps other threads from caching "disabled".
        let _second = tracing::Dispatch::new(tracing_subscriber::registry());
        tracing::subscriber::with_default(
            tracing_subscriber::registry().with(lines.clone()),
            || {
                warn("test", "test_only_refusal", Some(31));
                warn("test", "test_only_refusal", Some(32));
            },
        );
        let lines = lines
            .0
            .lock()
            .map(|lines| lines.clone())
            .unwrap_or_default();
        assert_eq!(lines.len(), 1, "{lines:?}");
        for field in [
            "message=native request refused",
            "surface=\"test\"",
            "reason=\"test_only_refusal\"",
            "age_seconds=31",
            "suppressed=0",
        ] {
            assert!(
                lines[0].iter().any(|line| line == field),
                "{field}: {lines:?}"
            );
        }
        assert_eq!(lines[0].len(), 5, "{lines:?}");
    }
}
