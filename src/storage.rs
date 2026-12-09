pub use dblentry_core::storage::{
    current_time_ms, FencingToken, IdempotencyClaim, StorageBackend, StorageError, TransactionId,
    TxGate,
};
pub use dblentry_memory::InMemoryStorage;

/// Default entity used when no entity is specified
pub const DEFAULT_ENTITY: &str = "default";
