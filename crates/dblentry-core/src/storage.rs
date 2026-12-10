use std::{
    collections::{BTreeMap, HashSet},
    ops::Bound,
    sync::{Arc, Condvar, Mutex},
    thread::ThreadId,
    time::{SystemTime, UNIX_EPOCH},
};

use rust_decimal::Decimal;
use time::Date;

use crate::models::{
    write::{CreateJournalCommand, CreateRateCommand, SetRateCommand},
    AccountExpression, AccountType, CostMethod, DataValue, LotItem,
};

use thiserror::Error;

#[derive(Debug, Error)]
pub enum StorageError {
    #[error("IO error: {0}")]
    IOError(#[from] std::io::Error),
    #[error("database error: {0}")]
    DatabaseError(String),
    #[error("{0}")]
    Other(String),
    #[error("no rate found for the given date")]
    NoRateFound,
    #[error("account not found: {0}")]
    AccountNotFound(String),
    #[error("rate not found: {0}")]
    RateNotFound(String),
    #[error("no active transaction")]
    NoActiveTransaction,
    #[error("entity not found: {0}")]
    EntityNotFound(String),
    #[error("entity already exists: {0}")]
    EntityAlreadyExists(String),
    #[error("account already exists: {0}")]
    DuplicateAccount(String),
    #[error("stale idempotency fencing token for key: {0}")]
    StaleFencingToken(String),
}

pub type TransactionId = u64;
pub type FencingToken = u64;

/// Result of atomically inspecting or claiming an idempotency key
/// (implements DB tx 1 of `specs/tla/CrashSafeIdempotency.tla`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IdempotencyClaim {
    /// Key was already completed — return the persisted response immediately.
    Cached {
        response_body: String,
        status_code: u16,
    },
    /// Key is currently held by another live worker whose lease has not expired.
    InFlight,
    /// Caller now holds the lease with a fresh monotonic fencing token.
    Claimed { token: FencingToken },
}

/// Current wall-clock timestamp in milliseconds since Unix epoch.
pub fn current_time_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[derive(Default)]
struct TxGateState {
    owner: Option<ThreadId>,
    tx_stack: Vec<TransactionId>,
    standalone_ops: usize,
}

/// Reentrant-by-owner-thread transaction isolation gate.
///
/// Enforces strict serializability across concurrent transactions (preventing
/// dirty reads, lost commits on peer rollback, and savepoint collisions) while
/// allowing arbitrary nested savepoints (`BEGIN`/`COMMIT`/`ROLLBACK`) on the
/// owning thread.
#[derive(Default)]
pub struct TxGate {
    state: Mutex<TxGateState>,
    cvar: Condvar,
}

pub struct TxOpGuard<'a> {
    gate: &'a TxGate,
    counted: bool,
}

impl Drop for TxOpGuard<'_> {
    fn drop(&mut self) {
        if self.counted {
            let mut st = self.gate.state.lock().unwrap_or_else(|e| e.into_inner());
            st.standalone_ops = st.standalone_ops.saturating_sub(1);
            if st.standalone_ops == 0 {
                self.gate.cvar.notify_all();
            }
        }
    }
}

impl TxGate {
    pub fn new() -> Self {
        Self::default()
    }

    /// Acquire exclusive transaction ownership (or re-enter for a nested savepoint
    /// if the current thread already owns the active transaction). Returns the
    /// new nesting depth (`1` for outermost transaction, `>= 2` for savepoints).
    pub fn enter_transaction(&self, tx_id: TransactionId) -> usize {
        let me = std::thread::current().id();
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        while !((st.owner.is_none() && st.standalone_ops == 0) || st.owner == Some(me)) {
            st = self.cvar.wait(st).unwrap_or_else(|e| e.into_inner());
        }
        st.owner = Some(me);
        st.tx_stack.push(tx_id);
        st.tx_stack.len()
    }

    /// Validate that `tx_id` is the innermost active transaction owned by the
    /// current thread and return its nesting depth without releasing ownership.
    pub fn verify_top(&self, tx_id: TransactionId) -> Result<usize, StorageError> {
        let me = std::thread::current().id();
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.owner != Some(me) || st.tx_stack.last() != Some(&tx_id) {
            return Err(StorageError::NoActiveTransaction);
        }
        Ok(st.tx_stack.len())
    }

    /// Pop `tx_id` from the owning thread's transaction stack, releasing
    /// exclusive ownership when the outermost transaction finishes.
    pub fn exit_transaction(&self, tx_id: TransactionId) -> Result<usize, StorageError> {
        let me = std::thread::current().id();
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.owner != Some(me) || st.tx_stack.last() != Some(&tx_id) {
            return Err(StorageError::NoActiveTransaction);
        }
        let depth = st.tx_stack.len();
        st.tx_stack.pop();
        if st.tx_stack.is_empty() {
            st.owner = None;
            self.cvar.notify_all();
        }
        Ok(depth)
    }

    /// Guard a storage operation against concurrent uncommitted transactions.
    /// If the current thread already owns an active transaction, returns immediately;
    /// otherwise waits until no peer transaction is in progress.
    pub fn operation_guard(&self) -> TxOpGuard<'_> {
        let me = std::thread::current().id();
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.owner == Some(me) {
            return TxOpGuard {
                gate: self,
                counted: false,
            };
        }
        while st.owner.is_some() {
            st = self.cvar.wait(st).unwrap_or_else(|e| e.into_inner());
        }
        st.standalone_ops += 1;
        TxOpGuard {
            gate: self,
            counted: true,
        }
    }
}

pub trait StorageBackend: Send + Sync {
    // Entity management
    fn create_entity(&self, entity_id: &str) -> Result<(), StorageError>;
    fn list_entities(&self) -> Vec<Arc<str>>;
    fn entity_exists(&self, entity_id: &str) -> bool;

    // All data operations scoped by entity_id
    fn create_account(
        &self,
        entity_id: &str,
        account: &AccountExpression,
    ) -> Result<(), StorageError>;
    fn create_rate(&self, entity_id: &str, rate: &CreateRateCommand) -> Result<(), StorageError>;
    fn set_rate(&self, entity_id: &str, command: &SetRateCommand) -> Result<(), StorageError>;
    fn get_rate(&self, entity_id: &str, id: &str, date: Date) -> Result<Decimal, StorageError>;
    fn create_journal(
        &self,
        entity_id: &str,
        command: &CreateJournalCommand,
    ) -> Result<(), StorageError>;
    fn get_balance(
        &self,
        entity_id: &str,
        account_id: &str,
        date: Date,
        dimension: Option<&(Arc<str>, Arc<DataValue>)>,
    ) -> Result<Decimal, StorageError>;
    fn get_statement(
        &self,
        entity_id: &str,
        account_id: &str,
        from: Bound<Date>,
        to: Bound<Date>,
        dimension: Option<&(Arc<str>, Arc<DataValue>)>,
    ) -> Result<DataValue, StorageError>;
    fn get_dimension_values(
        &self,
        entity_id: &str,
        account_id: &str,
        dimension_key: Arc<str>,
        from: Date,
        to: Date,
    ) -> Result<HashSet<Arc<DataValue>>, StorageError>;
    fn list_accounts(&self, entity_id: &str) -> Vec<(Arc<str>, AccountType)>;
    fn list_rates(&self, entity_id: &str) -> Vec<Arc<str>>;

    fn begin_transaction(&self) -> Result<TransactionId, StorageError>;
    fn commit_transaction(&self, tx_id: TransactionId) -> Result<(), StorageError>;
    fn rollback_transaction(&self, tx_id: TransactionId) -> Result<(), StorageError>;

    // Durable crash-safe idempotency protocol (specs/tla/CrashSafeIdempotency.tla)
    fn claim_idempotency_key(
        &self,
        key: &str,
        lease_ms: u64,
        ttl_ms: u64,
        now_ms: u64,
    ) -> Result<IdempotencyClaim, StorageError>;

    fn complete_idempotency_key(
        &self,
        key: &str,
        token: FencingToken,
        response_body: &str,
        status_code: u16,
        now_ms: u64,
    ) -> Result<(), StorageError>;

    fn cleanup_expired_idempotency_keys(
        &self,
        ttl_ms: u64,
        now_ms: u64,
    ) -> Result<usize, StorageError>;

    // Unit/lot operations — dimension parameter enables filtering by dimension prefix
    fn get_lots(
        &self,
        entity_id: &str,
        account_id: &str,
        dimension: Option<&(Arc<str>, Arc<DataValue>)>,
    ) -> Result<Vec<LotItem>, StorageError>;
    fn get_total_units(
        &self,
        entity_id: &str,
        account_id: &str,
        dimension: Option<&(Arc<str>, Arc<DataValue>)>,
    ) -> Result<Decimal, StorageError>;
    fn deplete_lots(
        &self,
        entity_id: &str,
        account_id: &str,
        units: Decimal,
        method: &CostMethod,
        dimensions: &BTreeMap<Arc<str>, Arc<DataValue>>,
    ) -> Result<Decimal, StorageError>;
    fn split_lots(
        &self,
        entity_id: &str,
        account_id: &str,
        new_per_old: Decimal,
        dimension: Option<&(Arc<str>, Arc<DataValue>)>,
    ) -> Result<(), StorageError>;
    fn get_unit_rate_id(&self, entity_id: &str, account_id: &str) -> Option<Arc<str>>;
    fn is_unit_account(&self, entity_id: &str, account_id: &str) -> bool;
}
