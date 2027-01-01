//! Request deduplication within the same transaction as the ledger changes.
use crate::StorageError;

pub enum Claim {
    New,
    Replay(String),
    Conflict,
    Busy,
}

pub trait RequestLog: Send + Sync {
    /// Reserve a key or return the committed response. A rollback releases
    /// the reservation. Keys and request fingerprints are opaque digests.
    fn claim(&self, key: &str, fingerprint: &str, now: i64) -> Result<Claim, StorageError>;
    fn complete(&self, key: &str, response: &str, expires: i64) -> Result<(), StorageError>;
    fn purge(&self, now: i64) -> Result<(), StorageError>;
}
