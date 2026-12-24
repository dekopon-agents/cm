//! Only the loop installs a subscriber. The worker is a separate invocation of cm.

use std::io::{self, Write};

use tracing::Instrument;
use tracing_subscriber::{
    EnvFilter,
    filter::{FilterExt, LevelFilter, filter_fn},
    prelude::*,
};

pub(crate) async fn run<T>(command: impl Future<Output = T>) -> T {
    let filter = EnvFilter::builder()
        .with_regex(false)
        .with_default_directive(LevelFilter::INFO.into())
        .from_env_lossy();
    let _logging = tracing_subscriber::registry()
        .with(
            tracing_subscriber::fmt::layer()
                .with_ansi(false)
                .with_target(false)
                .with_writer(|| Line)
                // Even at trace, dependency events can include headers and bodies.
                .with_filter(filter_fn(|meta| {
                    meta.target().starts_with("cm::") || meta.target() == "cm"
                }))
                // Keep context even for module-only filters and warn-only events.
                .with_filter(filter.or(filter_fn(|meta| meta.is_span()))),
        )
        .set_default();
    // The first line of each run, the loop's own and each one it hands over to, before the
    // epoch is known.
    tracing::info!("cm run: start, cm {}", crate::CLI_VERSION);
    command
        .instrument(tracing::info_span!(
            "command",
            epoch = tracing::field::Empty
        ))
        .await
}

// The formatter writes a complete event at once. Git and API diagnostics can
// contain line breaks. Preserve the final delimiter and flatten the rest.
struct Line;

impl Write for Line {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let body = bytes.strip_suffix(b"\n").unwrap_or(bytes);
        if body.contains(&b'\n') || body.contains(&b'\r') {
            let mut line = bytes.to_vec();
            for byte in &mut line[..body.len()] {
                if matches!(*byte, b'\r' | b'\n') {
                    *byte = b' ';
                }
            }
            io::stderr().write_all(&line)?;
        } else {
            io::stderr().write_all(bytes)?;
        }
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        io::stderr().flush()
    }
}

// Shared paths keep their ordinary stderr outside the loop. Check the enclosing
// span, not whether INFO is enabled: RUST_LOG=off must silence these lines too.
macro_rules! diagnostic {
    ($($field:ident = $value:expr,)* $message:literal $(, $arg:expr)* $(,)?) => {
        if tracing::Span::current().is_none() {
            eprintln!($message $(, $arg)*);
        } else {
            tracing::info!($($field = $value,)* $message $(, $arg)*);
        }
    }
}
pub(crate) use diagnostic;
