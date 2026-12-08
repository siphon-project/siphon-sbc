//! Digit prefixes and the longest-prefix lookup rate decks and routing plans are keyed by.
//!
//! A destination is a canonical E.164 number without the `+`: at most 15 digits (ITU-T E.164 §6).
//! A prefix is a leading run of those digits. A lookup takes the longest prefix present, so a deck
//! can price `31` (a country) and `316` (its mobile range) differently and a number in the mobile
//! range finds the more specific row.
//!
//! The table is a hash map probed from the longest candidate down. A number has at most 15
//! prefixes, so a lookup is at most 15 probes whatever the size of the deck, and inserting a row
//! never rebuilds anything.

use std::collections::HashMap;
use std::fmt;

/// The most digits an E.164 number has (ITU-T E.164 §6), and so the longest useful prefix.
pub const MAX_DIGITS: usize = 15;

/// Why a string is not a prefix or a destination number.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PrefixError {
    /// Nothing at all. An empty prefix would match every destination, which a deck says with an
    /// explicit catch-all route, not with an empty row.
    #[error("a prefix needs at least one digit")]
    Empty,
    /// More than [`MAX_DIGITS`] digits.
    #[error("{length} digits is longer than the {MAX_DIGITS} an E.164 number has")]
    TooLong {
        /// How many characters were given.
        length: usize,
    },
    /// A character other than `0`-`9`. Canonicalisation strips `+`, separators and dial prefixes
    /// before routing, so one arriving here is a bug upstream, not something to skip silently.
    #[error("{character:?} at position {position} is not a digit")]
    NotADigit {
        /// The offending character.
        character: char,
        /// Its zero-based position.
        position: usize,
    },
}

/// A validated run of 1 to 15 decimal digits.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Prefix(Box<str>);

impl Prefix {
    /// Validates `digits` as a prefix.
    ///
    /// # Errors
    ///
    /// [`PrefixError`] when it is empty, longer than [`MAX_DIGITS`], or holds a non-digit.
    pub fn new(digits: &str) -> Result<Self, PrefixError> {
        validate_digits(digits)?;
        Ok(Self(digits.into()))
    }

    /// The digits.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for Prefix {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

fn validate_digits(digits: &str) -> Result<(), PrefixError> {
    if digits.is_empty() {
        return Err(PrefixError::Empty);
    }
    let length = digits.chars().count();
    if length > MAX_DIGITS {
        return Err(PrefixError::TooLong { length });
    }
    match digits
        .chars()
        .enumerate()
        .find(|(_, character)| !character.is_ascii_digit())
    {
        Some((position, character)) => Err(PrefixError::NotADigit {
            character,
            position,
        }),
        None => Ok(()),
    }
}

/// Values keyed by [`Prefix`], looked up by longest match.
#[derive(Debug, Clone)]
pub struct PrefixTable<T> {
    rows: HashMap<Prefix, T>,
}

impl<T> Default for PrefixTable<T> {
    fn default() -> Self {
        Self {
            rows: HashMap::new(),
        }
    }
}

impl<T> PrefixTable<T> {
    /// An empty table.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Sets the value for `prefix`, returning the one it replaces.
    pub fn insert(&mut self, prefix: Prefix, value: T) -> Option<T> {
        self.rows.insert(prefix, value)
    }

    /// The value stored for exactly `prefix`, for updating it in place.
    pub fn get_mut(&mut self, prefix: &Prefix) -> Option<&mut T> {
        self.rows.get_mut(prefix)
    }

    /// How many prefixes the table holds.
    #[must_use]
    pub fn len(&self) -> usize {
        self.rows.len()
    }

    /// Whether the table holds no prefix.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    /// The longest prefix of `destination` in the table, with its value.
    ///
    /// `Ok(None)` when no prefix of the destination is present.
    ///
    /// # Errors
    ///
    /// [`PrefixError`] when `destination` is not 1 to 15 digits. An invalid destination is refused
    /// rather than reported as "no match", so a canonicalisation bug surfaces as itself instead of
    /// as a call rejected for having no route.
    pub fn longest_match(&self, destination: &str) -> Result<Option<(&Prefix, &T)>, PrefixError> {
        validate_digits(destination)?;
        // All digits are ASCII, so every byte offset is a character boundary.
        Ok((1..=destination.len())
            .rev()
            .find_map(|length| self.rows.get_key_value(&destination[..length])))
    }
}

impl std::borrow::Borrow<str> for Prefix {
    fn borrow(&self) -> &str {
        &self.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn table(rows: &[(&str, &'static str)]) -> PrefixTable<&'static str> {
        let mut table = PrefixTable::new();
        for (digits, value) in rows {
            table.insert(Prefix::new(digits).unwrap(), *value);
        }
        table
    }

    #[test]
    fn get_mut_updates_only_the_exact_prefix() {
        let mut table = table(&[("31", "country"), ("316", "mobile")]);
        let exact = Prefix::new("316").unwrap();
        *table.get_mut(&exact).unwrap() = "changed";
        assert_eq!(table.longest_match("31612").unwrap().unwrap().1, &"changed");
        assert_eq!(table.longest_match("31201").unwrap().unwrap().1, &"country");
        // Positive control above; a prefix that is only a longer or shorter relative is absent.
        assert!(table.get_mut(&Prefix::new("3161").unwrap()).is_none());
    }

    #[test]
    fn longest_match_prefers_the_most_specific_prefix() {
        let deck = table(&[
            ("31", "country"),
            ("316", "mobile"),
            ("3162", "mobile block"),
        ]);
        let cases = [
            ("31201234567", Some(("31", "country"))),
            ("31612345678", Some(("316", "mobile"))),
            ("31623456789", Some(("3162", "mobile block"))),
            ("3162", Some(("3162", "mobile block"))),
            ("31", Some(("31", "country"))),
            ("44201234567", None),
            ("3", None),
        ];
        for (destination, expected) in cases {
            let found = deck
                .longest_match(destination)
                .unwrap()
                .map(|(prefix, value)| (prefix.as_str(), *value));
            assert_eq!(found, expected, "destination {destination}");
        }
    }

    #[test]
    fn an_exact_full_length_prefix_matches() {
        let deck = table(&[("123456789012345", "one number")]);
        assert_eq!(
            deck.longest_match("123456789012345")
                .unwrap()
                .map(|(_, value)| *value),
            Some("one number")
        );
    }

    #[test]
    fn an_empty_table_matches_nothing_but_still_validates() {
        let deck: PrefixTable<()> = PrefixTable::new();
        assert!(deck.is_empty());
        assert_eq!(deck.longest_match("31201234567").unwrap(), None);
        assert_eq!(
            deck.longest_match("31x"),
            Err(PrefixError::NotADigit {
                character: 'x',
                position: 2
            })
        );
    }

    #[test]
    fn an_invalid_destination_is_refused_not_unmatched() {
        let deck = table(&[("31", "country")]);
        // Positive control: the same deck matches a valid number under the same prefix.
        assert!(deck.longest_match("31201234567").unwrap().is_some());
        assert_eq!(
            deck.longest_match("+31201234567"),
            Err(PrefixError::NotADigit {
                character: '+',
                position: 0
            })
        );
        assert_eq!(deck.longest_match(""), Err(PrefixError::Empty));
        assert_eq!(
            deck.longest_match("3120123456789012"),
            Err(PrefixError::TooLong { length: 16 })
        );
    }

    #[test]
    fn a_prefix_is_one_to_fifteen_digits() {
        assert!(Prefix::new("1").is_ok());
        assert!(Prefix::new("123456789012345").is_ok());
        assert_eq!(Prefix::new(""), Err(PrefixError::Empty));
        assert_eq!(
            Prefix::new("1234567890123456"),
            Err(PrefixError::TooLong { length: 16 })
        );
        assert_eq!(
            Prefix::new("31 6"),
            Err(PrefixError::NotADigit {
                character: ' ',
                position: 2
            })
        );
        // A non-ASCII digit is not a digit here: canonical numbers are ASCII.
        assert_eq!(
            Prefix::new("3١"),
            Err(PrefixError::NotADigit {
                character: '١',
                position: 1
            })
        );
    }

    #[test]
    fn inserting_a_prefix_again_replaces_its_value() {
        let mut deck = table(&[("31", "old")]);
        let replaced = deck.insert(Prefix::new("31").unwrap(), "new");
        assert_eq!(replaced, Some("old"));
        assert_eq!(deck.len(), 1);
        assert_eq!(
            deck.longest_match("31201234567")
                .unwrap()
                .map(|(_, value)| *value),
            Some("new")
        );
    }
}
