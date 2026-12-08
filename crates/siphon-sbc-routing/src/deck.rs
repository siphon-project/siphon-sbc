//! Rate decks: prefixes priced with dated versions.
//!
//! One deck is a carrier's buy deck or a customer's sell deck. A prefix can carry several
//! versions, each effective from an instant, so next month's price change is loaded now and takes
//! over by itself.

use jiff::Timestamp;

use crate::money::Rate;
use crate::prefix::{Prefix, PrefixError, PrefixTable};

/// One row of a deck as imported: a prefix, its rate and the instant it takes effect.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeckRow {
    /// The prefix the rate applies to.
    pub prefix: Prefix,
    /// The rate.
    pub rate: Rate,
    /// The rate applies from this instant (inclusive) until a later version of the prefix.
    pub effective_from: Timestamp,
}

#[derive(Debug, Clone)]
struct Version {
    effective_from: Timestamp,
    rate: Rate,
}

/// What a lookup found: the prefix that matched and the rate effective at the lookup instant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RateMatch<'deck> {
    /// The matched prefix.
    pub prefix: &'deck Prefix,
    /// The rate effective at the lookup instant.
    pub rate: &'deck Rate,
    /// When that version took effect.
    pub effective_from: Timestamp,
}

/// A set of dated rate versions per prefix.
#[derive(Debug, Clone, Default)]
pub struct RateDeck {
    table: PrefixTable<Vec<Version>>,
}

impl RateDeck {
    /// An empty deck.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds a row. A second row for the same prefix and the same `effective_from` replaces the
    /// first, so re-importing a deck is idempotent.
    pub fn insert(&mut self, row: DeckRow) {
        let version = Version {
            effective_from: row.effective_from,
            rate: row.rate,
        };
        if let Some(versions) = self.table.get_mut(&row.prefix) {
            match versions.binary_search_by_key(&version.effective_from, |held| held.effective_from)
            {
                Ok(index) => versions[index] = version,
                Err(index) => versions.insert(index, version),
            }
        } else {
            self.table.insert(row.prefix, vec![version]);
        }
    }

    /// How many prefixes the deck holds, however many versions each has.
    #[must_use]
    pub fn prefix_count(&self) -> usize {
        self.table.len()
    }

    /// The rate for `destination` at `now`: the longest prefix that has a version effective at
    /// `now`, and on that prefix the latest version with `effective_from <= now`.
    ///
    /// A prefix whose versions all start in the future is skipped, not matched: otherwise
    /// loading next month's price for `316` would leave `31` calls with no route until then.
    ///
    /// # Errors
    ///
    /// [`PrefixError`] when `destination` is not 1 to 15 digits.
    pub fn lookup(
        &self,
        destination: &str,
        now: Timestamp,
    ) -> Result<Option<RateMatch<'_>>, PrefixError> {
        if destination.is_empty() {
            return Err(PrefixError::Empty);
        }
        let mut length = destination.len();
        while length > 0 {
            // The first probe validates the whole destination, so the later slices are ASCII.
            let Some((prefix, versions)) = self.table.longest_match(&destination[..length])? else {
                return Ok(None);
            };
            if let Some(version) = versions
                .iter()
                .rev()
                .find(|version| version.effective_from <= now)
            {
                return Ok(Some(RateMatch {
                    prefix,
                    rate: &version.rate,
                    effective_from: version.effective_from,
                }));
            }
            length = prefix.as_str().len() - 1;
        }
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::money::{Currency, Money};

    fn at(second: i64) -> Timestamp {
        Timestamp::from_second(second).unwrap()
    }

    fn rate(per_minute_micros: i64) -> Rate {
        Rate::new(
            Money::from_micros(per_minute_micros),
            Currency::new("EUR").unwrap(),
            60,
            60,
        )
        .unwrap()
    }

    fn row(prefix: &str, per_minute_micros: i64, effective_from: i64) -> DeckRow {
        DeckRow {
            prefix: Prefix::new(prefix).unwrap(),
            rate: rate(per_minute_micros),
            effective_from: at(effective_from),
        }
    }

    fn found(deck: &RateDeck, destination: &str, now: i64) -> Option<(String, i64)> {
        deck.lookup(destination, at(now))
            .unwrap()
            .map(|found| (found.prefix.to_string(), found.rate.per_minute().micros()))
    }

    #[test]
    fn longest_prefix_wins() {
        let mut deck = RateDeck::new();
        deck.insert(row("31", 10_000, 0));
        deck.insert(row("3120", 20_000, 0));
        assert_eq!(
            found(&deck, "31201234567", 5),
            Some(("3120".into(), 20_000))
        );
        assert_eq!(found(&deck, "31701234567", 5), Some(("31".into(), 10_000)));
        assert_eq!(found(&deck, "44201234567", 5), None);
    }

    #[test]
    fn latest_effective_version_is_used() {
        let mut deck = RateDeck::new();
        // Inserted out of order on purpose.
        deck.insert(row("31", 30_000, 200));
        deck.insert(row("31", 10_000, 0));
        deck.insert(row("31", 20_000, 100));
        assert_eq!(found(&deck, "31201234567", 0), Some(("31".into(), 10_000)));
        assert_eq!(found(&deck, "31201234567", 99), Some(("31".into(), 10_000)));
        assert_eq!(
            found(&deck, "31201234567", 100),
            Some(("31".into(), 20_000))
        );
        assert_eq!(
            found(&deck, "31201234567", 199),
            Some(("31".into(), 20_000))
        );
        assert_eq!(
            found(&deck, "31201234567", 200),
            Some(("31".into(), 30_000))
        );
        assert_eq!(
            found(&deck, "31201234567", 9_999),
            Some(("31".into(), 30_000))
        );
    }

    #[test]
    fn nothing_before_the_first_version() {
        let mut deck = RateDeck::new();
        deck.insert(row("31", 10_000, 100));
        assert_eq!(found(&deck, "31201234567", 99), None);
        assert_eq!(
            found(&deck, "31201234567", 100),
            Some(("31".into(), 10_000))
        );
    }

    #[test]
    fn future_only_prefix_does_not_shadow_a_shorter_one() {
        let mut deck = RateDeck::new();
        deck.insert(row("31", 10_000, 0));
        deck.insert(row("3120", 20_000, 1_000));
        // Before 3120 takes effect the shorter prefix answers.
        assert_eq!(
            found(&deck, "31201234567", 999),
            Some(("31".into(), 10_000))
        );
        // Positive control: from its effective instant the longer prefix wins.
        assert_eq!(
            found(&deck, "31201234567", 1_000),
            Some(("3120".into(), 20_000))
        );
    }

    #[test]
    fn skipping_continues_past_several_future_prefixes() {
        let mut deck = RateDeck::new();
        deck.insert(row("3", 5_000, 0));
        deck.insert(row("312", 7_000, 500));
        deck.insert(row("3120", 20_000, 1_000));
        assert_eq!(found(&deck, "31201234567", 10), Some(("3".into(), 5_000)));
        assert_eq!(
            found(&deck, "31201234567", 600),
            Some(("312".into(), 7_000))
        );
        assert_eq!(
            found(&deck, "31201234567", 1_000),
            Some(("3120".into(), 20_000))
        );
    }

    #[test]
    fn same_prefix_and_instant_replaces() {
        let mut deck = RateDeck::new();
        deck.insert(row("31", 10_000, 0));
        deck.insert(row("31", 12_000, 0));
        assert_eq!(deck.prefix_count(), 1);
        assert_eq!(found(&deck, "31201234567", 0), Some(("31".into(), 12_000)));
    }

    #[test]
    fn invalid_destination_is_an_error_not_no_match() {
        let deck = RateDeck::new();
        assert_eq!(deck.lookup("", at(0)).unwrap_err(), PrefixError::Empty);
        assert!(matches!(
            deck.lookup("31x", at(0)),
            Err(PrefixError::NotADigit { .. })
        ));
        assert!(matches!(
            deck.lookup("1234567890123456", at(0)),
            Err(PrefixError::TooLong { .. })
        ));
        // Positive control.
        assert_eq!(deck.lookup("31201234567", at(0)), Ok(None));
    }
}
