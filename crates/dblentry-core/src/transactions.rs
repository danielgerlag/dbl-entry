//! Shared transaction boundaries for backends with one connection per store.
use crate::{StorageError, TransactionId};

/// A script holds the lock while its synchronous storage calls re-enter it.
/// This also keeps standalone reads from seeing an uncommitted script.
pub type SessionLock = parking_lot::ReentrantMutex<()>;

#[derive(Default)]
pub struct SqlTransactions {
    next_id: TransactionId,
    stack: Vec<TransactionId>,
}

impl SqlTransactions {
    pub fn begin(
        &mut self,
        execute: impl FnOnce(&str) -> Result<(), StorageError>,
    ) -> Result<TransactionId, StorageError> {
        execute(if self.stack.is_empty() {
            "BEGIN"
        } else {
            "SAVEPOINT dblentry_tx"
        })?;
        self.next_id += 1;
        self.stack.push(self.next_id);
        Ok(self.next_id)
    }

    pub fn finish(
        &mut self,
        id: TransactionId,
        commit: bool,
        execute: impl FnOnce(&str) -> Result<(), StorageError>,
    ) -> Result<(), StorageError> {
        if self.stack.last() != Some(&id) {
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
