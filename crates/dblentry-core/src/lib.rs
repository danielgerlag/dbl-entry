//! Core types and traits for DblEntry storage backends.
//!
//! This crate provides the `StorageBackend` trait and all associated types,
//! enabling pluggable storage implementations in separate crates.

pub mod decimal;
pub mod depletion;
pub mod dimensions;
pub mod models;
pub mod receipts;
pub mod sale;
pub mod storage;
pub mod transactions;

// Re-export key types at crate root for convenience
pub use models::read::JournalEntry;
pub use models::write::{
    CreateJournalCommand, CreateRateCommand, LedgerEntryCommand, SetRateCommand,
};
pub use models::{
    AccountExpression, AccountType, CostMethod, DataValue, Lot, LotItem, StatementTxn,
    TrialBalanceItem,
};
pub use storage::{StorageBackend, StorageError, TransactionId};
