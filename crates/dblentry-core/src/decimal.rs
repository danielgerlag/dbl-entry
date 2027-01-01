//! Fixed-width amounts at the boundary, wider sums while entries can still cancel.
use crate::StorageError;
use bigdecimal::BigDecimal;
use rust_decimal::Decimal;

fn precision_error() -> StorageError {
    StorageError::AmountPrecision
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

    pub(crate) fn equals(&self, amount: Decimal) -> bool {
        self.0 == wide(amount)
    }

    pub fn finish(self) -> Result<Decimal, StorageError> {
        decimal_value(&self.into_exact_string())
    }

    /// Keep the wide result intact across SQL function boundaries. Narrow it
    /// with decimal_value where a domain error can reach the caller.
    pub fn into_exact_string(self) -> String {
        self.0.normalized().to_plain_string()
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

/// Proportional lot allocation uses exact quotients when possible. Keep
/// 18 fractional places for recurring shares, or more for finer inputs.
pub(crate) fn proportional(
    part: Decimal,
    sold: Decimal,
    total: Decimal,
) -> Result<Decimal, StorageError> {
    if sold == total {
        return Ok(part);
    }
    if part == total {
        return Ok(sold);
    }
    let numerator = wide(part) * wide(sold);
    let quotient = &numerator / wide(total);
    if let Ok(value) = decimal_value(&quotient.normalized().to_plain_string()) {
        if wide(value) * wide(total) == numerator {
            return Ok(value);
        }
    }
    let scale = 18.max(part.scale()).max(sold.scale()).max(total.scale());
    let rounded = quotient.with_scale_round(scale.into(), bigdecimal::RoundingMode::HalfEven);
    let result = decimal_value(&rounded.normalized().to_plain_string())?;
    if !part.is_zero() && (result.is_zero() || result == part) {
        // A partial sale must not erase either side of a nonzero amount.
        return Err(precision_error());
    }
    Ok(result)
}

/// Round the cumulative allocation once, keeping intermediate products wide.
/// The last period receives the exact balance, even for sub-cent totals.
pub fn distribution_target(
    total: Decimal,
    elapsed: i64,
    weight: i64,
) -> Result<Decimal, StorageError> {
    if weight <= 0 || !(0..=weight).contains(&elapsed) {
        return Err(StorageError::Other("invalid distribution weights".into()));
    }
    if elapsed == weight {
        return Ok(total);
    }
    let target = (wide(total) * BigDecimal::from(elapsed) / BigDecimal::from(weight))
        .with_scale_round(2, bigdecimal::RoundingMode::HalfEven);
    let rounded = decimal_value(&target.normalized().to_plain_string())?;
    Ok(rounded.clamp(total.min(Decimal::ZERO), total.max(Decimal::ZERO)))
}
