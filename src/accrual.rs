//! Accumulate before rounding to cents, including repeating annual-rate divisions.
use crate::ast::Compounding;
use bigdecimal::{num_bigint::BigInt, BigDecimal, RoundingMode};
use dblentry_core::{decimal::decimal_value, StorageError};
use num_integer::Integer;
use rust_decimal::Decimal;

// Two ledger decimals multiply to at most 56 fractional digits. Compound
// interest can need arbitrarily many, so retain bounds instead of rounding
// a daily result and treating it as exact on the next day.
const SCALE: u32 = 64;

#[derive(Default)]
pub(crate) struct Accrued {
    lower: BigInt,
    upper: BigInt,
}

impl Accrued {
    pub(crate) fn add_day(
        &mut self,
        balance: Decimal,
        rate: Decimal,
        mode: Option<&Compounding>,
    ) -> Result<(), StorageError> {
        if rate.is_zero() {
            return Ok(());
        }
        // For an effective rate n/d, the new accrual is
        // (previous * factor + posted_balance * n) / d.
        // Simple interest uses factor=d, compounding uses factor=d+n.
        let n = rate.mantissa();
        let mut d = BigInt::from(10).pow(rate.scale());
        if mode == Some(&Compounding::Daily) {
            d *= 365;
        }
        let factor = if mode.is_some() { &d + n } else { d.clone() };
        let base = BigInt::from(10).pow(SCALE - balance.scale()) * balance.mantissa() * n;
        let a = &self.lower * &factor + &base;
        let b = &self.upper * factor + base;
        // A sufficiently negative rate reverses the endpoints.
        let (lo, hi) = if a <= b { (a, b) } else { (b, a) };
        self.lower = lo.div_floor(&d);
        self.upper = hi.div_ceil(&d);
        // Bound growth on long runs of extreme compound rates. Even with
        // SCALE fractional places this leaves over 89 whole-number digits.
        if self.lower.bits().max(self.upper.bits()) > 512 {
            return Err(StorageError::AmountPrecision);
        }
        Ok(())
    }

    pub(crate) fn finish(self) -> Result<Decimal, StorageError> {
        let cents =
            |v| BigDecimal::new(v, SCALE.into()).with_scale_round(2, RoundingMode::HalfEven);
        let amount = cents(self.lower);
        if amount != cents(self.upper) {
            // No unique cent can be proven. Never guess which side of a tie wins.
            return Err(StorageError::AmountPrecision);
        }
        decimal_value(&amount.normalized().to_plain_string())
    }
}
