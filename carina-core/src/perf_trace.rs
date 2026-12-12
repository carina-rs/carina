//! Temporary, measurement-only tracing for issue #4719.

use std::io::Write;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

static START: OnceLock<Instant> = OnceLock::new();
static ENABLED: OnceLock<bool> = OnceLock::new();

/// Set the process time origin at the executable entry point.
pub fn init() {
    START.get_or_init(Instant::now);
}

fn enabled() -> bool {
    *ENABLED.get_or_init(|| std::env::var_os("CARINA_PERF_TRACE").is_some())
}

fn report(label: &str, elapsed: Duration) {
    let since_start = START.get_or_init(Instant::now).elapsed();
    let _ = writeln!(
        std::io::stderr().lock(),
        "[perf] {label} {:.3} ms (t={:.3})",
        elapsed.as_secs_f64() * 1000.0,
        since_start.as_secs_f64() * 1000.0,
    );
}

/// Emit a point on the process timeline.
pub fn mark(label: &str) {
    if enabled() {
        report(label, Duration::ZERO);
    }
}

/// Print elapsed time on scope exit; do not even format labels when disabled.
pub struct Span(Option<(String, Instant)>);

impl Span {
    pub fn new(label: impl FnOnce() -> String) -> Self {
        Self(enabled().then(|| {
            init();
            (label(), Instant::now())
        }))
    }
}

impl Drop for Span {
    fn drop(&mut self) {
        if let Some((label, started)) = &self.0 {
            report(label, started.elapsed());
        }
    }
}

/// Place before the fields whose destruction is being measured.
pub struct DropStart(Option<Arc<OnceLock<Instant>>>);

/// Place after the fields whose destruction is being measured.
pub struct DropEnd(Option<(String, Arc<OnceLock<Instant>>)>);

/// Rust drops fields in declaration order, so these markers bracket field drops.
pub fn drop_span(label: impl FnOnce() -> String) -> (DropStart, DropEnd) {
    if !enabled() {
        return (DropStart(None), DropEnd(None));
    }
    init();
    let started = Arc::new(OnceLock::new());
    (
        DropStart(Some(Arc::clone(&started))),
        DropEnd(Some((label(), started))),
    )
}

impl Drop for DropStart {
    fn drop(&mut self) {
        if let Some(started) = &self.0 {
            let _ = started.set(Instant::now());
        }
    }
}

impl Drop for DropEnd {
    fn drop(&mut self) {
        if let Some((label, started)) = &self.0
            && let Some(started) = started.get()
        {
            report(label, started.elapsed());
        }
    }
}
