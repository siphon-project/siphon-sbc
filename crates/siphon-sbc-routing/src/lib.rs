//! The routing decision of siphon-sbc, kept free of I/O.
//!
//! Everything here is a pure function of its inputs: no database, no network and no clock. Time,
//! where a decision depends on it, is passed in. That is what lets the same code answer a live
//! routing query, run in the simulator and be tested table by table.

pub mod decide;
pub mod deck;
pub mod money;
pub mod plan;
pub mod prefix;
pub mod refusal;

pub use decide::{Decision, DecisionReport, DropReason, DroppedCarrier, Route, decide};
pub use deck::{DeckRow, RateDeck, RateMatch};
pub use money::{Currency, CurrencyError, Money, MoneyError, Rate};
pub use plan::{Carrier, CarrierId, MarginPolicy, RoutingPlan, Strategy, WeightedCarrier};
pub use prefix::{Prefix, PrefixError, PrefixTable};
pub use refusal::{Refusal, RefusalReason};
