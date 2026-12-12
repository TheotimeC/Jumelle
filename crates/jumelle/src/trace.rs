//! Opt-in diagnostics: set `JUMELLE_TRACE=1` to print each phase of a round to stderr.
//! To trace the peer as well, forward the variable into WSL: `WSLENV=JUMELLE_TRACE/u`.

use std::sync::OnceLock;
use std::time::Instant;

fn start() -> Option<Instant> {
    static START: OnceLock<Option<Instant>> = OnceLock::new();
    *START.get_or_init(|| {
        std::env::var_os("JUMELLE_TRACE")
            .is_some_and(|v| !v.is_empty() && v != "0")
            .then(Instant::now)
    })
}

/// Prints `message` with the time since the first trace, when tracing is on.
pub(crate) fn emit(who: &str, message: std::fmt::Arguments<'_>) {
    if let Some(start) = start() {
        eprintln!(
            "jumelle-trace {:>9.3}s {who}: {message}",
            start.elapsed().as_secs_f64()
        );
    }
}

macro_rules! trace {
    ($who:expr, $($arg:tt)*) => {
        $crate::trace::emit($who, format_args!($($arg)*))
    };
}
pub(crate) use trace;
