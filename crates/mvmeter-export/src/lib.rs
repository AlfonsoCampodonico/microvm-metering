//! Export priced usage intervals as metrics, or as CloudEvents for billing
//! systems ([`cloudevents`]).
//!
//! The ledger is append-only, so totals computed over it only grow: every
//! metric here is a cumulative counter (plus one freshness gauge). One-shot
//! exports use [`aggregate`]; a long-running server feeds new intervals to an
//! [`Accumulator`] and prices each one once. Re-pricing (a new price model) changes cost counters in place;
//! treat that like a counter reset.
//!
//! Cardinality is controlled by the [`Dimension`]s you group by. Grouping by
//! `session`, `task` or `sandbox` produces one series per value, so prefer
//! `tenant`, `node`, `state` and `runtime` for long-lived scrapes.

pub mod aggregate;
pub mod cloudevents;
pub mod genai;
pub mod otlp;
pub mod prometheus;

pub use aggregate::{aggregate, Accumulator, Dimension, Point, Saved, Snapshot, TokenPoint};
