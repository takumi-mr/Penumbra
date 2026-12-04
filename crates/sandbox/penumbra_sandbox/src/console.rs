use std::sync::Arc;

/// A view of a session's console output. It outlives the session, so the output is still there
/// when the session fails, is dropped or is cancelled.
pub trait ConsoleView: Send + Sync + std::fmt::Debug {
    /// The end of the output so far, with invalid UTF-8 replaced. Each tier bounds how much it
    /// keeps. The text comes from the guest and is not trusted.
    fn snapshot(&self) -> String;
}

/// A shared [`ConsoleView`].
pub type ConsoleHandle = Arc<dyn ConsoleView>;
