//! Compute a sale against an ordered, filtered set of open lots before
//! touching storage. SQL callers keep their locks until the plan is applied.
use crate::{
    decimal::{add_amount, multiply_amount, proportional, ExactSum},
    CostMethod, StorageError,
};
use rust_decimal::Decimal;

#[derive(Clone, Copy)]
pub struct Holding {
    pub units: Decimal,
    /// Pre-upgrade lots only have a price. Keep that representation for
    /// FIFO/LIFO until a carrying amount is needed for averaging.
    pub cost: Option<Decimal>,
}

impl Holding {
    pub fn total(self, price: Decimal) -> Result<Decimal, StorageError> {
        match self.cost {
            Some(cost) => Ok(cost),
            None => self.units.checked_mul(price).ok_or_else(precision_error),
        }
    }
}

pub struct Depletion<K> {
    pub cost: Decimal,
    pub remaining: Vec<(K, Holding)>,
}

fn precision_error() -> StorageError {
    StorageError::Other("Lot allocation exceeds decimal precision".into())
}

/// Lots are (key, holding, unit cost), oldest acquisition first.
pub fn plan<K>(
    mut lots: Vec<(K, Holding, Decimal)>,
    units: Decimal,
    method: &CostMethod,
) -> Result<Depletion<K>, StorageError> {
    if units <= Decimal::ZERO {
        return Err(StorageError::Other("Sale quantity must be positive".into()));
    }
    let mut available = ExactSum::default();
    for (_, lot, _) in &lots {
        available.push(lot.units);
    }
    if !available.covers(units) {
        return Err(StorageError::Other("Insufficient units".into()));
    }

    if available.equals(units) {
        // No allocation is needed. Only the final total must fit, even
        // when a prefix of the quantities or costs exceeds Decimal.
        let mut cost = ExactSum::default();
        let mut remaining = Vec::with_capacity(lots.len());
        for (id, lot, price) in lots {
            cost.push(lot.total(price)?);
            remaining.push((
                id,
                Holding {
                    units: Decimal::ZERO,
                    cost: Some(Decimal::ZERO),
                },
            ));
        }
        return Ok(Depletion {
            cost: cost.finish()?,
            remaining,
        });
    }

    if matches!(method, CostMethod::Average) {
        return average(lots, units, available.finish()?);
    }
    if matches!(method, CostMethod::Lifo) {
        lots.reverse();
    }
    let mut needed = units;
    let mut cost = ExactSum::default();
    let mut remaining = Vec::new();
    for (id, lot, price) in lots {
        if needed.is_zero() {
            break;
        }
        let take = lot.units.min(needed);
        let charge = match lot.cost {
            Some(value) => proportional(value, take, lot.units)?,
            None => multiply_amount(take, price)?,
        };
        cost.push(charge);
        remaining.push((
            id,
            Holding {
                units: add_amount(lot.units, -take)?,
                cost: lot
                    .cost
                    .map(|value| add_amount(value, -charge))
                    .transpose()?,
            },
        ));
        needed = add_amount(needed, -take)?;
    }
    Ok(Depletion {
        cost: cost.finish()?,
        remaining,
    })
}

fn average<K>(
    lots: Vec<(K, Holding, Decimal)>,
    units: Decimal,
    total: Decimal,
) -> Result<Depletion<K>, StorageError> {
    // Allocate quantities and money independently. Taking a third of a lot
    // may need rounding even when the weighted sale cost is an exact integer.
    // Cumulative targets ensure the deltas sum to one weighted charge.
    let (mut quantity, mut value) = (Decimal::ZERO, Decimal::ZERO);
    let (mut sold, mut charged) = (Decimal::ZERO, Decimal::ZERO);
    let mut remaining = Vec::with_capacity(lots.len());
    for (id, lot, price) in lots {
        let cost = lot.total(price)?;
        quantity = add_amount(quantity, lot.units)?;
        value = add_amount(value, cost)?;
        let target_units = proportional(quantity, units, total)?;
        let target_cost = proportional(value, units, total)?;
        let take = add_amount(target_units, -sold)?;
        let charge = add_amount(target_cost, -charged)?;
        let left = add_amount(lot.units, -take)?;
        let basis = add_amount(cost, -charge)?;
        if take < Decimal::ZERO
            || left < Decimal::ZERO
            || (left.is_zero() && !basis.is_zero())
            || (take.is_zero() && !charge.is_zero())
            || charge < cost.min(Decimal::ZERO)
            || charge > cost.max(Decimal::ZERO)
        {
            return Err(precision_error());
        }
        remaining.push((
            id,
            Holding {
                units: left,
                cost: Some(basis),
            },
        ));
        sold = target_units;
        charged = target_cost;
    }
    Ok(Depletion {
        cost: charged,
        remaining,
    })
}
