//! Shared transaction boundaries for backends with one connection per store.
use crate::{StorageError, TransactionId};

/// A script holds the lock while its synchronous storage calls re-enter it.
/// This also keeps standalone reads from seeing an uncommitted script.
pub type SessionLock = parking_lot::ReentrantMutex<()>;
pub type SessionGuard<'a> = parking_lot::ReentrantMutexGuard<'a, ()>;

#[derive(Default)]
pub struct SqlTransactions {
    stack: Vec<TransactionId>,
}

impl SqlTransactions {
    pub fn is_active(&self) -> bool {
        !self.stack.is_empty()
    }

    pub fn is_current(&self, id: TransactionId) -> bool {
        self.stack.last() == Some(&id)
    }

    pub fn begin(
        &mut self,
        execute: impl FnOnce(&str) -> Result<(), StorageError>,
    ) -> Result<TransactionId, StorageError> {
        execute(if self.stack.is_empty() {
            "BEGIN"
        } else {
            "SAVEPOINT dblentry_tx"
        })?;
        // Different pooled sessions must never accept one another's handles.
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        self.stack.push(id);
        Ok(id)
    }

    pub fn finish(
        &mut self,
        id: TransactionId,
        commit: bool,
        execute: impl FnOnce(&str) -> Result<(), StorageError>,
    ) -> Result<(), StorageError> {
        if !self.is_current(id) {
            return Err(StorageError::NoActiveTransaction);
        }
        // ROLLBACK TO leaves the named savepoint active on both engines.
        execute(match (self.stack.len() == 1, commit) {
            (true, true) => "COMMIT",
            (true, false) => "ROLLBACK",
            (false, true) => "RELEASE SAVEPOINT dblentry_tx",
            (false, false) => "ROLLBACK TO SAVEPOINT dblentry_tx; RELEASE SAVEPOINT dblentry_tx",
        })?;
        self.stack.pop();
        Ok(())
    }
}
