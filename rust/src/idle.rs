//! The idle timeout's decisions (`src/idle.js`).
//!
//! A session is idle when it has seen no activity for the configured
//! time. Activity is input (keystrokes over a WebSocket, an agent API
//! command) and shell output: a session running a long build is not idle,
//! one sitting forgotten at a prompt is.
//!
//! Config: `idle_timeout_minutes` in `config.toml`. 0 (the default), a
//! missing value or one that is no positive number turns it off.
//! Fractions are accepted.

use std::time::{Duration, Instant};

/// `Number(raw.idle_timeout_minutes)` for what a TOML value can be: a
/// number as it is, text the way JavaScript reads it as a number, `true`
/// as 1. Anything else is not a number (NaN), which turns the timeout off.
pub fn minutes_from_toml(value: Option<&toml::Value>) -> f64 {
    match value {
        None => 0.0,
        Some(toml::Value::Integer(i)) => *i as f64,
        Some(toml::Value::Float(f)) => *f,
        Some(toml::Value::Boolean(b)) => f64::from(u8::from(*b)),
        Some(toml::Value::String(s)) => {
            let text = s.trim();
            if text.is_empty() {
                0.0
            } else if text.bytes().any(|b| b.is_ascii_alphabetic() && b != b'e' && b != b'E') {
                // Rust reads "inf" and "nan" spellings JavaScript does not.
                f64::NAN
            } else {
                text.parse().unwrap_or(f64::NAN)
            }
        }
        Some(_) => f64::NAN,
    }
}

/// The timeout for `idle_timeout_minutes` (`idleTimeoutMs`): rounded to
/// the millisecond; `None` when the timeout is off.
pub fn timeout(minutes: f64) -> Option<Duration> {
    if !minutes.is_finite() || minutes <= 0.0 {
        return None;
    }
    // `as` saturates: an absurdly large value is a very long timeout.
    let ms = (minutes * 60.0 * 1000.0).round() as u64;
    (ms > 0).then(|| Duration::from_millis(ms))
}

/// Whether a session whose last activity was at `last_activity` is idle
/// at `now` (`isIdle`): at the deadline it is.
pub fn is_idle(last_activity: Instant, now: Instant, timeout: Duration) -> bool {
    !timeout.is_zero() && now.saturating_duration_since(last_activity) >= timeout
}

/// How often to sweep for a timeout (`sweepIntervalMs`): often enough to
/// close a session close to its deadline, never busy-looping.
pub fn sweep_interval(timeout: Duration) -> Duration {
    (timeout / 2).clamp(Duration::from_secs(1), Duration::from_secs(30))
}

#[cfg(test)]
mod tests {
    use super::*;

    // The cases of tests/session-features.test.js ("idle: ...").
    #[test]
    fn the_timeout_is_off_unless_the_value_is_a_positive_number() {
        let read = |text: &str| {
            let table: toml::Table = text.parse().unwrap();
            timeout(minutes_from_toml(table.get("idle_timeout_minutes")))
        };
        assert_eq!(read(""), None, "missing");
        assert_eq!(read("idle_timeout_minutes = 0"), None);
        assert_eq!(read("idle_timeout_minutes = -5"), None);
        assert_eq!(read("idle_timeout_minutes = \"abc\""), None);
        assert_eq!(read("idle_timeout_minutes = 30"), Some(Duration::from_secs(30 * 60)));
        assert_eq!(read("idle_timeout_minutes = 0.05"), Some(Duration::from_millis(3000)));
        // What JavaScript's Number() makes of the other TOML types.
        assert_eq!(read("idle_timeout_minutes = \" 2 \""), Some(Duration::from_secs(120)));
        assert_eq!(read("idle_timeout_minutes = \"\""), None);
        assert_eq!(read("idle_timeout_minutes = true"), Some(Duration::from_secs(60)));
        assert_eq!(read("idle_timeout_minutes = false"), None);
        assert_eq!(read("idle_timeout_minutes = [5]"), None);
        assert_eq!(read("idle_timeout_minutes = { a = 1 }"), None);
        assert_eq!(read("idle_timeout_minutes = 1979-05-27"), None);
        assert_eq!(read("idle_timeout_minutes = inf"), None);
        assert_eq!(read("idle_timeout_minutes = nan"), None);
        assert_eq!(read("idle_timeout_minutes = \"inf\""), None);
        assert_eq!(read("idle_timeout_minutes = \"1e1\""), Some(Duration::from_secs(600)));
        // Too small to be a millisecond: off, as with the Node server.
        assert_eq!(read("idle_timeout_minutes = 0.000001"), None);
        // Absurdly large: a timeout that never comes, not a crash.
        assert!(read("idle_timeout_minutes = 1e300").unwrap() > Duration::from_secs(1 << 40));
    }

    #[test]
    fn a_session_is_idle_from_its_deadline_on() {
        let start = Instant::now();
        let t = Duration::from_millis(3000);
        assert!(!is_idle(start, start + Duration::from_millis(2999), t), "just before the deadline it stays");
        assert!(is_idle(start, start + t, t), "at the deadline it closes");
        assert!(!is_idle(start, start + Duration::from_secs(99_999), Duration::ZERO), "off never closes");
        // Activity "after now" (the sweep read the clock first): not idle.
        assert!(!is_idle(start + Duration::from_secs(1), start, t));
    }

    #[test]
    fn the_sweep_interval_is_half_the_timeout_within_one_and_thirty_seconds() {
        assert_eq!(sweep_interval(Duration::from_secs(30 * 60)), Duration::from_secs(30));
        assert_eq!(sweep_interval(Duration::from_millis(3000)), Duration::from_millis(1500));
        assert_eq!(sweep_interval(Duration::from_millis(100)), Duration::from_secs(1));
    }
}
