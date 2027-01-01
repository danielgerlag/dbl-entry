use dblentry_core::decimal::{add_amount, multiply_amount};
use std::{ops::Bound, sync::Arc};

use rust_decimal::Decimal;

use crate::{
    ast::AccountType,
    evaluator::{EvaluationError, ExpressionEvaluationContext},
    function_registry::ScalarFunction,
    models::{DataValue, TrialBalanceItem},
    storage::StorageBackend,
};

type Dimension = (Arc<str>, Arc<DataValue>);

fn check_arity(
    name: &str,
    args: &[DataValue],
    min: usize,
    max: usize,
) -> Result<(), EvaluationError> {
    if !(min..=max).contains(&args.len()) {
        return Err(EvaluationError::InvalidArgumentCount(format!(
            "{name} received {} arguments",
            args.len()
        )));
    }
    Ok(())
}

fn extract_dimension_arg(
    args: &[DataValue],
    index: usize,
) -> Result<Option<&Dimension>, EvaluationError> {
    match args.get(index) {
        Some(DataValue::Dimension(dimension)) => Ok(Some(dimension)),
        None => Ok(None),
        _ => Err(EvaluationError::InvalidArgument("dimension".into())),
    }
}

pub struct Balance {
    storage: Arc<dyn StorageBackend>,
}

impl Balance {
    pub fn new(storage: Arc<dyn StorageBackend>) -> Self {
        Self { storage }
    }
}

impl ScalarFunction for Balance {
    fn call(
        &self,
        context: &ExpressionEvaluationContext,
        args: Vec<DataValue>,
    ) -> Result<DataValue, EvaluationError> {
        check_arity("balance", &args, 2, 3)?;
        let account_id = match args.first() {
            Some(DataValue::AccountId(id)) => id,
            _ => return Err(EvaluationError::InvalidArgument("account_id".to_string())),
        };

        let effective_date = match args.get(1) {
            Some(DataValue::Date(date)) => date,
            _ => {
                return Err(EvaluationError::InvalidArgument(
                    "effective_date".to_string(),
                ))
            }
        };

        let dimension = extract_dimension_arg(&args, 2)?;

        let result = self.storage.get_balance(
            context.get_entity_id(),
            account_id,
            *effective_date,
            dimension,
        )?;

        Ok(DataValue::Money(result))
    }
}

pub struct Statement {
    storage: Arc<dyn StorageBackend>,
}

impl Statement {
    pub fn new(storage: Arc<dyn StorageBackend>) -> Self {
        Self { storage }
    }
}

impl ScalarFunction for Statement {
    fn call(
        &self,
        context: &ExpressionEvaluationContext,
        args: Vec<DataValue>,
    ) -> Result<DataValue, EvaluationError> {
        check_arity("statement", &args, 3, 4)?;
        let account_id = match args.first() {
            Some(DataValue::AccountId(id)) => id,
            _ => return Err(EvaluationError::InvalidArgument("account_id".to_string())),
        };

        let from = match args.get(1) {
            Some(DataValue::Date(date)) => date,
            _ => return Err(EvaluationError::InvalidArgument("from".to_string())),
        };

        let to = match args.get(2) {
            Some(DataValue::Date(date)) => date,
            _ => return Err(EvaluationError::InvalidArgument("to".to_string())),
        };

        if to < from {
            return Err(EvaluationError::InvalidArgument(
                "statement end precedes start".into(),
            ));
        }
        let dimension = extract_dimension_arg(&args, 3)?;

        let result = self.storage.get_statement(
            context.get_entity_id(),
            account_id,
            Bound::Included(*from),
            Bound::Included(*to),
            dimension,
        )?;

        Ok(result)
    }
}

pub struct TrialBalance {
    storage: Arc<dyn StorageBackend>,
}

impl TrialBalance {
    pub fn new(storage: Arc<dyn StorageBackend>) -> Self {
        Self { storage }
    }
}

impl ScalarFunction for TrialBalance {
    fn call(
        &self,
        context: &ExpressionEvaluationContext,
        args: Vec<DataValue>,
    ) -> Result<DataValue, EvaluationError> {
        check_arity("trial_balance", &args, 1, 1)?;
        let effective_date = match args.first() {
            Some(DataValue::Date(dt)) => dt,
            _ => return Err(EvaluationError::InvalidArgument("date".to_string())),
        };

        let result =
            self.storage
                .report_balances(context.get_entity_id(), None, *effective_date)?;
        Ok(DataValue::TrialBalance(result))
    }
}

/// income_statement(from_date, to_date) — Returns net income/expense for the period.
/// Calculates change in income and expense account balances between two dates.
pub struct IncomeStatement {
    storage: Arc<dyn StorageBackend>,
}

impl IncomeStatement {
    pub fn new(storage: Arc<dyn StorageBackend>) -> Self {
        Self { storage }
    }
}

impl ScalarFunction for IncomeStatement {
    fn call(
        &self,
        context: &ExpressionEvaluationContext,
        args: Vec<DataValue>,
    ) -> Result<DataValue, EvaluationError> {
        check_arity("income_statement", &args, 2, 2)?;
        let from = match args.first() {
            Some(DataValue::Date(dt)) => *dt,
            _ => return Err(EvaluationError::InvalidArgument("from_date".to_string())),
        };

        let to = match args.get(1) {
            Some(DataValue::Date(dt)) => *dt,
            _ => return Err(EvaluationError::InvalidArgument("to_date".to_string())),
        };

        if to < from {
            return Err(EvaluationError::InvalidArgument(
                "income statement end precedes start".into(),
            ));
        }
        let mut items = self
            .storage
            .report_balances(context.get_entity_id(), Some(from), to)?;
        items.retain(|item| !item.balance.is_zero());
        let mut net = dblentry_core::decimal::ExactSum::default();
        for item in &items {
            net.push(if item.account_type == AccountType::Income {
                item.balance
            } else {
                -item.balance
            });
        }

        // Net income = income - expenses
        items.push(TrialBalanceItem {
            is_net_income: true,
            account_id: "NET_INCOME".into(),
            account_type: AccountType::Income,
            balance: net.finish()?,
        });

        Ok(DataValue::TrialBalance(items))
    }
}

/// account_count() — Returns the number of accounts.
pub struct AccountCount {
    storage: Arc<dyn StorageBackend>,
}

impl AccountCount {
    pub fn new(storage: Arc<dyn StorageBackend>) -> Self {
        Self { storage }
    }
}

impl ScalarFunction for AccountCount {
    fn call(
        &self,
        context: &ExpressionEvaluationContext,
        args: Vec<DataValue>,
    ) -> Result<DataValue, EvaluationError> {
        check_arity("account_count", &args, 0, 0)?;
        let count = self
            .storage
            .try_list_accounts(context.get_entity_id())?
            .len();
        Ok(DataValue::Int(count as i64))
    }
}

/// convert(amount, rate_name, date) — Converts an amount using an FX rate.
/// Example: convert(1000, usd_eur, 2023-07-01) multiplies 1000 by the usd_eur rate.
pub struct Convert {
    storage: Arc<dyn StorageBackend>,
}

impl Convert {
    pub fn new(storage: Arc<dyn StorageBackend>) -> Self {
        Self { storage }
    }
}

impl ScalarFunction for Convert {
    fn call(
        &self,
        context: &ExpressionEvaluationContext,
        args: Vec<DataValue>,
    ) -> Result<DataValue, EvaluationError> {
        check_arity("convert", &args, 3, 3)?;
        let amount = match args.first() {
            Some(DataValue::Money(m)) => *m,
            Some(DataValue::Int(i)) => Decimal::from(*i),
            _ => return Err(EvaluationError::InvalidArgument("amount".to_string())),
        };

        let rate_id = match args.get(1) {
            Some(DataValue::String(s)) => s.clone(),
            Some(DataValue::AccountId(s)) => s.clone(),
            _ => return Err(EvaluationError::InvalidArgument("rate_name".to_string())),
        };

        let date = match args.get(2) {
            Some(DataValue::Date(d)) => *d,
            _ => return Err(EvaluationError::InvalidArgument("date".to_string())),
        };

        let rate = self
            .storage
            .get_rate(context.get_entity_id(), &rate_id, date)?;
        Ok(DataValue::Money(multiply_amount(amount, rate)?))
    }
}

/// fx_rate(rate_name, date) — Returns the FX rate value at a given date.
pub struct FxRate {
    storage: Arc<dyn StorageBackend>,
}

impl FxRate {
    pub fn new(storage: Arc<dyn StorageBackend>) -> Self {
        Self { storage }
    }
}

impl ScalarFunction for FxRate {
    fn call(
        &self,
        context: &ExpressionEvaluationContext,
        args: Vec<DataValue>,
    ) -> Result<DataValue, EvaluationError> {
        check_arity("fx_rate", &args, 2, 2)?;
        let rate_id = match args.first() {
            Some(DataValue::String(s)) => s.clone(),
            Some(DataValue::AccountId(s)) => s.clone(),
            _ => return Err(EvaluationError::InvalidArgument("rate_name".to_string())),
        };

        let date = match args.get(1) {
            Some(DataValue::Date(d)) => *d,
            _ => return Err(EvaluationError::InvalidArgument("date".to_string())),
        };

        let rate = self
            .storage
            .get_rate(context.get_entity_id(), &rate_id, date)?;
        Ok(DataValue::Money(rate))
    }
}

/// round(value, decimal_places) — Rounds a monetary value to N decimal places.
pub struct Round;

impl ScalarFunction for Round {
    fn call(
        &self,
        _context: &ExpressionEvaluationContext,
        args: Vec<DataValue>,
    ) -> Result<DataValue, EvaluationError> {
        check_arity("round", &args, 1, 2)?;
        let value = match args.first() {
            Some(DataValue::Money(m)) => *m,
            Some(DataValue::Int(i)) => Decimal::from(*i),
            _ => return Err(EvaluationError::InvalidArgument("value".to_string())),
        };

        let places = match args.get(1) {
            Some(DataValue::Int(n)) => u32::try_from(*n)
                .map_err(|_| EvaluationError::InvalidArgument("decimal_places".into()))?,
            None => 2, // default to 2 decimal places
            _ => {
                return Err(EvaluationError::InvalidArgument(
                    "decimal_places".to_string(),
                ))
            }
        };

        Ok(DataValue::Money(value.round_dp(places)))
    }
}

/// abs(value) — Returns absolute value.
pub struct Abs;

impl ScalarFunction for Abs {
    fn call(
        &self,
        _context: &ExpressionEvaluationContext,
        args: Vec<DataValue>,
    ) -> Result<DataValue, EvaluationError> {
        check_arity("abs", &args, 1, 1)?;
        match args.first() {
            Some(DataValue::Money(m)) => Ok(DataValue::Money(m.abs())),
            Some(DataValue::Int(i)) => Ok(DataValue::Int(
                i.checked_abs().ok_or_else(crate::evaluator::overflow)?,
            )),
            _ => Err(EvaluationError::InvalidArgument("value".to_string())),
        }
    }
}

/// min(a, b) — Returns the smaller of two values.
pub struct Min;

impl ScalarFunction for Min {
    fn call(
        &self,
        _context: &ExpressionEvaluationContext,
        args: Vec<DataValue>,
    ) -> Result<DataValue, EvaluationError> {
        check_arity("min", &args, 2, 2)?;
        let a = match args.first() {
            Some(DataValue::Money(m)) => *m,
            Some(DataValue::Int(i)) => Decimal::from(*i),
            _ => return Err(EvaluationError::InvalidArgument("a".to_string())),
        };
        let b = match args.get(1) {
            Some(DataValue::Money(m)) => *m,
            Some(DataValue::Int(i)) => Decimal::from(*i),
            _ => return Err(EvaluationError::InvalidArgument("b".to_string())),
        };
        Ok(DataValue::Money(a.min(b)))
    }
}

/// max(a, b) — Returns the larger of two values.
pub struct Max;

impl ScalarFunction for Max {
    fn call(
        &self,
        _context: &ExpressionEvaluationContext,
        args: Vec<DataValue>,
    ) -> Result<DataValue, EvaluationError> {
        check_arity("max", &args, 2, 2)?;
        let a = match args.first() {
            Some(DataValue::Money(m)) => *m,
            Some(DataValue::Int(i)) => Decimal::from(*i),
            _ => return Err(EvaluationError::InvalidArgument("a".to_string())),
        };
        let b = match args.get(1) {
            Some(DataValue::Money(m)) => *m,
            Some(DataValue::Int(i)) => Decimal::from(*i),
            _ => return Err(EvaluationError::InvalidArgument("b".to_string())),
        };
        Ok(DataValue::Money(a.max(b)))
    }
}

/// units(account, date) — Returns total units held in a unit-tracked account.
pub struct Units {
    storage: Arc<dyn StorageBackend>,
}

impl Units {
    pub fn new(storage: Arc<dyn StorageBackend>) -> Self {
        Self { storage }
    }
}

impl ScalarFunction for Units {
    fn call(
        &self,
        context: &ExpressionEvaluationContext,
        args: Vec<DataValue>,
    ) -> Result<DataValue, EvaluationError> {
        check_arity("units", &args, 2, 3)?;
        let account_id = match args.first() {
            Some(DataValue::AccountId(id)) => id,
            _ => return Err(EvaluationError::InvalidArgument("account_id".to_string())),
        };

        let date = match args.get(1) {
            Some(DataValue::Date(d)) => *d,
            _ => return Err(EvaluationError::InvalidArgument("date".to_string())),
        };

        let dim = extract_dimension_arg(&args, 2)?;
        let total =
            self.storage
                .get_total_units_at(context.get_entity_id(), account_id, date, dim)?;
        Ok(DataValue::Money(total))
    }
}

/// market_value(account, date) — Returns units × rate at date.
pub struct MarketValue {
    storage: Arc<dyn StorageBackend>,
}

impl MarketValue {
    pub fn new(storage: Arc<dyn StorageBackend>) -> Self {
        Self { storage }
    }
}

impl ScalarFunction for MarketValue {
    fn call(
        &self,
        context: &ExpressionEvaluationContext,
        args: Vec<DataValue>,
    ) -> Result<DataValue, EvaluationError> {
        check_arity("market_value", &args, 2, 3)?;
        let account_id = match args.first() {
            Some(DataValue::AccountId(id)) => id,
            _ => return Err(EvaluationError::InvalidArgument("account_id".to_string())),
        };

        let date = match args.get(1) {
            Some(DataValue::Date(d)) => *d,
            _ => return Err(EvaluationError::InvalidArgument("date".to_string())),
        };

        let dim = extract_dimension_arg(&args, 2)?;
        let units =
            self.storage
                .get_total_units_at(context.get_entity_id(), account_id, date, dim)?;
        let rate_id = self
            .storage
            .try_get_unit_rate_id(context.get_entity_id(), account_id)?
            .ok_or_else(|| {
                EvaluationError::InvalidArgument(format!(
                    "Account @{} has no linked rate",
                    account_id
                ))
            })?;
        let rate = self
            .storage
            .get_rate(context.get_entity_id(), &rate_id, date)?;

        Ok(DataValue::Money(multiply_amount(units, rate)?))
    }
}

/// unrealized_gain(account, date) — Returns market_value - cost_basis (balance).
pub struct UnrealizedGain {
    storage: Arc<dyn StorageBackend>,
}

impl UnrealizedGain {
    pub fn new(storage: Arc<dyn StorageBackend>) -> Self {
        Self { storage }
    }
}

impl ScalarFunction for UnrealizedGain {
    fn call(
        &self,
        context: &ExpressionEvaluationContext,
        args: Vec<DataValue>,
    ) -> Result<DataValue, EvaluationError> {
        check_arity("unrealized_gain", &args, 2, 3)?;
        let account_id = match args.first() {
            Some(DataValue::AccountId(id)) => id,
            _ => return Err(EvaluationError::InvalidArgument("account_id".to_string())),
        };

        let date = match args.get(1) {
            Some(DataValue::Date(d)) => *d,
            _ => return Err(EvaluationError::InvalidArgument("date".to_string())),
        };

        let dim = extract_dimension_arg(&args, 2)?;
        // Use the same dated, filtered lots for both sides of the valuation.
        // Ledger signs depend on account type and older books may contain fees.
        let lots = self
            .storage
            .get_lots_at(context.get_entity_id(), account_id, date, dim)?;
        let mut units = dblentry_core::decimal::ExactSum::default();
        let mut basis = dblentry_core::decimal::ExactSum::default();
        for lot in lots {
            units.push(lot.units);
            basis.push(lot.total_cost);
        }
        let rate_id = self
            .storage
            .try_get_unit_rate_id(context.get_entity_id(), account_id)?
            .ok_or_else(|| {
                EvaluationError::InvalidArgument(format!(
                    "Account @{} has no linked rate",
                    account_id
                ))
            })?;
        let rate = self
            .storage
            .get_rate(context.get_entity_id(), &rate_id, date)?;
        let market_value = multiply_amount(units.finish()?, rate)?;
        Ok(DataValue::Money(add_amount(
            market_value,
            -basis.finish()?,
        )?))
    }
}

/// cost_basis(account, date) — Returns weighted average cost per unit.
pub struct CostBasis {
    storage: Arc<dyn StorageBackend>,
}

impl CostBasis {
    pub fn new(storage: Arc<dyn StorageBackend>) -> Self {
        Self { storage }
    }
}

impl ScalarFunction for CostBasis {
    fn call(
        &self,
        context: &ExpressionEvaluationContext,
        args: Vec<DataValue>,
    ) -> Result<DataValue, EvaluationError> {
        check_arity("cost_basis", &args, 2, 3)?;
        let account_id = match args.first() {
            Some(DataValue::AccountId(id)) => id,
            _ => return Err(EvaluationError::InvalidArgument("account_id".to_string())),
        };

        let date = match args.get(1) {
            Some(DataValue::Date(d)) => *d,
            _ => return Err(EvaluationError::InvalidArgument("date".to_string())),
        };

        let dim = extract_dimension_arg(&args, 2)?;
        let units =
            self.storage
                .get_total_units_at(context.get_entity_id(), account_id, date, dim)?;
        if units == Decimal::ZERO {
            return Ok(DataValue::Money(Decimal::ZERO));
        }

        let lots = self
            .storage
            .get_lots_at(context.get_entity_id(), account_id, date, dim)?;
        let mut total = dblentry_core::decimal::ExactSum::default();
        for lot in lots {
            total.push(lot.total_cost);
        }
        let total_cost = total.finish()?;

        Ok(DataValue::Money(total_cost.checked_div(units).ok_or_else(
            || EvaluationError::InvalidArgument("cost basis exceeds decimal precision".into()),
        )?))
    }
}

/// lots(account, date) — Returns list of open lots.
pub struct Lots {
    storage: Arc<dyn StorageBackend>,
}

impl Lots {
    pub fn new(storage: Arc<dyn StorageBackend>) -> Self {
        Self { storage }
    }
}

impl ScalarFunction for Lots {
    fn call(
        &self,
        context: &ExpressionEvaluationContext,
        args: Vec<DataValue>,
    ) -> Result<DataValue, EvaluationError> {
        check_arity("lots", &args, 2, 3)?;
        let account_id = match args.first() {
            Some(DataValue::AccountId(id)) => id,
            _ => return Err(EvaluationError::InvalidArgument("account_id".to_string())),
        };

        let date = match args.get(1) {
            Some(DataValue::Date(d)) => *d,
            _ => return Err(EvaluationError::InvalidArgument("date".to_string())),
        };

        let dim = extract_dimension_arg(&args, 2)?;
        let lots = self
            .storage
            .get_lots_at(context.get_entity_id(), account_id, date, dim)?;
        Ok(DataValue::Lots(lots))
    }
}
