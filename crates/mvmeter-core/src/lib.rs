//! Core data model for microvm-metering.
//!
//! The unit of measurement is a [`UsageInterval`]: one sandbox, in one
//! lifecycle state, between two lifecycle events. Intervals are raw,
//! append-only measurements. Cost is always *derived* from them through a
//! [`RateCard`] and an [`AllocationPolicy`], so history can be re-priced when
//! rates or policies change.

pub mod cost;
pub mod idle;
pub mod interval;
pub mod pricing;
pub mod rate_card;
pub mod tokens;
pub mod whatif;

pub use cost::{AllocationPolicy, CostRecord, Rollup};
pub use idle::IdleStretches;
pub use interval::{Identity, Resources, SandboxState, UsageInterval};
pub use pricing::{Adjustment, BillingRules, FirstRun, PriceModel, Selector};
pub use rate_card::RateCard;
pub use tokens::{TokenCost, TokenPrice, TokenUsage};
