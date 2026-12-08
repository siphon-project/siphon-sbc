//! Carriers and the routing plan that orders them.

use std::collections::BTreeSet;
use std::fmt;

use crate::deck::RateDeck;
use crate::money::Money;

/// An opaque carrier identifier. Ordered, so that ties in a decision break the same way on every
/// replica.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct CarrierId(Box<str>);

impl CarrierId {
    /// Wraps an identifier.
    #[must_use]
    pub fn new(id: &str) -> Self {
        Self(id.into())
    }

    /// The identifier.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for CarrierId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

/// A carrier a call can be sent to.
#[derive(Debug, Clone)]
pub struct Carrier {
    /// Identifier.
    pub id: CarrierId,
    /// The siphon-sip gateway group that reaches this carrier.
    pub gateway_group: String,
    /// A disabled carrier is never a candidate.
    pub enabled: bool,
    /// Lower is tried first among equally priced carriers.
    pub priority: u32,
    /// What the carrier charges us.
    pub buy_deck: RateDeck,
}

/// A carrier with its share of traffic under [`Strategy::Weighted`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WeightedCarrier {
    /// The carrier.
    pub carrier: CarrierId,
    /// Relative weight. Zero never gets traffic.
    pub weight: u32,
}

/// How the surviving carriers are ordered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Strategy {
    /// Cheapest buy rate first.
    LeastCost,
    /// Exactly this order. Carriers not named are not candidates.
    Priority(Vec<CarrierId>),
    /// Weighted random order. Carriers not named, or with weight zero, are not candidates.
    Weighted(Vec<WeightedCarrier>),
}

/// The least the operator accepts to earn on a minute.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MarginPolicy {
    /// Sell per-minute minus buy per-minute must be at least this. Zero forbids only selling
    /// below cost.
    pub minimum_margin_per_minute: Money,
}

/// A customer's routing plan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoutingPlan {
    /// The ordering strategy.
    pub strategy: Strategy,
    /// When set, only these carriers may carry the customer's calls.
    pub allowed_carriers: Option<BTreeSet<CarrierId>>,
    /// The margin guard.
    pub margin_policy: MarginPolicy,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn carrier_ids_order_by_text() {
        assert!(CarrierId::new("alpha") < CarrierId::new("beta"));
        assert_eq!(CarrierId::new("alpha").to_string(), "alpha");
        assert_eq!(CarrierId::new("alpha").as_str(), "alpha");
    }
}
