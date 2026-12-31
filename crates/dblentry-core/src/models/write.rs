use std::{collections::BTreeMap, sync::Arc};

use rust_decimal::Decimal;
use time::Date;

use super::DataValue;

#[derive(Debug, Clone, PartialEq)]
pub struct CreateJournalCommand {
    pub date: Date,
    pub description: Arc<str>,
    pub amount: Decimal,
    pub ledger_entries: Vec<LedgerEntryCommand>,
    pub dimensions: BTreeMap<Arc<str>, Arc<DataValue>>,
}

impl CreateJournalCommand {
    /// Check resolved amounts, including implicit amounts, unit prices and generated postings.
    pub fn validate_balance(&self) -> Result<(), crate::StorageError> {
        use crate::StorageError::UnbalancedJournal;
        let (mut debits, mut credits) = (Decimal::ZERO, Decimal::ZERO);
        let (mut has_debit, mut has_credit) = (false, false);
        for entry in &self.ledger_entries {
            let (total, amount) = match entry {
                LedgerEntryCommand::Debit { amount, .. } => {
                    has_debit = true;
                    (&mut debits, *amount)
                }
                LedgerEntryCommand::Credit { amount, .. } => {
                    has_credit = true;
                    (&mut credits, *amount)
                }
            };
            // Decimal can reduce scale to fit a sum. Never round away an imbalance.
            *total = total
                .checked_add(amount)
                .filter(|sum| {
                    sum.checked_sub(*total) == Some(amount)
                        && sum.checked_sub(amount) == Some(*total)
                })
                .ok_or_else(|| UnbalancedJournal("total exceeds decimal precision".into()))?;
        }
        if !has_debit || !has_credit {
            return Err(UnbalancedJournal(
                "both a debit and a credit are required".into(),
            ));
        }
        if debits != credits {
            return Err(UnbalancedJournal(format!(
                "total debits ({debits}) != total credits ({credits})"
            )));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum LedgerEntryCommand {
    Debit {
        account_id: Arc<str>,
        amount: Decimal,
        units: Option<Decimal>,
    },
    Credit {
        account_id: Arc<str>,
        amount: Decimal,
        units: Option<Decimal>,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub struct CreateRateCommand {
    pub id: Arc<str>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SetRateCommand {
    pub id: Arc<str>,
    pub date: Date,
    pub rate: Decimal,
}
