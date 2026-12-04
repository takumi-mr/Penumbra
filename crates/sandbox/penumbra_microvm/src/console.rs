use penumbra_sandbox::ConsoleView;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

/// How much serial output is kept. Older output is dropped, so a chatty guest cannot grow the
/// host's memory without limit.
pub const CONSOLE_CAPACITY: usize = 1024 * 1024;

/// A shared, bounded log of the guest's serial console. Cloning shares the same log.
#[derive(Debug, Clone, Default)]
pub struct ConsoleLog {
    bytes: Arc<Mutex<Vec<u8>>>,
}

impl ConsoleLog {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Appends output, keeping only the most recent [`CONSOLE_CAPACITY`] bytes.
    pub fn push(&self, data: &[u8]) {
        let mut bytes = self.bytes.lock().unwrap_or_else(PoisonError::into_inner);
        bytes.extend_from_slice(data);
        if bytes.len() > CONSOLE_CAPACITY {
            let excess = bytes.len() - CONSOLE_CAPACITY;
            bytes.drain(..excess);
        }
    }

    /// The output so far, with invalid UTF-8 replaced.
    #[must_use]
    pub fn snapshot(&self) -> String {
        let bytes = self.bytes.lock().unwrap_or_else(PoisonError::into_inner);
        String::from_utf8_lossy(&bytes).into_owned()
    }

    #[must_use]
    pub fn contains(&self, needle: &str) -> bool {
        self.snapshot().contains(needle)
    }

    /// Waits up to `timeout` for `needle` to appear.
    pub async fn wait_for(&self, needle: &str, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        loop {
            if self.contains(needle) {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}

impl ConsoleView for ConsoleLog {
    fn snapshot(&self) -> String {
        ConsoleLog::snapshot(self)
    }
}
