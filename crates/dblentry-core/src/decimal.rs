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

/// Evaluate base^(p/q) only when its reduced q-th root and the final
/// power are exact ledger amounts. Never approximate via exp(p/q * ln(base)).
pub fn fractional_power(base: Decimal, exponent: Decimal) -> Result<Decimal, StorageError> {
    use bigdecimal::num_bigint::BigUint;

    let mut power = exponent.mantissa().unsigned_abs();
    let mut degree = 10_u128.pow(exponent.scale());
    // A decimal denominator has only factors of two and five.
    for factor in [2, 5] {
        while degree.is_multiple_of(factor) && power.is_multiple_of(factor) {
            degree /= factor;
            power /= factor;
        }
    }
    if base.is_sign_negative() && !base.is_zero() && degree.is_multiple_of(2) {
        return Err(StorageError::Other("even root of a negative number".into()));
    }
    if power == 0 {
        return Ok(Decimal::ONE);
    }
    if base.is_zero() {
        return if exponent.is_sign_negative() {
            Err(precision_error())
        } else {
            Ok(Decimal::ZERO)
        };
    }
    let base = base.normalize();
    if base.abs() == Decimal::ONE {
        return Ok(if power.is_multiple_of(2) {
            Decimal::ONE
        } else {
            base
        });
    }

    // A normalized decimal with a finite decimal root has a scale divisible
    // by the degree. A coefficient above one raised to degree 96 exceeds 96 bits.
    if degree > 96 || !u128::from(base.scale()).is_multiple_of(degree) {
        return Err(precision_error());
    }
    let degree = degree as u32;
    let coefficient = BigUint::from(base.mantissa().unsigned_abs());
    let root = coefficient.nth_root(degree);
    if root.pow(degree) != coefficient {
        return Err(precision_error());
    }
    let value = i128::try_from(root).map_err(|_| precision_error())?;
    let mut factor =
        Decimal::from_i128_with_scale(value * base.mantissa().signum(), base.scale() / degree);
    if exponent.is_sign_negative() {
        let inverse = Decimal::ONE
            .checked_div(factor)
            .ok_or_else(precision_error)?;
        if multiply_amount(inverse, factor)? != Decimal::ONE {
            return Err(precision_error());
        }
        factor = inverse;
    }
    let mut result = Decimal::ONE;
    while power > 0 {
        if power % 2 == 1 {
            result = multiply_amount(result, factor)?;
        }
        power /= 2;
        if power > 0 {
            factor = multiply_amount(factor, factor)?;
        }
    }
    Ok(result)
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
