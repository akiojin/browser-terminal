//! How long the stages of the first read take (Issue #124): reading the
//! store at startup, restoring its sessions, saving it, and putting a
//! replay together for a page that attaches.
//!
//! Off unless the server is started with `BT_PERF_STAGES=1`. When on, each
//! of these writes one JSON line to `perf.log` in the config directory —
//! the file the page's `?perf=1` snapshots go to — with a `kind` of its
//! own:
//!
//! * `bt-startup` — once, when the restore has been executed;
//! * `bt-save` — each time the store is written;
//! * `bt-replay` — each time a page attaches.
//!
//! Durations are in milliseconds. `at_*` values are milliseconds since
//! the process took its first measurement (the start of `main`).
//!
//! When off, a timed stage runs its closure and nothing else: one atomic
//! load. The lines are written by the thread that measured (the
//! coordinator's, for a replay): that is a cost of measuring, and the
//! reason this is not on by default.

use serde_json::{Map, Value};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

/// The environment variable that turns the measuring on (`1`).
pub const ENV: &str = "BT_PERF_STAGES";

static ON: AtomicBool = AtomicBool::new(false);
static START: OnceLock<Instant> = OnceLock::new();
static LOG: OnceLock<PathBuf> = OnceLock::new();
static STARTUP: Mutex<Vec<(String, Value)>> = Mutex::new(Vec::new());

/// The moment the `at_*` values count from. Call it first thing.
pub fn process_started() {
    START.get_or_init(Instant::now);
}

/// Whether `value` (the environment variable's) asks for measuring.
pub fn asked_for(value: Option<&str>) -> bool {
    value == Some("1")
}

/// Turn the measuring on, with `perf.log` in `config_dir`.
pub fn enable(config_dir: &Path) {
    process_started();
    if LOG.set(config_dir.join(crate::perf::PERF_LOG_NAME)).is_ok() {
        ON.store(true, Ordering::Release);
    }
}

pub fn on() -> bool {
    ON.load(Ordering::Acquire)
}

fn ms(from: Instant) -> Value {
    // Three decimals: microseconds are as fine as these stages get.
    Value::from((from.elapsed().as_secs_f64() * 1_000_000.0).round() / 1000.0)
}

/// Run `stage` and hand back what it returns and how long it took (in
/// milliseconds; `None` when not measuring).
pub fn timed<T>(stage: impl FnOnce() -> T) -> (T, Option<Value>) {
    if !on() {
        return (stage(), None);
    }
    let from = Instant::now();
    let out = stage();
    (out, Some(ms(from)))
}

/// One value of the startup line. A name noted twice is summed when both
/// values are numbers (a stage that runs once per session), else the
/// later one stays.
pub fn startup(name: &str, value: impl Into<Value>) {
    if !on() {
        return;
    }
    let value = value.into();
    let mut fields = STARTUP.lock().unwrap();
    match fields.iter_mut().find(|(n, _)| n == name) {
        Some((_, old)) => match (old.as_f64(), value.as_f64()) {
            (Some(a), Some(b)) if old.is_f64() || value.is_f64() => *old = Value::from(((a + b) * 1000.0).round() / 1000.0),
            (Some(_), Some(_)) => *old = Value::from(old.as_u64().unwrap_or(0) + value.as_u64().unwrap_or(0)),
            _ => *old = value,
        },
        None => fields.push((name.to_string(), value)),
    }
}

/// Time `stage` as a part of the startup, under `name` (`<name>_ms`).
pub fn startup_timed<T>(name: &str, stage: impl FnOnce() -> T) -> T {
    let (out, took) = timed(stage);
    if let Some(took) = took {
        startup(&format!("{name}_ms"), took);
    }
    out
}

/// Note the time since the process started, under `at_<name>_ms`.
pub fn startup_at(name: &str) {
    if on() {
        if let Some(start) = START.get() {
            startup(&format!("at_{name}_ms"), ms(*start));
        }
    }
}

/// Write the startup line: everything noted so far, once.
pub fn startup_done() {
    if !on() {
        return;
    }
    let fields = std::mem::take(&mut *STARTUP.lock().unwrap());
    if !fields.is_empty() {
        line("bt-startup", fields);
    }
}

/// Write one line of `kind` with `fields`, in their order.
pub fn line(kind: &str, fields: Vec<(String, Value)>) {
    if !on() {
        return;
    }
    let Some(path) = LOG.get() else { return };
    let mut body = Map::new();
    body.insert("kind".to_string(), Value::from(kind));
    for (name, value) in fields {
        body.insert(name, value);
    }
    let stamp = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let _ = crate::perf::append_line(path, &crate::perf::perf_line(&stamp, &body));
}

/// A line's fields, written as `fields![("name", value), …]`.
#[macro_export]
macro_rules! stage_fields {
    ($(($name:expr, $value:expr)),* $(,)?) => {
        vec![$(($name.to_string(), serde_json::Value::from($value))),*]
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_value_one_turns_the_measuring_on() {
        assert!(asked_for(Some("1")));
        for other in [None, Some(""), Some("0"), Some("true"), Some("yes")] {
            assert!(!asked_for(other), "{other:?}");
        }
    }

    #[test]
    fn nothing_is_measured_or_kept_while_off() {
        // (No test in this binary turns the measuring on: it is one
        // switch for the whole process.)
        assert!(!on());
        let (out, took) = timed(|| 7);
        assert_eq!((out, took), (7, None));
        startup("store_bytes", 5);
        startup_at("bound");
        assert!(STARTUP.lock().unwrap().is_empty());
        startup_done();
    }
}
