//! Machine reports, deduplicated and throttled to power-of-two counts so a
//! guest repeating a fault cannot flood the front end.
use std::{
    collections::HashMap,
    sync::{Arc, LazyLock, Mutex, PoisonError, RwLock},
};
pub use thufur_vmm_protocol::{Report, Severity, Source};

pub type Sink = Arc<dyn Fn(Report) + Send + Sync>;

static SINK: RwLock<Option<Sink>> = RwLock::new(None);

const KEPT: usize = 256;

/// The most of a detail passed on, which keeps a report within a message.
const DETAIL_LIMIT: usize = 256 * 1024;

type Key = (Source, Severity, String);

#[derive(Default)]
struct Repeats {
    counts: HashMap<Key, Count>,
    clock: u64,
}

struct Count {
    total: u64,
    passed: u64,
    seen: u64,
}

static REPEATS: LazyLock<Mutex<Repeats>> = LazyLock::new(Mutex::default);

pub fn set_sink(sink: Option<Sink>) {
    *SINK.write().unwrap_or_else(PoisonError::into_inner) = sink;
}

pub fn error(source: Source, message: impl Into<String>) {
    report(source, Severity::Error, message, None);
}

pub fn warning(source: Source, message: impl Into<String>) {
    report(source, Severity::Warning, message, None);
}

pub fn report(
    source: Source,
    severity: Severity,
    message: impl Into<String>,
    detail: Option<String>,
) {
    let mut message = message.into();
    let mut detail = detail;
    if let Some(at) = message.find('\n') {
        let rest = message[at + 1..].to_owned();
        message.truncate(at);
        detail = Some(match detail {
            Some(detail) => format!("{rest}\n{detail}"),
            None => rest,
        });
    }
    if let Some(detail) = &mut detail
        && detail.len() > DETAIL_LIMIT
    {
        let mut end = DETAIL_LIMIT;
        while !detail.is_char_boundary(end) {
            end -= 1;
        }
        detail.truncate(end);
        detail.push_str("\n[Detail truncated]");
    }
    let passed = REPEATS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .count((source, severity, message), detail);
    passed.into_iter().for_each(deliver);
}

pub fn flush() {
    let mut repeats = REPEATS.lock().unwrap_or_else(PoisonError::into_inner);
    let left: Vec<_> = repeats
        .counts
        .iter_mut()
        .filter_map(|(key, count)| count.take().map(|n| repeat(key, n)))
        .collect();
    drop(repeats);
    left.into_iter().for_each(deliver);
}

pub fn report_panics() {
    std::panic::set_hook(Box::new(|info| {
        let location = info.location().map(ToString::to_string);
        let report = Report {
            source: Source::Vmm,
            severity: Severity::Error,
            message: format!(
                "Thread '{}' panicked at {}",
                std::thread::current().name().unwrap_or("<unnamed>"),
                location.as_deref().unwrap_or("an unknown location"),
            ),
            detail: Some(info.payload_as_str().unwrap_or("Box<dyn Any>").to_owned()),
            count: 1,
        };
        // The panic may have struck while the sink was being replaced.
        match SINK.try_read().ok().and_then(|sink| sink.clone()) {
            Some(sink) => sink(report),
            None => eprintln!("{report}"),
        }
    }));
}

impl Repeats {
    fn count(&mut self, key: Key, detail: Option<String>) -> Vec<Report> {
        self.clock += 1;
        let clock = self.clock;
        if let Some(count) = self.counts.get_mut(&key) {
            count.total += 1;
            count.seen = clock;
            return match count.total.is_power_of_two() {
                true => count.take().map(|n| repeat(&key, n)).into_iter().collect(),
                false => Vec::new(),
            };
        }
        let mut passed = Vec::new();
        if self.counts.len() == KEPT {
            let oldest = self
                .counts
                .iter()
                .min_by_key(|(_, count)| count.seen)
                .map(|(key, _)| key.clone())
                .unwrap();
            let mut count = self.counts.remove(&oldest).unwrap();
            passed.extend(count.take().map(|n| repeat(&oldest, n)));
        }
        passed.push(Report {
            source: key.0,
            severity: key.1,
            message: key.2.clone(),
            detail,
            count: 1,
        });
        self.counts.insert(
            key,
            Count {
                total: 1,
                passed: 1,
                seen: clock,
            },
        );
        passed
    }
}

impl Count {
    fn take(&mut self) -> Option<u64> {
        let left = self.total - self.passed;
        self.passed = self.total;
        (left > 0).then_some(left)
    }
}

fn repeat((source, severity, message): &Key, count: u64) -> Report {
    Report {
        source: *source,
        severity: *severity,
        message: message.clone(),
        detail: None,
        count,
    }
}

fn deliver(report: Report) {
    let sink = SINK.read().unwrap_or_else(PoisonError::into_inner).clone();
    match sink {
        Some(sink) => sink(report),
        None => eprintln!("{report}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repeats_pass_on_at_powers_of_two_and_flush_the_rest() {
        let mut repeats = Repeats::default();
        let key = (Source::Graphics, Severity::Error, "bad register".to_owned());
        let counts: Vec<u64> = (0..6)
            .flat_map(|_| repeats.count(key.clone(), None))
            .map(|report| report.count)
            .collect();
        assert_eq!(counts, [1, 1, 2]);
        assert_eq!(repeats.counts.get_mut(&key).unwrap().take(), Some(2));
    }
}
