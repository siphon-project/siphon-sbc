//! Money, currencies and per-minute rates with billing increments.
//!
//! Money is an integer count of micro-units (1e-6 of a currency unit) so that sums and
//! comparisons are exact: a float would make "buy is not above sell minus margin" depend on
//! rounding. Nothing in this crate uses a float.

use std::fmt;

/// A signed amount in micro-units (1e-6 of a currency unit). Signed because a margin can be
/// negative.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Money(i64);

impl Money {
    /// Zero.
    pub const ZERO: Self = Self(0);

    /// An amount of `micros` micro-units.
    #[must_use]
    pub const fn from_micros(micros: i64) -> Self {
        Self(micros)
    }

    /// The amount in micro-units.
    #[must_use]
    pub const fn micros(self) -> i64 {
        self.0
    }

    /// `self - other`, saturating at the `i64` bounds. A saturated margin still compares
    /// correctly against any real price, which is all the margin guard needs.
    #[must_use]
    pub const fn saturating_sub(self, other: Self) -> Self {
        Self(self.0.saturating_sub(other.0))
    }
}

impl fmt::Display for Money {
    /// Whole units, a point and six decimals: `1.100000`.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let sign = if self.0 < 0 { "-" } else { "" };
        let magnitude = self.0.unsigned_abs();
        write!(
            formatter,
            "{sign}{}.{:06}",
            magnitude / 1_000_000,
            magnitude % 1_000_000
        )
    }
}

/// Why a currency code is not valid.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0:?} is not an ISO 4217 alphabetic code (three uppercase ASCII letters)")]
pub struct CurrencyError(pub String);

/// An ISO 4217 alphabetic currency code: three uppercase ASCII letters.
///
/// Only the shape is checked, not membership of the current ISO list, which changes and which
/// the operator's rate import is the authority on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Currency([u8; 3]);

impl Currency {
    /// Validates `code`.
    ///
    /// # Errors
    ///
    /// [`CurrencyError`] unless it is exactly three characters, each `A`-`Z`.
    pub fn new(code: &str) -> Result<Self, CurrencyError> {
        match code.as_bytes() {
            [first, second, third] if code.bytes().all(|byte| byte.is_ascii_uppercase()) => {
                Ok(Self([*first, *second, *third]))
            }
            _ => Err(CurrencyError(code.to_owned())),
        }
    }

    /// The three-letter code.
    #[must_use]
    pub fn as_str(&self) -> &str {
        // Construction guarantees ASCII, so this never takes the fallback.
        std::str::from_utf8(&self.0).unwrap_or("???")
    }
}

impl fmt::Display for Currency {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Why a rate or a charge could not be built.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum MoneyError {
    /// A billing increment of zero seconds would divide by zero and bills nothing sensible.
    #[error("billing increments must be at least one second")]
    ZeroIncrement,
    /// A negative price. A rate deck prices a minute; a credit is not a rate.
    #[error("a per-minute price cannot be negative")]
    NegativePrice,
    /// The charge does not fit in [`Money`].
    #[error("the charge overflows")]
    Overflow,
}

/// A per-minute price with billing increments.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rate {
    per_minute: Money,
    currency: Currency,
    first_increment_seconds: u32,
    next_increment_seconds: u32,
}

impl Rate {
    /// A rate of `per_minute` in `currency`, billed in a first increment of
    /// `first_increment_seconds` and then steps of `next_increment_seconds` (60/60, 1/1, 30/6 ...).
    ///
    /// # Errors
    ///
    /// [`MoneyError::NegativePrice`] for a negative price, [`MoneyError::ZeroIncrement`] when
    /// either increment is below one second.
    pub const fn new(
        per_minute: Money,
        currency: Currency,
        first_increment_seconds: u32,
        next_increment_seconds: u32,
    ) -> Result<Self, MoneyError> {
        if per_minute.0 < 0 {
            return Err(MoneyError::NegativePrice);
        }
        if first_increment_seconds == 0 || next_increment_seconds == 0 {
            return Err(MoneyError::ZeroIncrement);
        }
        Ok(Self {
            per_minute,
            currency,
            first_increment_seconds,
            next_increment_seconds,
        })
    }

    /// The price of one minute.
    #[must_use]
    pub const fn per_minute(&self) -> Money {
        self.per_minute
    }

    /// The currency.
    #[must_use]
    pub const fn currency(&self) -> Currency {
        self.currency
    }

    /// The first billing increment in seconds.
    #[must_use]
    pub const fn first_increment_seconds(&self) -> u32 {
        self.first_increment_seconds
    }

    /// The following billing increments in seconds.
    #[must_use]
    pub const fn next_increment_seconds(&self) -> u32 {
        self.next_increment_seconds
    }

    /// The seconds billed for a call of `duration_seconds`: zero for an unanswered call, else
    /// the first increment, then the rest rounded up to whole next increments.
    #[must_use]
    pub fn billable_seconds(&self, duration_seconds: u64) -> u64 {
        if duration_seconds == 0 {
            return 0;
        }
        let first = u64::from(self.first_increment_seconds);
        if duration_seconds <= first {
            return first;
        }
        let next = u64::from(self.next_increment_seconds);
        first + (duration_seconds - first).div_ceil(next) * next
    }

    /// The charge for a call of `duration_seconds`: billable seconds times the per-minute price
    /// over 60, rounded up to the next micro-unit so a fraction of a micro-unit is never given
    /// away.
    ///
    /// # Errors
    ///
    /// [`MoneyError::Overflow`] when the charge does not fit in [`Money`].
    pub fn charge(&self, duration_seconds: u64) -> Result<Money, MoneyError> {
        let billable = u128::from(self.billable_seconds(duration_seconds));
        // The price is non-negative by construction, so unsigned_abs is the value.
        let price = u128::from(self.per_minute.0.unsigned_abs());
        let micros = (price * billable).div_ceil(60);
        i64::try_from(micros)
            .map(Money)
            .map_err(|_| MoneyError::Overflow)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn usd() -> Currency {
        Currency::new("USD").unwrap()
    }

    fn rate(per_minute_micros: i64, first: u32, next: u32) -> Rate {
        Rate::new(Money::from_micros(per_minute_micros), usd(), first, next).unwrap()
    }

    #[test]
    fn currency_accepts_three_uppercase_letters() {
        assert_eq!(Currency::new("EUR").unwrap().as_str(), "EUR");
        assert_eq!(Currency::new("USD").unwrap().to_string(), "USD");
    }

    #[test]
    fn currency_rejects_other_shapes() {
        for bad in ["", "US", "USDX", "usd", "Usd", "U5D", "€UR", "US ", "ÄÖÜ"] {
            assert_eq!(
                Currency::new(bad),
                Err(CurrencyError(bad.to_owned())),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn rate_rejects_zero_increments_and_negative_price() {
        assert_eq!(
            Rate::new(Money::from_micros(1), usd(), 0, 1),
            Err(MoneyError::ZeroIncrement)
        );
        assert_eq!(
            Rate::new(Money::from_micros(1), usd(), 1, 0),
            Err(MoneyError::ZeroIncrement)
        );
        assert_eq!(
            Rate::new(Money::from_micros(-1), usd(), 1, 1),
            Err(MoneyError::NegativePrice)
        );
        // Positive control: the smallest valid rate, and a free one.
        assert!(Rate::new(Money::from_micros(1), usd(), 1, 1).is_ok());
        assert!(Rate::new(Money::ZERO, usd(), 1, 1).is_ok());
    }

    #[test]
    fn money_displays_six_decimals() {
        assert_eq!(Money::from_micros(1_100_000).to_string(), "1.100000");
        assert_eq!(Money::from_micros(5).to_string(), "0.000005");
        assert_eq!(Money::from_micros(-250_000).to_string(), "-0.250000");
    }

    /// (per-minute micros, first, next, duration seconds, billable seconds, charge micros),
    /// each with the arithmetic that produced it.
    #[test]
    fn charge_matches_hand_computed_vectors() {
        let vectors: [(i64, u32, u32, u64, u64, i64); 14] = [
            // 60/60: 60 s -> 60 billable -> 0.6 * 60/60 = 0.600000
            (600_000, 60, 60, 60, 60, 600_000),
            // 60/60: 1 s -> first increment 60 -> 0.600000
            (600_000, 60, 60, 1, 60, 600_000),
            // 60/60: 61 s -> 60 + ceil(1/60)*60 = 120 -> 1.200000
            (600_000, 60, 60, 61, 120, 1_200_000),
            // 60/60: 120 s -> 60 + ceil(60/60)*60 = 120 -> 1.200000
            (600_000, 60, 60, 120, 120, 1_200_000),
            // 1/1: 45 s -> 45 -> 0.6 * 45/60 = 0.450000
            (600_000, 1, 1, 45, 45, 450_000),
            // 30/6: 61 s -> 30 + ceil(31/6)*6 = 30 + 36 = 66 -> 1.0 * 66/60 = 1.100000
            (1_000_000, 30, 6, 61, 66, 1_100_000),
            // 30/6: 1 s -> 30 -> 0.500000
            (1_000_000, 30, 6, 1, 30, 500_000),
            // 30/6: 30 s -> 30 -> 0.500000
            (1_000_000, 30, 6, 30, 30, 500_000),
            // 30/6: 31 s -> 30 + ceil(1/6)*6 = 36 -> 0.600000
            (1_000_000, 30, 6, 31, 36, 600_000),
            // 30/6: 36 s -> 30 + ceil(6/6)*6 = 36 -> 0.600000
            (1_000_000, 30, 6, 36, 36, 600_000),
            // 30/6: 37 s -> 30 + ceil(7/6)*6 = 42 -> 0.700000
            (1_000_000, 30, 6, 37, 42, 700_000),
            // unanswered: 0 s -> 0 billable -> 0
            (1_000_000, 30, 6, 0, 0, 0),
            // 1 micro/min, 1/1, 1 s: 1 * 1 / 60 = 0.0167 -> rounds up to 1 micro
            (1, 1, 1, 1, 1, 1),
            // 1 micro/min, 1/1, 61 s: 1 * 61 / 60 = 1.0167 -> rounds up to 2 micro
            (1, 1, 1, 61, 61, 2),
        ];
        for (price, first, next, duration, billable, charge) in vectors {
            let rate = rate(price, first, next);
            assert_eq!(
                rate.billable_seconds(duration),
                billable,
                "billable for {price}/{first}/{next} at {duration} s"
            );
            assert_eq!(
                rate.charge(duration),
                Ok(Money::from_micros(charge)),
                "charge for {price}/{first}/{next} at {duration} s"
            );
        }
    }

    #[test]
    fn exact_multiple_is_not_rounded_up() {
        // 60 micro/min, 60 s: 60 * 60 / 60 = 60 exactly, no extra micro-unit.
        assert_eq!(rate(60, 1, 1).charge(60), Ok(Money::from_micros(60)));
        // Positive control for the rounding: one second more is 60 * 61 / 60 = 61 exactly too,
        // while 59 micro/min * 1 s / 60 is a fraction and rounds up to 1.
        assert_eq!(rate(60, 1, 1).charge(61), Ok(Money::from_micros(61)));
        assert_eq!(rate(59, 1, 1).charge(1), Ok(Money::from_micros(1)));
    }

    #[test]
    fn huge_charge_overflows_instead_of_wrapping() {
        let rate = rate(i64::MAX, 1, 1);
        assert_eq!(rate.charge(u64::MAX), Err(MoneyError::Overflow));
        // Positive control: a small duration at the same price is representable.
        assert!(rate.charge(30).is_ok());
    }
}
