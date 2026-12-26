//! Gentle pacing between consecutive Cloud writes.
//!
//! Cloud sync issues HTTP writes back-to-back. On small Atlas tiers that burst
//! floods the oplog and flaps the search-index rebuild. A [`Pacer`] inserts a
//! short pause between writes so the oplog drains steadily.
//!
//! The pause defaults to 200ms and is overridable with the
//! `NOESORA_SYNC_PAUSE_MS` environment variable (integer milliseconds; `0`
//! disables pacing; an invalid or missing value falls back to the default).

use std::time::Duration;

/// Environment variable overriding the default sync pause, in milliseconds.
pub(crate) const PAUSE_ENV: &str = "NOESORA_SYNC_PAUSE_MS";

/// Default pause between Cloud writes when the environment does not override.
const DEFAULT_PAUSE_MS: u64 = 200;

/// Inserts a configured pause between consecutive Cloud writes.
///
/// The first [`step`](Pacer::step) never sleeps, so there is no leading delay
/// before the first write; every later step sleeps the configured pause. A
/// zero pause disables pacing entirely and never sleeps.
pub(crate) struct Pacer<S>
where
    S: FnMut(Duration),
{
    pause: Duration,
    sleep: S,
    first: bool,
}

impl Pacer<fn(Duration)> {
    /// Real pacer backed by [`std::thread::sleep`].
    pub(crate) fn new(pause: Duration) -> Self {
        Self::with_sleeper(pause, std::thread::sleep)
    }
}

impl<S> Pacer<S>
where
    S: FnMut(Duration),
{
    /// Testable pacer backed by an injected sleep closure.
    pub(crate) fn with_sleeper(pause: Duration, sleep: S) -> Self {
        Self {
            pause,
            sleep,
            first: true,
        }
    }

    /// Sleep the configured pause, except on the first step (no leading delay)
    /// and except when pacing is disabled with a zero pause.
    pub(crate) fn step(&mut self) {
        if self.first {
            self.first = false;
            return;
        }
        if self.pause > Duration::ZERO {
            (self.sleep)(self.pause);
        }
    }
}

/// Resolve the configured pause from a raw environment value.
///
/// Pure and deterministic: `None`, empty, or non-integer input falls back to
/// the 200ms default; `0` disables pacing; surrounding whitespace is trimmed.
pub(crate) fn pause_from_env(raw: Option<&str>) -> Duration {
    let ms = raw
        .and_then(|value| value.trim().parse::<u64>().ok())
        .unwrap_or(DEFAULT_PAUSE_MS);
    Duration::from_millis(ms)
}

/// Resolve the pause from the process environment, parsed once per call.
///
/// Under `cfg(test)` an unset variable yields zero so existing integration
/// tests that drive the public sync entry points over many records stay
/// instant; production defaults to 200ms.
pub(crate) fn configured_pause() -> Duration {
    match std::env::var(PAUSE_ENV) {
        Ok(value) => pause_from_env(Some(&value)),
        Err(_) if cfg!(test) => Duration::ZERO,
        Err(_) => pause_from_env(None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn step_skips_first_then_pauses_each_remaining_iteration() {
        let pause = Duration::from_millis(50);
        let mut sleeps: Vec<Duration> = Vec::new();
        {
            let mut pacer = Pacer::with_sleeper(pause, |duration: Duration| sleeps.push(duration));
            for _ in 0..4 {
                pacer.step();
            }
        }
        // Exactly (iterations - 1) pauses, each the configured duration, and
        // never before the first write.
        assert_eq!(sleeps, vec![pause; 3]);
    }

    #[test]
    fn single_step_never_sleeps() {
        let mut sleeps = 0usize;
        {
            let mut pacer =
                Pacer::with_sleeper(Duration::from_millis(50), |_: Duration| sleeps += 1);
            pacer.step();
        }
        assert_eq!(sleeps, 0, "the first step must not pause");
    }

    #[test]
    fn zero_pause_disables_pacing() {
        let mut sleeps = 0usize;
        {
            let mut pacer = Pacer::with_sleeper(Duration::ZERO, |_: Duration| sleeps += 1);
            for _ in 0..5 {
                pacer.step();
            }
        }
        assert_eq!(sleeps, 0, "a zero pause must never sleep");
    }

    #[test]
    fn pause_from_env_defaults_overrides_and_disables() {
        assert_eq!(pause_from_env(None), Duration::from_millis(200));
        assert_eq!(pause_from_env(Some("")), Duration::from_millis(200));
        assert_eq!(
            pause_from_env(Some("not-a-number")),
            Duration::from_millis(200)
        );
        assert_eq!(pause_from_env(Some("-5")), Duration::from_millis(200));
        assert_eq!(pause_from_env(Some("0")), Duration::ZERO);
        assert_eq!(pause_from_env(Some("75")), Duration::from_millis(75));
        assert_eq!(pause_from_env(Some("  120  ")), Duration::from_millis(120));
    }
}
