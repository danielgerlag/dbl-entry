//! Keep the carrying credit inseparable from its sale. An ordinary journal
//! cannot claim that a zero-quantity leg has already removed the lots.
use crate::{
    decimal::{add_amount, multiply_amount},
    depletion::Dimensions,
    models::write::LotAction,
    CostMethod, CreateJournalCommand, LedgerEntryCommand, StorageBackend, StorageError,
    TransactionId,
};
use rust_decimal::Decimal;
use std::sync::Arc;
use time::Date;

/// A backend receives this by value. Only this module can issue the exception
/// for a carrying credit, bound to one store, transaction and immutable journal.
pub struct Posting<'a> {
    entity: &'a str,
    command: &'a CreateJournalCommand,
    sale: Option<(&'a dyn StorageBackend, TransactionId, &'a str)>,
}

impl<'a> Posting<'a> {
    pub(crate) fn ordinary(entity: &'a str, command: &'a CreateJournalCommand) -> Self {
        Self {
            entity,
            command,
            sale: None,
        }
    }

    pub fn details(
        &self,
        store: &dyn StorageBackend,
    ) -> Result<(&str, &CreateJournalCommand), StorageError> {
        if let Some((owner, id, _)) = self.sale {
            if !std::ptr::addr_eq(owner, store) || !store.is_current_transaction(id) {
                return Err(StorageError::NoActiveTransaction);
            }
        }
        Ok((self.entity, self.command))
    }

    /// Only called for unit-tracked accounts. The two monetary destinations
    /// were checked before depletion and cannot be the sold account.
    pub fn lot_action(&self, leg: &LedgerEntryCommand) -> Result<Option<LotAction>, StorageError> {
        if let Some((_, _, account)) = self.sale {
            if leg.account_id().as_ref() == account {
                return Ok(None);
            }
        }
        let action = leg.lot_action()?.ok_or_else(|| {
            StorageError::Other(format!(
                "Unit account @{} requires a quantity",
                leg.account_id()
            ))
        })?;
        Ok(Some(action))
    }
}

pub struct SaleCommand<'a> {
    pub account: &'a Arc<str>,
    pub proceeds: &'a Arc<str>,
    pub gain_loss: &'a Arc<str>,
    pub method: &'a CostMethod,
    pub units: Decimal,
    pub price: Decimal,
    pub date: Date,
    pub description: Arc<str>,
    pub dimensions: Dimensions,
}

struct SaleTransaction<'a> {
    store: &'a dyn StorageBackend,
    active: Option<TransactionId>,
}

impl Drop for SaleTransaction<'_> {
    fn drop(&mut self) {
        if let Some(id) = self.active {
            let _ = self.store.rollback_transaction(id);
        }
    }
}

impl SaleCommand<'_> {
    /// Return the number of posted dimension groups. Also safe as a direct
    /// storage call or a savepoint inside a caller's transaction.
    pub fn execute(&self, store: &dyn StorageBackend, entity: &str) -> Result<usize, StorageError> {
        multiply_amount(self.units, self.price)?;
        let _session = store.script_lock().map(|lock| lock.lock());
        let id = store.begin_transaction()?;
        let mut tx = SaleTransaction {
            store,
            active: Some(id),
        };
        store.prepare_script(&[entity])?;
        store.require_entity(entity)?;
        for dest in [self.proceeds, self.gain_loss] {
            if dest == self.account || store.try_get_unit_rate_id(entity, dest)?.is_some() {
                return Err(StorageError::Other(format!(
                    "SELL destination @{dest} must not track units"
                )));
            }
        }
        let sale = store.deplete_with_allocations(
            entity,
            self.account,
            Some(self.date),
            self.units,
            self.method,
            &self.dimensions,
        )?;
        let count = sale.portions.len();
        for portion in sale.portions {
            let proceeds = multiply_amount(portion.units, self.price)?;
            let gain = add_amount(proceeds, -portion.cost)?;
            let mut entries = vec![
                LedgerEntryCommand::Debit {
                    account_id: self.proceeds.clone(),
                    amount: proceeds,
                    units: None,
                },
                LedgerEntryCommand::Credit {
                    account_id: self.account.clone(),
                    amount: portion.cost,
                    units: None,
                },
            ];
            if gain > Decimal::ZERO {
                entries.push(LedgerEntryCommand::Credit {
                    account_id: self.gain_loss.clone(),
                    amount: gain,
                    units: None,
                });
            } else if gain < Decimal::ZERO {
                entries.push(LedgerEntryCommand::Debit {
                    account_id: self.gain_loss.clone(),
                    amount: -gain,
                    units: None,
                });
            }
            let command = CreateJournalCommand {
                date: self.date,
                description: self.description.clone(),
                amount: proceeds,
                dimensions: portion.dimensions,
                ledger_entries: entries,
            };
            store.post_journal(Posting {
                entity,
                command: &command,
                sale: Some((store, id, self.account)),
            })?;
        }
        store.commit_transaction(id)?;
        tx.active = None;
        Ok(count)
    }
}
