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

    pub fn covers(&self, amount: Decimal) -> bool {
        self.0 >= wide(amount)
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

/// Do not round the split ratio before scaling each lot (3 * (1 / 3) != 1).
#[derive(Clone, Copy)]
pub struct SplitRatio {
    new: Decimal,
    old: Decimal,
}

impl SplitRatio {
    pub fn new(new: Decimal, old: Decimal) -> Result<Self, StorageError> {
        if new <= Decimal::ZERO || old <= Decimal::ZERO {
            return Err(StorageError::Other(
                "split quantities must be positive".into(),
            ));
        }
        Ok(Self { new, old })
    }

    pub fn units(self, units: Decimal) -> Result<Decimal, StorageError> {
        let numerator = wide(units) * wide(self.new);
        let result = decimal_value(&(&numerator / wide(self.old)).normalized().to_plain_string())?;
        if wide(result) * wide(self.old) != numerator {
            return Err(precision_error());
        }
        Ok(result)
    }

    pub fn price(self, price: Decimal) -> Result<Decimal, StorageError> {
        // Per-unit prices can recur (e.g. 100 / 3). Round only the final
        // quotient to Decimal precision, never a nonzero cost down to zero.
        let quotient = wide(price) * wide(self.old) / wide(self.new);
        let result: Decimal = quotient
            .normalized()
            .to_plain_string()
            .parse()
            .map_err(|_| precision_error())?;
        if !price.is_zero() && result.is_zero() {
            return Err(precision_error());
        }
        Ok(result)
    }
}
