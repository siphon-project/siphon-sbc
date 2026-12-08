//! The least-cost decision: which carriers carry a call, in what order.
//!
//! A pure function of the destination, the instant, the plan, the carriers and the customer's
//! sell deck. Randomness for [`Strategy::Weighted`] comes in as an argument, so the same inputs
//! always give the same answer and the simulator can replay a decision.

use jiff::Timestamp;

use crate::deck::{RateDeck, RateMatch};
use crate::money::{Currency, Money, Rate};
use crate::plan::{Carrier, CarrierId, RoutingPlan, Strategy};
use crate::prefix::Prefix;
use crate::refusal::{Refusal, RefusalReason};

/// One carrier to try, with the prices that selected it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Route {
    /// The carrier.
    pub carrier: CarrierId,
    /// The gateway group that reaches it.
    pub gateway_group: String,
    /// The buy prefix that matched.
    pub buy_prefix: Prefix,
    /// The buy rate.
    pub buy_rate: Rate,
    /// The sell prefix that matched.
    pub sell_prefix: Prefix,
    /// The sell rate.
    pub sell_rate: Rate,
    /// Sell per-minute minus buy per-minute.
    pub margin_per_minute: Money,
}

/// The outcome of a decision.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    /// Carriers to try, in order. Never empty.
    Routes(Vec<Route>),
    /// No carrier can take the call.
    Refused(Refusal),
}

/// Why a carrier was not a route.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DropReason {
    /// The carrier is disabled.
    Disabled,
    /// The plan's allow-list does not include it.
    NotAllowed,
    /// The plan's strategy does not name it (or gives it weight zero).
    NotInStrategy,
    /// Its buy deck has no rate for the destination at that instant.
    NoRate,
    /// Its buy currency differs from the sell currency, so the two cannot be compared.
    CurrencyMismatch {
        /// The carrier's buy currency.
        buy: Currency,
        /// The customer's sell currency.
        sell: Currency,
    },
    /// Its buy price is above sell minus the minimum margin.
    BelowMargin {
        /// The carrier's buy per-minute price.
        buy_per_minute: Money,
        /// The highest buy price the margin policy allows.
        maximum_buy_per_minute: Money,
    },
}

/// A dropped carrier and why, for the simulator and the call record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DroppedCarrier<'carrier> {
    /// The carrier.
    pub carrier: &'carrier CarrierId,
    /// Why it was dropped.
    pub reason: DropReason,
}

/// A decision and the carriers dropped on the way to it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecisionReport<'carrier> {
    /// What to do with the call.
    pub decision: Decision,
    /// Every dropped carrier, in the order the carriers were given. Empty for an invalid
    /// destination, which is refused before any carrier is looked at.
    pub dropped: Vec<DroppedCarrier<'carrier>>,
}

struct Candidate<'carrier> {
    carrier: &'carrier Carrier,
    buy: RateMatch<'carrier>,
}

/// Decides the routes for a call to `destination` at `now`.
///
/// 1. An invalid destination is refused. Without a sell rate the call is refused: there is
///    nothing to protect and nothing to bill.
/// 2. Candidates are enabled, allowed carriers the strategy names that have a buy rate at `now`.
/// 3. The margin guard drops a carrier whose buy per-minute price exceeds the sell per-minute
///    price minus the plan's minimum margin, and one whose buy currency differs from the sell
///    currency. The comparison is per minute and does not model billing increments: a carrier
///    billing 60/60 against a sell rate billing 1/1 can lose money on a short call even though
///    the guard passed it. Modelling that needs an expected call duration, which a routing query
///    does not have.
/// 4. The survivors are ordered by the strategy. `random` is used only by
///    [`Strategy::Weighted`]: each pick takes `random % total_weight` over the remaining
///    carriers (in the order given), removes the chosen one and continues with
///    `random / total_weight`. The first pick is exactly proportional to weight for a uniform
///    `random`.
///
/// When both a missing buy rate and a missing sell rate apply, the refusal is
/// [`RefusalReason::NoRoute`]: it is reported first because it is the earlier step.
#[must_use]
pub fn decide<'carrier>(
    destination: &str,
    now: Timestamp,
    plan: &RoutingPlan,
    carriers: &'carrier [Carrier],
    sell_deck: &'carrier RateDeck,
    random: u64,
) -> DecisionReport<'carrier> {
    let Ok(sell) = sell_deck.lookup(destination, now) else {
        return refused(RefusalReason::InvalidDestination, Vec::new());
    };
    let mut dropped = Vec::new();
    let candidates = select_candidates(destination, now, plan, carriers, &mut dropped);
    if candidates.is_empty() {
        return refused(RefusalReason::NoRoute, dropped);
    }
    let Some(sell) = sell else {
        return refused(RefusalReason::NoSellRate, dropped);
    };
    let mut routes = apply_margin_guard(candidates, &sell, plan, &mut dropped);
    if routes.is_empty() {
        return refused(RefusalReason::NoProfitableRoute, dropped);
    }
    order(&mut routes, plan, random);
    DecisionReport {
        decision: Decision::Routes(routes.into_iter().map(|(route, _)| route).collect()),
        dropped,
    }
}

fn refused(reason: RefusalReason, dropped: Vec<DroppedCarrier<'_>>) -> DecisionReport<'_> {
    DecisionReport {
        decision: Decision::Refused(Refusal { reason }),
        dropped,
    }
}

fn select_candidates<'carrier>(
    destination: &str,
    now: Timestamp,
    plan: &RoutingPlan,
    carriers: &'carrier [Carrier],
    dropped: &mut Vec<DroppedCarrier<'carrier>>,
) -> Vec<Candidate<'carrier>> {
    let mut candidates = Vec::new();
    for carrier in carriers {
        let reason = if !carrier.enabled {
            Some(DropReason::Disabled)
        } else if plan
            .allowed_carriers
            .as_ref()
            .is_some_and(|allowed| !allowed.contains(&carrier.id))
        {
            Some(DropReason::NotAllowed)
        } else if !strategy_names(&plan.strategy, &carrier.id) {
            Some(DropReason::NotInStrategy)
        } else {
            None
        };
        if let Some(reason) = reason {
            dropped.push(DroppedCarrier {
                carrier: &carrier.id,
                reason,
            });
            continue;
        }
        // The destination was validated by the sell lookup, so an error here cannot happen; it
        // is treated as "no rate" rather than panicking.
        match carrier.buy_deck.lookup(destination, now) {
            Ok(Some(buy)) => candidates.push(Candidate { carrier, buy }),
            Ok(None) | Err(_) => dropped.push(DroppedCarrier {
                carrier: &carrier.id,
                reason: DropReason::NoRate,
            }),
        }
    }
    candidates
}

fn strategy_names(strategy: &Strategy, carrier: &CarrierId) -> bool {
    match strategy {
        Strategy::LeastCost => true,
        Strategy::Priority(order) => order.contains(carrier),
        Strategy::Weighted(shares) => shares
            .iter()
            .any(|share| &share.carrier == carrier && share.weight > 0),
    }
}

/// Keeps the candidates the margin guard passes, as routes paired with their carrier for
/// ordering.
fn apply_margin_guard<'carrier>(
    candidates: Vec<Candidate<'carrier>>,
    sell: &RateMatch<'_>,
    plan: &RoutingPlan,
    dropped: &mut Vec<DroppedCarrier<'carrier>>,
) -> Vec<(Route, &'carrier Carrier)> {
    let maximum_buy_per_minute = sell
        .rate
        .per_minute()
        .saturating_sub(plan.margin_policy.minimum_margin_per_minute);
    let mut routes = Vec::new();
    for Candidate { carrier, buy } in candidates {
        let reason = if buy.rate.currency() != sell.rate.currency() {
            Some(DropReason::CurrencyMismatch {
                buy: buy.rate.currency(),
                sell: sell.rate.currency(),
            })
        } else if buy.rate.per_minute() > maximum_buy_per_minute {
            Some(DropReason::BelowMargin {
                buy_per_minute: buy.rate.per_minute(),
                maximum_buy_per_minute,
            })
        } else {
            None
        };
        if let Some(reason) = reason {
            dropped.push(DroppedCarrier {
                carrier: &carrier.id,
                reason,
            });
            continue;
        }
        routes.push((
            Route {
                carrier: carrier.id.clone(),
                gateway_group: carrier.gateway_group.clone(),
                buy_prefix: buy.prefix.clone(),
                buy_rate: *buy.rate,
                sell_prefix: sell.prefix.clone(),
                sell_rate: *sell.rate,
                margin_per_minute: sell.rate.per_minute().saturating_sub(buy.rate.per_minute()),
            },
            carrier,
        ));
    }
    routes
}

fn order(routes: &mut Vec<(Route, &Carrier)>, plan: &RoutingPlan, random: u64) {
    match &plan.strategy {
        Strategy::LeastCost => routes.sort_by(|(left, left_carrier), (right, right_carrier)| {
            left.buy_rate
                .per_minute()
                .cmp(&right.buy_rate.per_minute())
                .then(left_carrier.priority.cmp(&right_carrier.priority))
                .then_with(|| left.carrier.cmp(&right.carrier))
        }),
        Strategy::Priority(order) => routes.sort_by_key(|(route, _)| {
            order
                .iter()
                .position(|id| id == &route.carrier)
                .unwrap_or(usize::MAX)
        }),
        Strategy::Weighted(shares) => {
            let weighted = std::mem::take(routes)
                .into_iter()
                .map(|(route, carrier)| {
                    let weight = shares
                        .iter()
                        .find(|share| share.carrier == route.carrier)
                        .map_or(0, |share| share.weight);
                    ((route, carrier), weight)
                })
                .collect();
            *routes = order_weighted(weighted, random);
        }
    }
}

/// Weighted random order without replacement, driven by `random` alone.
///
/// Each pick takes `value % total_weight` of the remaining items (walking them in their given
/// order, each owning a span of `weight` slots), removes the chosen item, and continues with
/// `value / total_weight`. This is a mixed-radix reading of `random`, so with a uniform `random`
/// the first pick is exact in proportion to weight, and every later pick is exact too while
/// `random` has entropy left. 64 bits cover the product of the successive totals; for a handful
/// of carriers with weights in the hundreds that is ample (a billion-fold margin). Past it the
/// remaining picks degrade to "first remaining", still deterministic and still a valid order.
fn order_weighted<T>(mut items: Vec<(T, u32)>, random: u64) -> Vec<T> {
    let mut value = random;
    let mut ordered = Vec::with_capacity(items.len());
    while !items.is_empty() {
        let total: u64 = items.iter().map(|(_, weight)| u64::from(*weight)).sum();
        let index = if total == 0 {
            0
        } else {
            let mut slot = value % total;
            value /= total;
            let mut chosen = items.len() - 1;
            for (position, (_, weight)) in items.iter().enumerate() {
                let weight = u64::from(*weight);
                if slot < weight {
                    chosen = position;
                    break;
                }
                slot -= weight;
            }
            chosen
        };
        ordered.push(items.remove(index).0);
    }
    ordered
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::deck::DeckRow;
    use crate::plan::{MarginPolicy, WeightedCarrier};
    use std::collections::BTreeSet;

    fn at(second: i64) -> Timestamp {
        Timestamp::from_second(second).unwrap()
    }

    fn rate_in(currency: &str, per_minute_micros: i64) -> Rate {
        Rate::new(
            Money::from_micros(per_minute_micros),
            Currency::new(currency).unwrap(),
            60,
            60,
        )
        .unwrap()
    }

    fn deck(rows: &[(&str, &str, i64, i64)]) -> RateDeck {
        let mut deck = RateDeck::new();
        for (prefix, currency, per_minute_micros, effective_from) in rows {
            deck.insert(DeckRow {
                prefix: Prefix::new(prefix).unwrap(),
                rate: rate_in(currency, *per_minute_micros),
                effective_from: at(*effective_from),
            });
        }
        deck
    }

    fn carrier(id: &str, priority: u32, buy_per_minute_micros: i64) -> Carrier {
        Carrier {
            id: CarrierId::new(id),
            gateway_group: format!("{id}-gateways"),
            enabled: true,
            priority,
            buy_deck: deck(&[("31", "EUR", buy_per_minute_micros, 0)]),
        }
    }

    fn plan(strategy: Strategy, minimum_margin_micros: i64) -> RoutingPlan {
        RoutingPlan {
            strategy,
            allowed_carriers: None,
            margin_policy: MarginPolicy {
                minimum_margin_per_minute: Money::from_micros(minimum_margin_micros),
            },
        }
    }

    fn id(name: &str) -> CarrierId {
        CarrierId::new(name)
    }

    fn sell_eur(per_minute_micros: i64) -> RateDeck {
        deck(&[("31", "EUR", per_minute_micros, 0)])
    }

    const DESTINATION: &str = "31201234567";

    fn routes(report: &DecisionReport<'_>) -> Vec<String> {
        match &report.decision {
            Decision::Routes(routes) => routes.iter().map(|r| r.carrier.to_string()).collect(),
            Decision::Refused(refusal) => panic!("refused: {refusal:?}"),
        }
    }

    fn refusal(report: &DecisionReport<'_>) -> RefusalReason {
        match &report.decision {
            Decision::Refused(refusal) => refusal.reason,
            Decision::Routes(routes) => panic!("routes: {routes:?}"),
        }
    }

    #[test]
    fn least_cost_orders_by_buy_then_priority_then_id() {
        let carriers = [
            carrier("delta", 1, 50_000),
            carrier("bravo", 2, 20_000),
            carrier("alpha", 2, 20_000),
            carrier("charlie", 1, 20_000),
        ];
        let sell = sell_eur(100_000);
        let report = decide(
            DESTINATION,
            at(10),
            &plan(Strategy::LeastCost, 0),
            &carriers,
            &sell,
            0,
        );
        // 20_000 ties: charlie has priority 1; alpha and bravo tie on 2 and break by id.
        assert_eq!(routes(&report), ["charlie", "alpha", "bravo", "delta"]);
        assert!(report.dropped.is_empty());
    }

    #[test]
    fn route_carries_prefixes_rates_and_margin() {
        let mut carrier = carrier("alpha", 1, 20_000);
        carrier.buy_deck = deck(&[("31", "EUR", 90_000, 0), ("3120", "EUR", 20_000, 0)]);
        let sell = deck(&[("31", "EUR", 100_000, 0)]);
        let carriers = [carrier];
        let report = decide(
            DESTINATION,
            at(10),
            &plan(Strategy::LeastCost, 0),
            &carriers,
            &sell,
            0,
        );
        let Decision::Routes(routes) = report.decision else {
            panic!("expected routes");
        };
        assert_eq!(routes.len(), 1);
        let route = &routes[0];
        assert_eq!(route.gateway_group, "alpha-gateways");
        assert_eq!(route.buy_prefix.as_str(), "3120");
        assert_eq!(route.buy_rate.per_minute(), Money::from_micros(20_000));
        assert_eq!(route.sell_prefix.as_str(), "31");
        assert_eq!(route.sell_rate.per_minute(), Money::from_micros(100_000));
        assert_eq!(route.margin_per_minute, Money::from_micros(80_000));
    }

    #[test]
    fn priority_follows_the_plan_order_and_ignores_cost() {
        let carriers = [
            carrier("alpha", 1, 10_000),
            carrier("bravo", 2, 90_000),
            carrier("charlie", 3, 50_000),
        ];
        let sell = sell_eur(100_000);
        let strategy = Strategy::Priority(vec![id("bravo"), id("charlie"), id("alpha")]);
        let report = decide(DESTINATION, at(10), &plan(strategy, 0), &carriers, &sell, 0);
        assert_eq!(routes(&report), ["bravo", "charlie", "alpha"]);
    }

    #[test]
    fn strategy_membership_is_a_drop_reason() {
        let carriers = [carrier("alpha", 1, 10_000), carrier("bravo", 2, 20_000)];
        let sell = sell_eur(100_000);
        let strategy = Strategy::Priority(vec![id("bravo")]);
        let report = decide(DESTINATION, at(10), &plan(strategy, 0), &carriers, &sell, 0);
        assert_eq!(routes(&report), ["bravo"]);
        assert_eq!(
            report.dropped,
            [DroppedCarrier {
                carrier: &id("alpha"),
                reason: DropReason::NotInStrategy
            }]
        );
    }

    #[test]
    fn disabled_and_not_allowed_are_reported() {
        let mut disabled = carrier("alpha", 1, 10_000);
        disabled.enabled = false;
        let carriers = [
            disabled,
            carrier("bravo", 2, 20_000),
            carrier("charlie", 3, 30_000),
        ];
        let sell = sell_eur(100_000);
        let mut plan = plan(Strategy::LeastCost, 0);
        plan.allowed_carriers = Some(BTreeSet::from([id("alpha"), id("bravo")]));
        let report = decide(DESTINATION, at(10), &plan, &carriers, &sell, 0);
        assert_eq!(routes(&report), ["bravo"]);
        assert_eq!(
            report.dropped,
            [
                DroppedCarrier {
                    carrier: &id("alpha"),
                    reason: DropReason::Disabled
                },
                DroppedCarrier {
                    carrier: &id("charlie"),
                    reason: DropReason::NotAllowed
                },
            ]
        );
    }

    #[test]
    fn missing_buy_rate_is_reported_and_refuses_when_alone() {
        let mut none = carrier("alpha", 1, 10_000);
        none.buy_deck = deck(&[("44", "EUR", 10_000, 0)]);
        let sell = sell_eur(100_000);
        let carriers = [none];
        let report = decide(
            DESTINATION,
            at(10),
            &plan(Strategy::LeastCost, 0),
            &carriers,
            &sell,
            0,
        );
        assert_eq!(refusal(&report), RefusalReason::NoRoute);
        assert_eq!(
            report.dropped,
            [DroppedCarrier {
                carrier: &id("alpha"),
                reason: DropReason::NoRate
            }]
        );
        // Positive control: the same carrier with a matching prefix routes.
        let carriers = [carrier("alpha", 1, 10_000)];
        let report = decide(
            DESTINATION,
            at(10),
            &plan(Strategy::LeastCost, 0),
            &carriers,
            &sell,
            0,
        );
        assert_eq!(routes(&report), ["alpha"]);
    }

    #[test]
    fn future_buy_rate_is_no_route_until_it_takes_effect() {
        let mut future = carrier("alpha", 1, 10_000);
        future.buy_deck = deck(&[("31", "EUR", 10_000, 1_000)]);
        let carriers = [future];
        let sell = sell_eur(100_000);
        let plan = plan(Strategy::LeastCost, 0);
        assert_eq!(
            refusal(&decide(DESTINATION, at(999), &plan, &carriers, &sell, 0)),
            RefusalReason::NoRoute
        );
        assert_eq!(
            routes(&decide(DESTINATION, at(1_000), &plan, &carriers, &sell, 0)),
            ["alpha"]
        );
    }

    #[test]
    fn no_sell_rate_refuses_and_a_sell_rate_unrefuses() {
        let carriers = [carrier("alpha", 1, 10_000)];
        let plan = plan(Strategy::LeastCost, 0);
        let empty = RateDeck::new();
        assert_eq!(
            refusal(&decide(DESTINATION, at(10), &plan, &carriers, &empty, 0)),
            RefusalReason::NoSellRate
        );
        let sell = sell_eur(100_000);
        assert_eq!(
            routes(&decide(DESTINATION, at(10), &plan, &carriers, &sell, 0)),
            ["alpha"]
        );
    }

    #[test]
    fn invalid_destination_is_refused_before_anything_else() {
        let carriers = [carrier("alpha", 1, 10_000)];
        let sell = sell_eur(100_000);
        let plan = plan(Strategy::LeastCost, 0);
        for bad in ["", "31x20", "1234567890123456", "+31201234567"] {
            let report = decide(bad, at(10), &plan, &carriers, &sell, 0);
            assert_eq!(
                refusal(&report),
                RefusalReason::InvalidDestination,
                "{bad:?}"
            );
            assert!(report.dropped.is_empty());
        }
        assert_eq!(
            routes(&decide(DESTINATION, at(10), &plan, &carriers, &sell, 0)),
            ["alpha"]
        );
    }

    #[test]
    fn margin_guard_boundary() {
        // sell 100_000, minimum margin 30_000: buy up to 70_000 passes, 70_001 does not.
        let sell = sell_eur(100_000);
        let plan = plan(Strategy::LeastCost, 30_000);
        let carriers = [carrier("exact", 1, 70_000), carrier("over", 1, 70_001)];
        let report = decide(DESTINATION, at(10), &plan, &carriers, &sell, 0);
        assert_eq!(routes(&report), ["exact"]);
        assert_eq!(
            report.dropped,
            [DroppedCarrier {
                carrier: &id("over"),
                reason: DropReason::BelowMargin {
                    buy_per_minute: Money::from_micros(70_001),
                    maximum_buy_per_minute: Money::from_micros(70_000),
                },
            }]
        );
    }

    #[test]
    fn zero_margin_allows_break_even_but_not_a_loss() {
        let sell = sell_eur(100_000);
        let plan = plan(Strategy::LeastCost, 0);
        let carriers = [carrier("even", 1, 100_000), carrier("loss", 1, 100_001)];
        let report = decide(DESTINATION, at(10), &plan, &carriers, &sell, 0);
        assert_eq!(routes(&report), ["even"]);
        assert_eq!(report.dropped.len(), 1);
    }

    #[test]
    fn all_dropped_by_margin_is_no_profitable_route() {
        let sell = sell_eur(100_000);
        let carriers = [carrier("alpha", 1, 120_000), carrier("bravo", 2, 150_000)];
        let report = decide(
            DESTINATION,
            at(10),
            &plan(Strategy::LeastCost, 0),
            &carriers,
            &sell,
            0,
        );
        assert_eq!(refusal(&report), RefusalReason::NoProfitableRoute);
        assert_eq!(report.dropped.len(), 2);
        // Positive control: a cheaper sell-side margin requirement lets them through.
        let rich = sell_eur(200_000);
        let report = decide(
            DESTINATION,
            at(10),
            &plan(Strategy::LeastCost, 0),
            &carriers,
            &rich,
            0,
        );
        assert_eq!(routes(&report), ["alpha", "bravo"]);
    }

    #[test]
    fn currency_mismatch_is_dropped_and_same_currency_kept() {
        let mut usd = carrier("alpha", 1, 10_000);
        usd.buy_deck = deck(&[("31", "USD", 10_000, 0)]);
        let carriers = [usd, carrier("bravo", 2, 20_000)];
        let sell = sell_eur(100_000);
        let report = decide(
            DESTINATION,
            at(10),
            &plan(Strategy::LeastCost, 0),
            &carriers,
            &sell,
            0,
        );
        assert_eq!(routes(&report), ["bravo"]);
        assert_eq!(
            report.dropped,
            [DroppedCarrier {
                carrier: &id("alpha"),
                reason: DropReason::CurrencyMismatch {
                    buy: Currency::new("USD").unwrap(),
                    sell: Currency::new("EUR").unwrap(),
                },
            }]
        );
    }

    #[test]
    fn weighted_exact_expectations() {
        // alpha weight 3 owns slots 0..3, bravo weight 1 owns slot 3; total 4.
        let carriers = [carrier("alpha", 1, 10_000), carrier("bravo", 1, 10_000)];
        let sell = sell_eur(100_000);
        let strategy = Strategy::Weighted(vec![
            WeightedCarrier {
                carrier: id("alpha"),
                weight: 3,
            },
            WeightedCarrier {
                carrier: id("bravo"),
                weight: 1,
            },
        ]);
        let plan = plan(strategy, 0);
        for (random, expected) in [
            (0, ["alpha", "bravo"]),
            (1, ["alpha", "bravo"]),
            (2, ["alpha", "bravo"]),
            (3, ["bravo", "alpha"]),
            (4, ["alpha", "bravo"]),
            (7, ["bravo", "alpha"]),
            (u64::MAX, ["bravo", "alpha"]), // u64::MAX % 4 == 3
        ] {
            let report = decide(DESTINATION, at(10), &plan, &carriers, &sell, random);
            assert_eq!(routes(&report), expected, "random {random}");
        }
    }

    #[test]
    fn weighted_three_way_exact_order() {
        // weights a=1, b=2, c=3, total 6: slots a:0, b:1-2, c:3-5.
        // random 4: 4 % 6 = 4 -> c; value 0; remaining a=1, b=2, total 3: 0 % 3 = 0 -> a; then b.
        // random 8: 8 % 6 = 2 -> b; value 1; remaining a, c total 4: 1 % 4 = 1 -> c (slots a:0,
        // c:1-3); then a.
        let carriers = [
            carrier("a", 1, 10_000),
            carrier("b", 1, 10_000),
            carrier("c", 1, 10_000),
        ];
        let sell = sell_eur(100_000);
        let strategy = Strategy::Weighted(vec![
            WeightedCarrier {
                carrier: id("a"),
                weight: 1,
            },
            WeightedCarrier {
                carrier: id("b"),
                weight: 2,
            },
            WeightedCarrier {
                carrier: id("c"),
                weight: 3,
            },
        ]);
        let plan = plan(strategy, 0);
        let order = |random| {
            routes(&decide(
                DESTINATION,
                at(10),
                &plan,
                &carriers,
                &sell,
                random,
            ))
        };
        assert_eq!(order(4), ["c", "a", "b"]);
        assert_eq!(order(8), ["b", "c", "a"]);
    }

    #[test]
    fn weighted_distribution_follows_weights() {
        let carriers = [
            carrier("a", 1, 10_000),
            carrier("b", 1, 10_000),
            carrier("c", 1, 10_000),
        ];
        let sell = sell_eur(100_000);
        let strategy = Strategy::Weighted(vec![
            WeightedCarrier {
                carrier: id("a"),
                weight: 1,
            },
            WeightedCarrier {
                carrier: id("b"),
                weight: 2,
            },
            WeightedCarrier {
                carrier: id("c"),
                weight: 3,
            },
        ]);
        let plan = plan(strategy, 0);
        // Over a full period of the first-pick modulus the first-pick counts are exact; use a
        // multiplicative-hash spread of the inputs so later picks see varied values too.
        let samples: u64 = 60_000;
        let mut first = std::collections::HashMap::new();
        for index in 0..samples {
            let random = index.wrapping_mul(0x9E37_79B9_7F4A_7C15);
            let report = decide(DESTINATION, at(10), &plan, &carriers, &sell, random);
            *first.entry(routes(&report).remove(0)).or_insert(0_u64) += 1;
        }
        // Expected 1/6, 2/6, 3/6 of 60_000 = 10_000, 20_000, 30_000, within 3 percent.
        for (name, expected) in [("a", 10_000_u64), ("b", 20_000), ("c", 30_000)] {
            let got = first[name];
            assert!(
                got.abs_diff(expected) * 100 <= expected * 3,
                "{name}: {got} vs {expected}"
            );
        }
    }

    #[test]
    fn weighted_zero_weight_and_margin_dropped_carriers_never_appear() {
        let carriers = [
            carrier("a", 1, 10_000),
            carrier("b", 1, 10_000),
            carrier("c", 1, 150_000),
        ];
        let sell = sell_eur(100_000);
        let strategy = Strategy::Weighted(vec![
            WeightedCarrier {
                carrier: id("a"),
                weight: 1,
            },
            WeightedCarrier {
                carrier: id("b"),
                weight: 0,
            },
            WeightedCarrier {
                carrier: id("c"),
                weight: 5,
            },
        ]);
        let plan = plan(strategy, 0);
        for random in 0..50 {
            let report = decide(DESTINATION, at(10), &plan, &carriers, &sell, random);
            assert_eq!(routes(&report), ["a"], "random {random}");
        }
    }

    #[test]
    fn same_inputs_give_the_same_decision() {
        let carriers = [carrier("a", 1, 10_000), carrier("b", 1, 10_000)];
        let sell = sell_eur(100_000);
        let strategy = Strategy::Weighted(vec![
            WeightedCarrier {
                carrier: id("a"),
                weight: 1,
            },
            WeightedCarrier {
                carrier: id("b"),
                weight: 1,
            },
        ]);
        let plan = plan(strategy, 0);
        let first = decide(DESTINATION, at(10), &plan, &carriers, &sell, 12_345);
        let second = decide(DESTINATION, at(10), &plan, &carriers, &sell, 12_345);
        assert_eq!(first, second);
    }
}
