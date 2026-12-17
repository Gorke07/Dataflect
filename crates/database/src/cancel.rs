use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

/// A one-shot cancellation signal for a native SQLite preview.
#[derive(Clone, Debug, Default)]
pub struct QueryCancellation(Arc<AtomicBool>);

impl QueryCancellation {
    /// Cancel the preview. Clones observe the same signal.
    pub fn cancel(&self) {
        self.0.store(true, Ordering::Relaxed);
    }

    /// Whether cancellation has been requested.
    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Error, open_read_only_with_cancel, preview_on_connection, sqlite_preview_cancellable};

    #[test]
    fn cancelled_preview_skips_opening_the_file() {
        let directory = tempfile::tempdir().unwrap();
        let cancellation = QueryCancellation::default();
        cancellation.clone().cancel();
        assert!(matches!(sqlite_preview_cancellable(&directory.path().join("missing.sqlite"), "SELECT 1", &cancellation), Err(Error::Cancelled)));
    }

    #[test]
    fn sqlite_interrupts_an_open_preview_after_cancellation() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let cancellation = QueryCancellation::default();
        let connection = open_read_only_with_cancel(file.path(), Some(&cancellation)).unwrap();
        cancellation.cancel();

        let result =
            preview_on_connection(&connection, "WITH RECURSIVE counter(n) AS (VALUES(1) UNION ALL SELECT n + 1 FROM counter) SELECT max(n) FROM counter");
        assert!(matches!(result, Err(Error::Sqlite(rusqlite::Error::SqliteFailure(error, _))) if error.code == rusqlite::ErrorCode::OperationInterrupted));
    }
}
