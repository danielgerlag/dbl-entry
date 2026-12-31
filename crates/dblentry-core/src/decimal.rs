//! Fixed-width amounts at the boundary, wider sums while entries can still cancel.
use crate::StorageError;
use bigdecimal::BigDecimal;
use rust_decimal::Decimal;

fn precision_error() -> StorageError {
    StorageError::Other("amount exceeds decimal precision".into())
}

pub fn decimal_value(value: &str) -> Result<Decimal, StorageError> {
    Decimal::from_str_exact(value).or_else(|_| {
        // PostgreSQL NUMERIC preserves the maximum scale of its inputs. A
        // representable total can have more fractional zeros than Decimal fits.
        let (integer, fraction) = value.split_once('.').ok_or_else(precision_error)?;
        if integer.is_empty()
            || !fraction.ends_with('0')
            || !fraction.bytes().all(|c| c.is_ascii_digit())
        {
            return Err(precision_error());
        }
        let trimmed = value.trim_end_matches('0').trim_end_matches('.');
        Decimal::from_str_exact(trimmed).map_err(|_| precision_error())
    })
}

fn wide(amount: Decimal) -> BigDecimal {
    BigDecimal::new(amount.mantissa().into(), amount.scale().into())
}

#[derive(Debug, Clone, Default)]
pub struct ExactSum(BigDecimal);

impl ExactSum {
    pub fn push(&mut self, amount: Decimal) {
        self.0 += wide(amount);
    }

    pub fn merge(&mut self, other: &Self) {
        self.0 += &other.0;
    }

    pub fn finish(self) -> Result<Decimal, StorageError> {
        decimal_value(&self.0.normalized().to_plain_string())
    }
}

pub fn add_amount(a: Decimal, b: Decimal) -> Result<Decimal, StorageError> {
    a.checked_add(b)
        .filter(|sum| sum.checked_sub(a) == Some(b) && sum.checked_sub(b) == Some(a))
        .ok_or_else(precision_error)
}

pub fn multiply_amount(a: Decimal, b: Decimal) -> Result<Decimal, StorageError> {
    a.checked_mul(b)
        .filter(|product| wide(*product) == wide(a) * wide(b))
        .ok_or_else(precision_error)
}
