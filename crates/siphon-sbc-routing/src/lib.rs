//! The routing decision of siphon-sbc, kept free of I/O.
//!
//! Everything here is a pure function of its inputs: no database, no network and no clock. Time,
//! where a decision depends on it, is passed in. That is what lets the same code answer a live
//! routing query, run in the simulator and be tested table by table.

pub mod prefix;

pub use prefix::{Prefix, PrefixError, PrefixTable};
