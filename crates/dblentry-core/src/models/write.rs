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
    /// Validate both sides before allocating a sequence or writing any legs.
    pub fn validate_unit_accounts(
        &self,
        mut tracks_units: impl FnMut(&str) -> Result<bool, crate::StorageError>,
    ) -> Result<(), crate::StorageError> {
        for leg in &self.ledger_entries {
            if let LedgerEntryCommand::Debit {
                units: Some(_),
                account_id,
                ..
            }
            | LedgerEntryCommand::Credit {
                units: Some(_),
                account_id,
                ..
            }
            | LedgerEntryCommand::SaleCredit { account_id, .. } = leg
            {
                if !tracks_units(account_id)? {
                    return Err(crate::StorageError::Other(format!(
                        "Account @{account_id} is not a unit account"
                    )));
                }
            }
        }
        Ok(())
    }

    /// Check resolved amounts, including implicit amounts, unit prices and generated postings.
    pub fn validate_balance(&self) -> Result<(), crate::StorageError> {
        self.balanced_total().map(|_| ())
    }

    /// Generated journals must post their calculated amount on each side.
    /// Ordinary compound journals may use a different header amount.
    pub fn validate_generated_amount(&self) -> Result<(), crate::StorageError> {
        let total = self.balanced_total()?;
        if total != self.amount {
            return Err(crate::StorageError::UnbalancedJournal(format!(
                "posting total {total} differs from calculated amount {}",
                self.amount
            )));
        }
        Ok(())
    }

    fn balanced_total(&self) -> Result<Decimal, crate::StorageError> {
        use crate::StorageError::UnbalancedJournal;
        let (mut debits, mut credits) = (Decimal::ZERO, Decimal::ZERO);
        let (mut has_debit, mut has_credit) = (false, false);
        for entry in &self.ledger_entries {
            let (total, amount) = match entry {
                LedgerEntryCommand::Debit { amount, .. } => {
                    has_debit = true;
                    (&mut debits, *amount)
                }
                LedgerEntryCommand::Credit { amount, .. }
                | LedgerEntryCommand::SaleCredit { amount, .. } => {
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
        Ok(debits)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum LedgerEntryCommand {
    /// The carrying cost of a SELL allocation already depleted in this transaction.
    SaleCredit {
        account_id: Arc<str>,
        amount: Decimal,
    },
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

/// Inventory effects of ordinary journal legs. SELL plans depletion separately.
pub enum LotAction {
    Purchase {
        units: Decimal,
        cost: Decimal,
        price: Decimal,
    },
    Deplete {
        amount: Decimal,
        units: Decimal,
        method: super::CostMethod,
    },
}

impl LedgerEntryCommand {
    pub fn account_id(&self) -> &Arc<str> {
        match self {
            Self::Debit { account_id, .. }
            | Self::Credit { account_id, .. }
            | Self::SaleCredit { account_id, .. } => account_id,
        }
    }

    /// Ledger balances are positive on an account's normal side.
    pub fn signed_amount(&self, account_type: &super::AccountType) -> Decimal {
        use super::AccountType::*;
        let debit = match self {
            Self::Debit { amount, .. } => *amount,
            Self::Credit { amount, .. } | Self::SaleCredit { amount, .. } => -*amount,
        };
        match account_type {
            Asset | Expense => debit,
            Liability | Income | Equity => -debit,
        }
    }

    pub fn lot_action(&self) -> Result<Option<LotAction>, crate::StorageError> {
        use crate::StorageError;
        // Called only for accounts with a linked unit rate. SELL has already
        // removed its lots, so its carrying credit must not deplete them again.
        let (units, amount, purchase) = match self {
            Self::SaleCredit { .. } => return Ok(None),
            Self::Debit { units, amount, .. } => (units, *amount, true),
            Self::Credit { units, amount, .. } => (units, *amount, false),
        };
        let units = units.ok_or_else(|| {
            StorageError::Other(format!(
                "Unit account @{} requires a quantity",
                self.account_id()
            ))
        })?;
        if units <= Decimal::ZERO {
            return Err(StorageError::Other("Journal units must be positive".into()));
        }
        Ok(Some(if purchase {
            LotAction::Purchase {
                units,
                cost: amount,
                price: amount
                    .checked_div(units)
                    .ok_or_else(|| StorageError::Other("invalid unit cost".into()))?,
            }
        } else {
            LotAction::Deplete {
                amount,
                units,
                method: super::CostMethod::Fifo,
            }
        }))
    }
}
