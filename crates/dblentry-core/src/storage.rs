use std::{
    collections::{BTreeMap, HashMap, HashSet},
    ops::Bound,
    sync::Arc,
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
    #[error("amount exceeds decimal precision")]
    AmountPrecision,
    #[error("{0}")]
    Other(String),
    #[error("no rate found for the given date")]
    NoRateFound,
    #[error("account not found: {0}")]
    AccountNotFound(String),
    #[error("rate not found: {0}")]
    RateNotFound(String),
    #[error("unbalanced journal: {0}")]
    UnbalancedJournal(String),
    #[error("no active transaction")]
    NoActiveTransaction,
    #[error("entity not found: {0}")]
    EntityNotFound(String),
    #[error("entity already exists: {0}")]
    EntityAlreadyExists(String),
    #[error("account already exists: {0}")]
    DuplicateAccount(String),
}

/// A reversed range or two identical excluded bounds would panic in BTreeMap.
pub fn validate_statement_range(from: Bound<Date>, to: Bound<Date>) -> Result<(), StorageError> {
    use Bound::*;
    let invalid = match (from, to) {
        (Unbounded, _) | (_, Unbounded) => false,
        (Excluded(a), Excluded(b)) => a >= b,
        (Included(a) | Excluded(a), Included(b) | Excluded(b)) => a > b,
    };
    if invalid {
        return Err(StorageError::Other("invalid statement date range".into()));
    }
    Ok(())
}

pub type TransactionId = u64;

/// Net changes per exact dimension value. The first day includes the opening balance.
pub type AccrualMovements = BTreeMap<Date, HashMap<Arc<DataValue>, Decimal>>;

pub type AccountList = Vec<(Arc<str>, AccountType)>;

pub trait StorageBackend: Send + Sync {
    /// Serialize batches sharing a connection or an in-memory snapshot.
    /// Single-session implementations should also hold this lock for each operation.
    fn session_lock(&self) -> &crate::transactions::SessionLock {
        static FALLBACK: crate::transactions::SessionLock = parking_lot::const_reentrant_mutex(());
        &FALLBACK
    }

    /// A pool can provide one isolated connection per batch instead of taking the store lock.
    fn script_lock(&self) -> Option<&crate::transactions::SessionLock> {
        Some(self.session_lock())
    }

    /// Re-entry is reserved for operations inside the owning executor session.
    /// Pooled stores should check whether this thread has a pinned connection.
    fn session_in_use_on_current_thread(&self) -> bool {
        self.script_lock()
            .is_some_and(|lock| lock.is_owned_by_current_thread())
    }

    /// Opt in when CREATE, SET and SPLIT validate or stage all changes
    /// before applying them. The executor holds this lock across evaluation
    /// and the single storage operation instead of creating a full snapshot.
    fn atomic_write_lock(&self) -> Option<&crate::transactions::SessionLock> {
        None
    }

    /// Establish a consistent read snapshot or coordinate writes to the specified books.
    fn prepare_script(&self, _write_entities: &[&str]) -> Result<(), StorageError> {
        Ok(())
    }

    /// Durable stores can enlist a response in the current transaction.
    fn request_log(&self) -> Option<&dyn crate::receipts::RequestLog> {
        None
    }

    // Entity management
    fn create_entity(&self, entity_id: &str) -> Result<(), StorageError>;
    fn list_entities(&self) -> Vec<Arc<str>>;
    /// Use this in scripts and service endpoints so failures cannot become empty data.
    fn try_list_entities(&self) -> Result<Vec<Arc<str>>, StorageError> {
        Ok(self.list_entities())
    }
    fn entity_exists(&self, entity_id: &str) -> bool;
    /// Use this in scripts and service endpoints so failures cannot become empty data.
    fn try_entity_exists(&self, entity_id: &str) -> Result<bool, StorageError> {
        Ok(self.entity_exists(entity_id))
    }

    /// Guard direct mutations as well as writes from an FQL script.
    fn require_entity(&self, entity_id: &str) -> Result<(), StorageError> {
        if self.try_entity_exists(entity_id)? {
            Ok(())
        } else {
            Err(StorageError::EntityNotFound(entity_id.to_string()))
        }
    }

    // All data operations scoped by entity_id
    fn create_account(
        &self,
        entity_id: &str,
        account: &AccountExpression,
    ) -> Result<(), StorageError>;
    fn create_rate(&self, entity_id: &str, rate: &CreateRateCommand) -> Result<(), StorageError>;
    fn set_rate(&self, entity_id: &str, command: &SetRateCommand) -> Result<(), StorageError>;
    fn get_rate(&self, entity_id: &str, id: &str, date: Date) -> Result<Decimal, StorageError>;
    /// Call `command.validate_balance()` before mutating any stored state.
    fn create_journal(
        &self,
        entity_id: &str,
        command: &CreateJournalCommand,
    ) -> Result<(), StorageError> {
        self.post_journal(crate::sale::Posting::ordinary(entity_id, command))
    }

    /// Implementations must check the posting's lot action on each unit account.
    fn post_journal(&self, _posting: crate::sale::Posting<'_>) -> Result<(), StorageError> {
        Err(StorageError::Other(
            "backend does not support journal postings".into(),
        ))
    }

    fn get_balance(
        &self,
        entity_id: &str,
        account_id: &str,
        date: Date,
        dimension: Option<&(Arc<str>, Arc<DataValue>)>,
    ) -> Result<Decimal, StorageError>;
    /// Ordered, entity-scoped totals through `to` (inclusive). With a start date,
    /// sum only income/expense activity in the inclusive period. Without one,
    /// return every account, including accounts with no matching postings.
    fn report_balances(
        &self,
        entity_id: &str,
        from: Option<Date>,
        to: Date,
    ) -> Result<Vec<crate::TrialBalanceItem>, StorageError>;
    fn get_statement(
        &self,
        entity_id: &str,
        account_id: &str,
        from: Bound<Date>,
        to: Bound<Date>,
        dimension: Option<&(Arc<str>, Arc<DataValue>)>,
    ) -> Result<DataValue, StorageError>;
    /// Group by the stored tag without including descendants in parent totals.
    fn get_accrual_movements(
        &self,
        entity_id: &str,
        account_id: &str,
        dimension_key: &str,
        from: Date,
        to: Date,
    ) -> Result<AccrualMovements, StorageError>;
    fn get_dimension_values(
        &self,
        entity_id: &str,
        account_id: &str,
        dimension_key: Arc<str>,
        from: Date,
        to: Date,
    ) -> Result<HashSet<Arc<DataValue>>, StorageError>;
    fn list_accounts(&self, entity_id: &str) -> Vec<(Arc<str>, AccountType)>;
    /// Use this in scripts and service endpoints so failures cannot become empty data.
    fn try_list_accounts(&self, entity_id: &str) -> Result<AccountList, StorageError> {
        Ok(self.list_accounts(entity_id))
    }
    fn list_rates(&self, entity_id: &str) -> Vec<Arc<str>>;
    /// Use this in scripts and service endpoints so failures cannot become empty data.
    fn try_list_rates(&self, entity_id: &str) -> Result<Vec<Arc<str>>, StorageError> {
        Ok(self.list_rates(entity_id))
    }

    /// Interactive handles must verify that their original transaction is
    /// still current after a database error. Stores without this support
    /// can still execute complete scripts.
    fn is_current_transaction(&self, _id: TransactionId) -> bool {
        false
    }

    /// Low-level boundary for a caller that owns the session. Hold script_lock
    /// (when present) through commit or rollback and stay on the same thread.
    fn begin_transaction(&self) -> Result<TransactionId, StorageError>;
    fn commit_transaction(&self, tx_id: TransactionId) -> Result<(), StorageError>;
    fn rollback_transaction(&self, tx_id: TransactionId) -> Result<(), StorageError>;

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
    /// Backends with access to individual lots should scale before dividing.
    /// Preserve compatibility with stores implementing only split_lots.
    fn split_lots_by_ratio(
        &self,
        entity_id: &str,
        account_id: &str,
        new_units: Decimal,
        old_units: Decimal,
        dimension: Option<&(Arc<str>, Arc<DataValue>)>,
    ) -> Result<(), StorageError> {
        let ratio = crate::decimal::SplitRatio::new(new_units, old_units)?;
        self.split_lots(entity_id, account_id, ratio.units(Decimal::ONE)?, dimension)
    }
    /// Historical reads are inclusive through the end of the requested date.
    /// Dated writes must exclude later purchases and preserve prior holdings.
    /// None is reserved for the legacy undated storage operations.
    fn get_lots_at(
        &self,
        _entity_id: &str,
        _account_id: &str,
        _date: Date,
        _dimension: Option<&(Arc<str>, Arc<DataValue>)>,
    ) -> Result<Vec<LotItem>, StorageError> {
        Err(StorageError::Other(
            "backend does not support dated inventory".into(),
        ))
    }
    fn get_total_units_at(
        &self,
        _entity_id: &str,
        _account_id: &str,
        _date: Date,
        _dimension: Option<&(Arc<str>, Arc<DataValue>)>,
    ) -> Result<Decimal, StorageError> {
        Err(StorageError::Other(
            "backend does not support dated inventory".into(),
        ))
    }
    fn deplete_lots_at(
        &self,
        entity_id: &str,
        account_id: &str,
        date: Option<Date>,
        units: Decimal,
        method: &CostMethod,
        dimensions: &BTreeMap<Arc<str>, Arc<DataValue>>,
    ) -> Result<Decimal, StorageError> {
        Ok(self
            .deplete_with_allocations(entity_id, account_id, date, units, method, dimensions)?
            .cost)
    }
    /// Keep the actual sold quantities, costs and dimensions for monetary postings.
    fn deplete_with_allocations(
        &self,
        _entity_id: &str,
        _account_id: &str,
        _date: Option<Date>,
        _units: Decimal,
        _method: &CostMethod,
        _dimensions: &BTreeMap<Arc<str>, Arc<DataValue>>,
    ) -> Result<crate::depletion::Sale, StorageError> {
        Err(StorageError::Other(
            "backend does not support dated inventory".into(),
        ))
    }
    fn split_lots_at(
        &self,
        _entity_id: &str,
        _account_id: &str,
        _date: Option<Date>,
        _new_units: Decimal,
        _old_units: Decimal,
        _dimension: Option<&(Arc<str>, Arc<DataValue>)>,
    ) -> Result<(), StorageError> {
        Err(StorageError::Other(
            "backend does not support dated inventory".into(),
        ))
    }
    fn get_unit_rate_id(&self, entity_id: &str, account_id: &str) -> Option<Arc<str>>;
    /// Use this in scripts and service endpoints so failures cannot become empty data.
    fn try_get_unit_rate_id(
        &self,
        entity_id: &str,
        account_id: &str,
    ) -> Result<Option<Arc<str>>, StorageError> {
        Ok(self.get_unit_rate_id(entity_id, account_id))
    }
    fn is_unit_account(&self, entity_id: &str, account_id: &str) -> bool;
}
