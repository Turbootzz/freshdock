//! Log capture for unit tests that assert on a warning.

use std::io::Write;
use std::sync::{Arc, Mutex};

/// Log output collected on the current thread.
#[derive(Clone, Default)]
pub(crate) struct Logs(Arc<Mutex<Vec<u8>>>);

impl Logs {
    /// Everything logged so far, as text.
    pub(crate) fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.lock().unwrap()).into_owned()
    }

    /// The logged lines that contain `needle`, joined.
    pub(crate) fn lines_with(&self, needle: &str) -> String {
        self.text()
            .lines()
            .filter(|l| l.contains(needle))
            .collect::<Vec<_>>()
            .join("\n")
    }
}

impl Write for Logs {
    /// Append to the shared buffer.
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    /// Nothing is buffered.
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Capture this thread's logs at info and above until the guard drops.
pub(crate) fn capture() -> (Logs, tracing::subscriber::DefaultGuard) {
    capture_at(tracing::Level::INFO)
}

/// Like [`capture`], including debug lines.
pub(crate) fn capture_debug() -> (Logs, tracing::subscriber::DefaultGuard) {
    capture_at(tracing::Level::DEBUG)
}

/// Capture this thread's logs at `level` and above until the guard drops.
fn capture_at(level: tracing::Level) -> (Logs, tracing::subscriber::DefaultGuard) {
    let logs = Logs::default();
    let writer = logs.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_writer(move || writer.clone())
        .with_ansi(false)
        .with_max_level(level)
        .finish();
    (logs, tracing::subscriber::set_default(subscriber))
}
