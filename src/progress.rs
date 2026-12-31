//! Stderr-only progress reporting for long-running CLI commands.
//!
//! The reporter never writes to stdout, so JSON and text payload contracts stay
//! unchanged. Output follows the global `--verbose` and
//! `--progress auto|always|never` flags with the `NOESORA_PROGRESS` and
//! `NOESORA_SPINNER` environment variables:
//!
//! * `auto` (default) is silent on a non-TTY stderr, so piped/scripted runs and
//!   background autosync stay quiet; it adds plain lines when `--verbose` is
//!   passed.
//! * `always` emits plain lines even without a TTY, and a live spinner when
//!   stderr is a TTY and the spinner is not disabled.
//! * `never` silences progress even when `--verbose` is passed.
//! * `NOESORA_SPINNER=0` disables the spinner while keeping plain stage lines.

use std::cell::RefCell;
use std::io::{self, IsTerminal, Write};
use std::time::{Duration, Instant};

pub(crate) const PROGRESS_ENV: &str = "NOESORA_PROGRESS";
pub(crate) const SPINNER_ENV: &str = "NOESORA_SPINNER";

const SPINNER_FRAMES: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

/// Progress mode selected by the CLI flag or `NOESORA_PROGRESS`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ProgressMode {
    Auto,
    Always,
    Never,
}

impl ProgressMode {
    pub(crate) fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "auto" => Some(Self::Auto),
            "always" => Some(Self::Always),
            "never" => Some(Self::Never),
            _ => None,
        }
    }

    /// Resolve the effective mode: explicit flag, then environment, then auto.
    pub(crate) fn resolve(flag: Option<Self>, env_value: Option<&str>) -> Self {
        flag.or_else(|| env_value.and_then(Self::parse))
            .unwrap_or(Self::Auto)
    }
}

/// Fully resolved progress behavior for one CLI invocation.
#[derive(Clone, Copy, Debug)]
pub(crate) struct ProgressConfig {
    pub(crate) mode: ProgressMode,
    pub(crate) verbose: bool,
    pub(crate) stderr_is_tty: bool,
    pub(crate) spinner_allowed: bool,
    pub(crate) quiet_by_default: bool,
}

impl ProgressConfig {
    /// Whether any progress output is enabled.
    pub(crate) fn active(&self) -> bool {
        match self.mode {
            ProgressMode::Never => false,
            ProgressMode::Always => true,
            ProgressMode::Auto => self.verbose || (self.stderr_is_tty && !self.quiet_by_default),
        }
    }

    /// Whether transient spinner updates should be drawn.
    pub(crate) fn spinner_enabled(&self) -> bool {
        self.active() && self.stderr_is_tty && self.spinner_allowed
    }
}

/// Resolve an optional environment variable to a trimmed non-empty value.
fn env_value(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

/// Check whether an environment value disables the spinner.
pub(crate) fn spinner_allowed(raw: Option<&str>) -> bool {
    match raw.map(|value| value.trim().to_ascii_lowercase()) {
        Some(value) if matches!(value.as_str(), "0" | "false" | "off" | "no") => false,
        _ => true,
    }
}

fn format_duration(duration: Duration) -> String {
    let millis = duration.as_millis();
    if millis < 1000 {
        format!("{millis}ms")
    } else if millis % 1000 == 0 {
        format!("{}s", millis / 1000)
    } else {
        format!("{:.1}s", duration.as_secs_f64())
    }
}

/// Sanitize progress text before writing it to stderr.
///
/// Control characters never reach the terminal, and URL-like tokens are
/// replaced wholesale so credentials, query strings, and fragments cannot leak
/// through a progress detail.
pub(crate) fn clean_progress_text(text: &str) -> String {
    let mut sanitized = String::with_capacity(text.len());
    for ch in text.chars() {
        if ch.is_control() {
            sanitized.push(' ');
        } else {
            sanitized.push(ch);
        }
    }
    sanitized
        .split_whitespace()
        .map(|token| {
            if token.contains("://") {
                "[url]"
            } else {
                token
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// A progress renderer bound to a writer.
///
/// The caller controls whether it is active via [`ProgressConfig`]. Drop
/// clears any transient spinner line so a terminal is left clean.
pub(crate) struct Reporter<W: Write> {
    config: ProgressConfig,
    out: W,
    started: Instant,
    frame: usize,
    spinner_line: bool,
}

impl<W: Write> Reporter<W> {
    pub(crate) fn new(config: ProgressConfig, out: W) -> Self {
        Self {
            config,
            out,
            started: Instant::now(),
            frame: 0,
            spinner_line: false,
        }
    }

    pub(crate) fn is_active(&self) -> bool {
        self.config.active()
    }

    /// Report a named stage line.
    pub(crate) fn stage(&mut self, name: &str, detail: &str) {
        if !self.is_active() {
            return;
        }
        self.clear_spinner();
        let line = format!(
            "• {}: {}{}",
            clean_progress_text(name),
            clean_progress_text(detail),
            self.timing()
        );
        let _ = writeln!(self.out, "{line}");
        let _ = self.out.flush();
    }

    /// Report a per-batch count. On a TTY the count updates a single spinner
    /// line; otherwise it prints a plain line so logs remain line-oriented.
    pub(crate) fn batch(&mut self, name: &str, done: usize, total: usize) {
        if !self.is_active() {
            return;
        }
        let clean_name = clean_progress_text(name);
        if self.config.spinner_enabled() {
            self.draw_spinner(&format!("{clean_name}: {done}/{total}"));
        } else {
            let line = format!("• {}: {done}/{total}{}", clean_name, self.timing());
            let _ = writeln!(self.out, "{line}");
            let _ = self.out.flush();
        }
    }

    /// Report a retry reason and optional delay.
    pub(crate) fn retry(&mut self, name: &str, reason: &str, delay: Option<Duration>) {
        if !self.is_active() {
            return;
        }
        self.clear_spinner();
        let wait = match delay {
            Some(delay) => format!(" — waiting {}", format_duration(delay)),
            None => String::new(),
        };
        let line = format!(
            "! retry {}: {}{}{}",
            clean_progress_text(name),
            clean_progress_text(reason),
            wait,
            self.timing()
        );
        let _ = writeln!(self.out, "{line}");
        let _ = self.out.flush();
    }

    /// Report a finished stage line.
    pub(crate) fn finish(&mut self, name: &str, detail: &str) {
        if !self.is_active() {
            return;
        }
        self.clear_spinner();
        let line = format!(
            "✓ {}: {}{}",
            clean_progress_text(name),
            clean_progress_text(detail),
            self.timing()
        );
        let _ = writeln!(self.out, "{line}");
        let _ = self.out.flush();
    }

    /// Advance a transient spinner line for a blocking wait. A no-op when the
    /// spinner is disabled or output is not a TTY.
    pub(crate) fn tick(&mut self, name: &str, detail: &str) {
        if !self.is_active() || !self.config.spinner_enabled() {
            return;
        }
        self.draw_spinner(&format!(
            "{}: {}",
            clean_progress_text(name),
            clean_progress_text(detail)
        ));
    }

    fn draw_spinner(&mut self, text: &str) {
        let frame = SPINNER_FRAMES[self.frame % SPINNER_FRAMES.len()];
        self.frame = self.frame.wrapping_add(1);
        let _ = write!(self.out, "\r\x1b[2K{} {}", frame, text);
        let _ = self.out.flush();
        self.spinner_line = true;
    }

    fn clear_spinner(&mut self) {
        if self.spinner_line {
            let _ = write!(self.out, "\r\x1b[2K");
            let _ = self.out.flush();
            self.spinner_line = false;
        }
    }

    fn timing(&self) -> String {
        if self.config.verbose {
            format!(" [{}]", format_duration(self.started.elapsed()))
        } else {
            String::new()
        }
    }
}

impl<W: Write> Drop for Reporter<W> {
    fn drop(&mut self) {
        self.clear_spinner();
    }
}

type BoxedReporter = Reporter<Box<dyn Write>>;

std::thread_local! {
    static REPORTER: RefCell<Option<BoxedReporter>> = RefCell::new(None);
}

/// Guard that removes the current thread's progress reporter when dropped.
pub(crate) struct ProgressGuard;

impl Drop for ProgressGuard {
    fn drop(&mut self) {
        reset();
    }
}

/// Configure the current thread's progress reporter from CLI flags, the
/// environment, and whether stderr is a TTY.
pub(crate) fn configure(
    mode: Option<ProgressMode>,
    verbose: bool,
    quiet_by_default: bool,
) -> ProgressGuard {
    let env_mode = env_value(PROGRESS_ENV);
    let resolved = ProgressMode::resolve(mode, env_mode.as_deref());
    let spinner_env = env_value(SPINNER_ENV);
    let config = ProgressConfig {
        mode: resolved,
        verbose,
        stderr_is_tty: io::stderr().is_terminal(),
        spinner_allowed: spinner_allowed(spinner_env.as_deref()),
        quiet_by_default,
    };
    configure_with_writer(config, Box::new(io::stderr()));
    ProgressGuard
}

/// Install a reporter with an explicit configuration and writer.
pub(crate) fn configure_with_writer(config: ProgressConfig, writer: Box<dyn Write>) {
    REPORTER.with(|slot| {
        *slot.borrow_mut() = Some(Reporter::new(config, writer));
    });
}

/// Remove the current thread's reporter, clearing any spinner line.
pub(crate) fn reset() {
    REPORTER.with(|slot| {
        *slot.borrow_mut() = None;
    });
}

fn with_reporter(f: impl FnOnce(&mut BoxedReporter)) {
    REPORTER.with(|slot| {
        let mut borrow = slot.borrow_mut();
        if let Some(reporter) = borrow.as_mut() {
            f(reporter);
        }
    })
}

pub(crate) fn stage(name: &str, detail: impl AsRef<str>) {
    let detail = detail.as_ref();
    with_reporter(|reporter| reporter.stage(name, detail));
}

pub(crate) fn batch(name: &str, done: usize, total: usize) {
    with_reporter(|reporter| reporter.batch(name, done, total));
}

pub(crate) fn retry(name: &str, reason: &str, delay: Option<Duration>) {
    with_reporter(|reporter| reporter.retry(name, reason, delay));
}

pub(crate) fn finish(name: &str, detail: impl AsRef<str>) {
    let detail = detail.as_ref();
    with_reporter(|reporter| reporter.finish(name, detail));
}

pub(crate) fn tick(name: &str, detail: impl AsRef<str>) {
    let detail = detail.as_ref();
    with_reporter(|reporter| reporter.tick(name, detail));
}

#[cfg(test)]
pub(crate) mod test_support {
    use super::*;
    use std::sync::{Arc, Mutex};

    /// Thread-safe in-memory writer for asserting progress output.
    #[derive(Clone, Default)]
    pub(crate) struct SharedBuffer(Arc<Mutex<Vec<u8>>>);

    impl Write for SharedBuffer {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            let mut inner = self.0.lock().unwrap_or_else(|error| error.into_inner());
            inner.extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl SharedBuffer {
        pub(crate) fn text(&self) -> String {
            let inner = self.0.lock().unwrap_or_else(|error| error.into_inner());
            String::from_utf8_lossy(&inner).into_owned()
        }
    }

    /// Install a test reporter on the current thread and return its output
    /// buffer. Call [`super::reset`] when the test finishes.
    pub(crate) fn configure(
        mode: ProgressMode,
        verbose: bool,
        stderr_is_tty: bool,
        spinner_allowed: bool,
        quiet_by_default: bool,
    ) -> SharedBuffer {
        let buffer = SharedBuffer::default();
        let config = ProgressConfig {
            mode,
            verbose,
            stderr_is_tty,
            spinner_allowed,
            quiet_by_default,
        };
        configure_with_writer(config, Box::new(buffer.clone()));
        buffer
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::{configure, SharedBuffer};
    use super::*;

    fn reporter(
        mode: ProgressMode,
        verbose: bool,
        tty: bool,
        spinner_allowed: bool,
        quiet: bool,
    ) -> (Reporter<SharedBuffer>, SharedBuffer) {
        let buffer = SharedBuffer::default();
        let config = ProgressConfig {
            mode,
            verbose,
            stderr_is_tty: tty,
            spinner_allowed,
            quiet_by_default: quiet,
        };
        (Reporter::new(config, buffer.clone()), buffer)
    }

    #[test]
    fn mode_resolution_prefers_flag_over_environment() {
        assert_eq!(ProgressMode::parse(" ALWAYS "), Some(ProgressMode::Always));
        assert_eq!(ProgressMode::parse("never"), Some(ProgressMode::Never));
        assert_eq!(ProgressMode::parse("sometimes"), None);
        assert_eq!(
            ProgressMode::resolve(Some(ProgressMode::Never), Some("always")),
            ProgressMode::Never
        );
        assert_eq!(
            ProgressMode::resolve(None, Some("always")),
            ProgressMode::Always
        );
        assert_eq!(ProgressMode::resolve(None, None), ProgressMode::Auto);
        assert_eq!(
            ProgressMode::resolve(None, Some("invalid")),
            ProgressMode::Auto
        );
    }

    #[test]
    fn spinner_environment_accepts_only_explicit_disable_values() {
        assert!(!spinner_allowed(Some("0")));
        assert!(!spinner_allowed(Some(" false ")));
        assert!(spinner_allowed(Some("1")));
        assert!(spinner_allowed(None));
    }

    #[test]
    fn auto_is_silent_without_a_tty_unless_verbose() {
        let (mut quiet, quiet_buffer) = reporter(ProgressMode::Auto, false, false, true, false);
        quiet.stage("auth", "starting");
        quiet.batch("records", 1, 2);
        slow_retry(&mut quiet);
        drop(quiet);
        assert!(quiet_buffer.text().is_empty());

        let (mut verbose, verbose_buffer) = reporter(ProgressMode::Auto, true, false, true, false);
        verbose.stage("auth", "starting");
        verbose.batch("records", 1, 2);
        verbose.finish("auth", "done");
        let text = verbose_buffer.text();
        assert!(text.contains("• auth: starting ["));
        assert!(text.contains("• records: 1/2 ["));
        assert!(text.contains("✓ auth: done ["));
        assert!(
            text.contains("ms]") || text.contains("s]"),
            "timing missing: {text}"
        );
    }

    #[test]
    fn always_uses_plain_lines_on_non_tty_without_escape_sequences() {
        let (mut reporter, buffer) = reporter(ProgressMode::Always, false, false, true, false);
        reporter.stage("auth", "requesting device authorization");
        reporter.batch("records", 1, 2);
        slow_retry(&mut reporter);
        reporter.finish("records", "1 created");
        let text = buffer.text();
        assert!(
            text.contains("• auth: requesting device authorization"),
            "{text}"
        );
        assert!(text.contains("• records: 1/2"), "{text}");
        assert!(
            text.contains("! retry device-wait: slow_down — waiting 10s"),
            "{text}"
        );
        assert!(text.contains("✓ records: 1 created"), "{text}");
        assert!(
            !text.contains('\r'),
            "non-TTY output must be line-oriented: {text:?}"
        );
        assert!(
            !text.contains('\u{1b}'),
            "non-TTY output must not emit ANSI: {text:?}"
        );
        assert!(
            !text.contains("ms]"),
            "timing must stay behind --verbose: {text}"
        );
    }

    #[test]
    fn never_silences_even_when_verbose() {
        let (mut reporter, buffer) = reporter(ProgressMode::Never, true, true, true, false);
        reporter.stage("auth", "starting");
        reporter.batch("records", 1, 2);
        reporter.finish("auth", "done");
        drop(reporter);
        assert!(buffer.text().is_empty());
    }

    #[test]
    fn tty_spinner_updates_in_place_and_drop_clears_the_line() {
        let buffer = SharedBuffer::default();
        {
            let config = ProgressConfig {
                mode: ProgressMode::Auto,
                verbose: false,
                stderr_is_tty: true,
                spinner_allowed: true,
                quiet_by_default: false,
            };
            let mut reporter = Reporter::new(config, buffer.clone());
            reporter.stage("records", "sync started");
            reporter.batch("records", 1, 2);
            assert!(buffer.text().contains("• records: sync started"));
            assert!(buffer.text().contains("records: 1/2"));
            assert!(buffer.text().contains('\r'));
        }
        let text = buffer.text();
        assert!(
            text.ends_with("\r\u{1b}[2K"),
            "Drop must clear spinner: {text:?}"
        );
    }

    #[test]
    fn spinner_is_disabled_when_requested_or_not_a_tty() {
        let (mut spinner_off, spinner_off_buffer) =
            reporter(ProgressMode::Always, false, true, false, false);
        spinner_off.batch("records", 1, 2);
        let text = spinner_off_buffer.text();
        assert!(text.contains("• records: 1/2"), "{text}");
        assert!(!text.contains('\r'), "{text:?}");
        assert!(!text.contains('\u{1b}'), "{text:?}");

        let (mut no_tty, no_tty_buffer) = reporter(ProgressMode::Always, false, false, true, false);
        no_tty.batch("records", 1, 2);
        let text = no_tty_buffer.text();
        assert!(text.contains("• records: 1/2"), "{text}");
        assert!(!text.contains('\r'), "{text:?}");
        assert!(!text.contains('\u{1b}'), "{text:?}");
    }

    #[test]
    fn quiet_by_default_only_silences_auto_mode() {
        let (mut auto, auto_buffer) = reporter(ProgressMode::Auto, false, true, true, true);
        auto.stage("autosync", "importing");
        drop(auto);
        assert!(auto_buffer.text().is_empty());

        let (mut always, always_buffer) = reporter(ProgressMode::Always, false, true, false, true);
        always.stage("autosync", "importing");
        let text = always_buffer.text();
        assert!(text.contains("• autosync: importing"), "{text}");
    }

    #[test]
    fn sanitizer_strips_controls_and_redacts_urls_with_userinfo_or_query() {
        let cleaned = clean_progress_text(
            "https://user:pass@example.invalid/path?token=secret\u{1b}[31m\nnext",
        );
        assert!(!cleaned.contains("user:pass"), "{cleaned}");
        assert!(!cleaned.contains("token=secret"), "{cleaned}");
        assert!(!cleaned.contains("example.invalid"), "{cleaned}");
        assert!(!cleaned.contains('\u{1b}'), "{cleaned:?}");
        assert!(cleaned.contains("[url]"), "{cleaned}");
        assert!(cleaned.contains("next"), "{cleaned}");
    }

    #[test]
    fn global_reporter_is_thread_local_and_resettable() {
        let buffer = configure(ProgressMode::Always, false, false, true, false);
        stage("auth", "starting");
        retry("device-wait", "slow_down", Some(Duration::from_secs(5)));
        finish("auth", "done");
        reset();
        stage("auth", "after reset");
        let text = buffer.text();
        assert!(text.contains("• auth: starting"), "{text}");
        assert!(
            text.contains("! retry device-wait: slow_down — waiting 5s"),
            "{text}"
        );
        assert!(text.contains("✓ auth: done"), "{text}");
        assert!(!text.contains("after reset"), "{text}");
    }

    fn slow_retry<W: Write>(reporter: &mut Reporter<W>) {
        reporter.retry("device-wait", "slow_down", Some(Duration::from_secs(10)));
    }
}
