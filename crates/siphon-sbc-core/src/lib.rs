//! Configuration, domain and Postgres storage for siphon-sbc, a multi-tenant controller for SIP nodes
//! (siphon-sip).
//!
//! siphon-sbc runs on Kubernetes against a highly available Postgres: a primary and hot standbys,
//! with failover. The crate holds what every other part of the controller stands on:
//!
//! - [`config`]: the process configuration, one YAML file, errors that name the key.
//! - [`db`]: the Postgres pool, TLS, and the retry rules that carry a statement through a failover.
//! - [`migrate`]: embedded, numbered schema migrations with the two rolling-upgrade gates.
//! - [`instances`]: the registry of running processes, which the migration gate and any view of the
//!   running nodes read.
//! - [`scope`], [`tenants`] and [`audit`]: tenancy. What a caller may see, the tenants themselves, and
//!   the append-only log of every change to them.
//! - [`error`]: the one error type.

pub mod audit;
pub mod config;
pub mod db;
pub mod error;
pub mod instances;
pub mod migrate;
#[cfg(any(test, feature = "postgres-tests"))]
pub mod random;
pub mod scope;
pub mod tenants;
#[cfg(feature = "postgres-tests")]
pub mod testing;
