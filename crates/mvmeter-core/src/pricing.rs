//! Price model: which rate card applies to an interval, how billable time is
//! rounded, and which discounts or markups apply to whom.
//!
//! A price model file is a superset of a plain [`RateCard`] file, so an
//! existing rate card keeps working unchanged:
//!
//! ```json
//! {
//!   "currency": "USD",
//!   "default": { "node_type": "m7i.2xlarge", "vcpu_second": 0.0000116, ... },
//!   "rate_cards": [ { "node_type": "c7g.4xlarge", "vcpu_second": 0.0000082, ... } ],
//!   "nodes": { "node-2": "c7g.4xlarge" },
//!   "billing": { "granularity_secs": 1, "minimum_secs": 60 },
//!   "adjustments": [
//!     { "name": "acme-commit", "match": { "tenant": "acme" }, "multiplier": 0.8 }
//!   ],
//!   "tokens": [
//!     { "model": "example-large-*", "input_per_mtok": 3.0, "output_per_mtok": 15.0 }
//!   ]
//! }
//! ```
//!
//! `tokens` prices model calls (see [`crate::tokens`]). They are list
//! prices: `adjustments` apply to sandbox usage only.

use std::collections::{BTreeMap, HashMap};

use serde::{Deserialize, Serialize};

use crate::{CostRecord, RateCard, SandboxState, TokenCost, TokenPrice, TokenUsage, UsageInterval};

/// How billable time is derived from wall-clock time.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BillingRules {
    /// Round each interval's duration up to a multiple of this many seconds.
    /// Intervals split by the agent (see `UsageInterval::run_start_ms`)
    /// round as one.
    /// `0` (the default) bills exact milliseconds.
    #[serde(default)]
    pub granularity_secs: u64,
    /// Bill at least this many seconds per sandbox, applied to its first run
    /// (see [`FirstRun`]). A sandbox that never ran has no minimum.
    #[serde(default)]
    pub minimum_secs: u64,
    /// Leave pod overhead (`overhead_cpu_millis`, `overhead_mem_bytes`)
    /// unpriced, e.g. when the platform absorbs it. Default: priced, as its
    /// own `overhead` cost component.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub exclude_overhead: bool,
}

impl BillingRules {
    /// Billable seconds for an interval of `secs` wall-clock seconds.
    pub fn billable_secs(&self, secs: f64, first_interval: bool) -> f64 {
        let mut s = secs.max(0.0);
        if self.granularity_secs > 0 {
            let g = self.granularity_secs as f64;
            s = (s / g).ceil() * g;
        }
        if first_interval {
            s = s.max(self.minimum_secs as f64);
        }
        s
    }
}

/// The first run of a sandbox, which is what `minimum_secs` applies to: its
/// earliest running interval plus any that continue it. A running interval
/// of no length is not a run: a VM restored or started paused has one, and
/// runs later. One flagged `missed_start` is, since its length is unknown.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FirstRun {
    start_ms: u64,
    state: SandboxState,
    /// Whether the interval that began the stretch has been seen.
    head: Option<String>,
}

impl FirstRun {
    /// `None` if `i` is not (part of) a run.
    pub fn new(i: &UsageInterval) -> Option<Self> {
        Self::is_run(i).then(|| Self {
            start_ms: i.run_start(),
            state: i.state,
            head: i.run_start_ms.is_none().then(|| i.interval_id.clone()),
        })
    }

    fn is_run(i: &UsageInterval) -> bool {
        i.state == SandboxState::Running
            && (i.end_ms > i.run_start() || i.flags.iter().any(|f| f == "missed_start"))
    }

    /// Whether `i` belongs to an earlier run than this one.
    pub fn starts_after(&self, i: &UsageInterval) -> bool {
        Self::is_run(i) && i.run_start() < self.start_ms
    }

    /// Whether `i` is part of this stretch.
    pub fn covers(&self, i: &UsageInterval) -> bool {
        Self::is_run(i)
            && i.run_start() == self.start_ms
            && i.state == self.state
            && (i.run_start_ms.is_some() || self.head.as_ref().is_none_or(|h| *h == i.interval_id))
    }

    /// Take note of `i`, which this stretch covers.
    pub fn extend(&mut self, i: &UsageInterval) {
        if i.run_start_ms.is_none() {
            self.head.get_or_insert_with(|| i.interval_id.clone());
        }
    }

    /// The first run of every sandbox in `intervals` that has one.
    pub fn index<'a>(
        intervals: impl IntoIterator<Item = &'a UsageInterval>,
    ) -> HashMap<String, FirstRun> {
        let mut out: HashMap<String, FirstRun> = HashMap::new();
        for i in intervals {
            match out.get_mut(&i.sandbox_id) {
                None => {
                    if let Some(f) = FirstRun::new(i) {
                        out.insert(i.sandbox_id.clone(), f);
                    }
                }
                Some(f) if f.starts_after(i) => *f = FirstRun::new(i).unwrap_or(f.clone()),
                Some(f) if f.covers(i) => f.extend(i),
                Some(_) => {}
            }
        }
        out
    }
}

/// Which intervals an [`Adjustment`] applies to. Every field that is set must
/// match; an empty selector matches everything.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Selector {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tenant: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub labels: BTreeMap<String, String>,
}

impl Selector {
    pub fn matches(&self, i: &UsageInterval) -> bool {
        fn eq(want: &Option<String>, got: Option<&str>) -> bool {
            match want {
                None => true,
                Some(w) => Some(w.as_str()) == got,
            }
        }
        eq(&self.tenant, i.identity.tenant.as_deref())
            && eq(&self.node, Some(&i.node))
            && eq(&self.runtime, Some(&i.runtime))
            && self
                .labels
                .iter()
                .all(|(k, v)| i.identity.labels.get(k) == Some(v))
    }
}

/// A discount or markup: every cost component of a matching interval is
/// multiplied by `multiplier`. Multiple matching adjustments compound.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Adjustment {
    pub name: String,
    #[serde(default, rename = "match")]
    pub selector: Selector,
    pub multiplier: f64,
}

/// Full pricing configuration.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PriceModel {
    /// ISO 4217 code, used as a label on exported metrics.
    #[serde(default = "default_currency")]
    pub currency: String,
    /// Rate card for nodes not listed in `nodes`.
    pub default: RateCard,
    /// Extra rate cards, referenced by `node_type` from `nodes`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rate_cards: Vec<RateCard>,
    /// Node name to node type.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub nodes: BTreeMap<String, String>,
    #[serde(default)]
    pub billing: BillingRules,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub adjustments: Vec<Adjustment>,
    /// Model token prices, first match wins.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tokens: Vec<TokenPrice>,
}

fn default_currency() -> String {
    "USD".into()
}

impl Default for PriceModel {
    fn default() -> Self {
        PriceModel::from(RateCard::default())
    }
}

impl From<RateCard> for PriceModel {
    fn from(card: RateCard) -> Self {
        PriceModel {
            currency: default_currency(),
            default: card,
            rate_cards: vec![],
            nodes: BTreeMap::new(),
            billing: BillingRules::default(),
            adjustments: vec![],
            tokens: vec![],
        }
    }
}

impl PriceModel {
    /// Parse a price model, accepting a bare rate card too.
    pub fn from_json(s: &str) -> Result<Self, serde_json::Error> {
        // Tell the shapes apart by their one mandatory key each, so a typo
        // is reported by name and not as "matches neither".
        let mut v: serde_json::Value = serde_json::from_str(s)?;
        if v.get("default").is_none() && v.get("node_type").is_some() {
            return serde_json::from_str::<RateCard>(s).map(Into::into);
        }
        // `allocation` configures the fleet reports and is checked there.
        if let Some(o) = v.as_object_mut() {
            o.remove("allocation");
        }
        serde_json::from_value(v)
    }

    /// Check that every node maps to a known rate card and multipliers are
    /// sane. Returns a list of problems; empty means valid.
    pub fn validate(&self) -> Vec<String> {
        let mut errs = Vec::new();
        let mut types = std::collections::BTreeSet::new();
        for c in std::iter::once(&self.default).chain(&self.rate_cards) {
            errs.extend(c.validate());
            if !types.insert(&c.node_type) {
                errs.push(format!("node_type {:?} has two rate cards", c.node_type));
            }
        }
        for (node, ty) in &self.nodes {
            if self.card_by_type(ty).is_none() {
                errs.push(format!("node {node:?} maps to unknown node_type {ty:?}"));
            }
        }
        for a in &self.adjustments {
            if !a.multiplier.is_finite() || a.multiplier < 0.0 {
                errs.push(format!(
                    "adjustment {:?} has invalid multiplier {}",
                    a.name, a.multiplier
                ));
            }
        }
        for t in &self.tokens {
            errs.extend(t.validate());
        }
        errs
    }

    /// The token price for a model call, if any matches.
    pub fn token_price_for(&self, u: &TokenUsage) -> Option<&TokenPrice> {
        self.tokens.iter().find(|t| t.matches(u))
    }

    /// Price one model call. Calls no price matches cost nothing and come
    /// back with `priced: false`.
    pub fn price_tokens(&self, u: &TokenUsage) -> TokenCost {
        match self.token_price_for(u) {
            Some(p) => p.price(u),
            None => TokenCost::unpriced(u),
        }
    }

    fn card_by_type(&self, ty: &str) -> Option<&RateCard> {
        std::iter::once(&self.default)
            .chain(&self.rate_cards)
            .find(|c| c.node_type == ty)
    }

    /// The rate card that applies to intervals on `node`.
    pub fn card_for(&self, node: &str) -> &RateCard {
        self.nodes
            .get(node)
            .and_then(|ty| self.card_by_type(ty))
            .unwrap_or(&self.default)
    }

    /// Product of all matching adjustment multipliers.
    pub fn multiplier(&self, i: &UsageInterval) -> f64 {
        self.adjustments
            .iter()
            .filter(|a| a.selector.matches(i))
            .map(|a| a.multiplier)
            .product()
    }

    /// Price one interval. `first_run` says whether it is part of its
    /// sandbox's first stretch (see [`FirstRun`]), which is where
    /// `minimum_secs` applies.
    ///
    /// An interval that continues an earlier one pays what the whole stretch
    /// costs so far less what the earlier part paid, so splitting a stretch
    /// never changes its total.
    pub fn price(&self, i: &UsageInterval, first_run: bool) -> CostRecord {
        let secs = match i.run_start_ms {
            None => self.billing.billable_secs(i.duration_secs(), first_run),
            Some(_) => {
                let before = i.start_ms.saturating_sub(i.run_start()) as f64 / 1000.0;
                let upto = i.end_ms.max(i.start_ms).saturating_sub(i.run_start()) as f64 / 1000.0;
                // An empty first part paid nothing, not a minimum.
                self.billing.billable_secs(upto, first_run && upto > 0.0)
                    - self
                        .billing
                        .billable_secs(before, first_run && before > 0.0)
            }
        };
        let mut c = CostRecord::price_secs(i, self.card_for(&i.node), secs);
        if self.billing.exclude_overhead {
            c.overhead = 0.0;
        }
        let m = self.multiplier(i);
        if m != 1.0 {
            c.scale(m);
        }
        c
    }

    /// Price a batch of intervals, applying `minimum_secs` to the first
    /// stretch of each sandbox. Output order matches input order.
    pub fn price_all(&self, intervals: &[UsageInterval]) -> Vec<CostRecord> {
        self.price_with(intervals, &FirstRun::index(intervals))
    }

    /// Like [`PriceModel::price_all`] when `intervals` is only part of a
    /// ledger: `first` holds each sandbox's first stretch in all of it.
    pub fn price_with(
        &self,
        intervals: &[UsageInterval],
        first: &HashMap<String, FirstRun>,
    ) -> Vec<CostRecord> {
        intervals
            .iter()
            .map(|i| self.price(i, first.get(&i.sandbox_id).is_some_and(|f| f.covers(i))))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Identity, Resources, SandboxState};

    fn card(ty: &str, vcpu_second: f64) -> RateCard {
        RateCard {
            node_type: ty.into(),
            vcpu_second,
            gib_second: 0.0,
            gb_month_stored: 0.0,
            gb_egress: 0.0,
            snapshot_gb_month: None,
            object_gb_month: None,
        }
    }

    fn interval(id: &str, node: &str, tenant: &str, start_ms: u64, end_ms: u64) -> UsageInterval {
        UsageInterval {
            interval_id: format!("{id}-{start_ms}"),
            sandbox_id: id.into(),
            node: node.into(),
            runtime: "firecracker".into(),
            state: SandboxState::Running,
            start_ms,
            end_ms,
            identity: Identity {
                tenant: Some(tenant.into()),
                ..Default::default()
            },
            resources: Resources {
                vcpu_alloc: 1,
                ..Default::default()
            },
            flags: vec![],
            run_start_ms: None,
        }
    }

    #[test]
    fn bare_rate_card_still_parses() {
        let m = PriceModel::from_json(
            r#"{"node_type":"x","vcpu_second":1,"gib_second":0,"gb_month_stored":0,"gb_egress":0}"#,
        )
        .unwrap();
        assert_eq!(m.default.node_type, "x");
        assert_eq!(m.currency, "USD");
    }

    #[test]
    fn node_picks_its_rate_card() {
        let mut m = PriceModel::from(card("a", 1.0));
        m.rate_cards.push(card("b", 2.0));
        m.nodes.insert("node-2".into(), "b".into());
        assert!(m.validate().is_empty());
        let c1 = m.price(&interval("s1", "node-1", "t", 0, 10_000), false);
        let c2 = m.price(&interval("s2", "node-2", "t", 0, 10_000), false);
        assert_eq!(c1.compute, 10.0);
        assert_eq!(c2.compute, 20.0);
    }

    #[test]
    fn unknown_node_type_is_reported() {
        let mut m = PriceModel::from(card("a", 1.0));
        m.nodes.insert("n".into(), "missing".into());
        assert_eq!(m.validate().len(), 1);
    }

    #[test]
    fn granularity_and_minimum() {
        let b = BillingRules {
            granularity_secs: 10,
            minimum_secs: 60,
            ..Default::default()
        };
        assert_eq!(b.billable_secs(12.5, false), 20.0);
        assert_eq!(b.billable_secs(12.5, true), 60.0);
        assert_eq!(b.billable_secs(75.0, true), 80.0);
    }

    #[test]
    fn minimum_applies_once_per_sandbox() {
        let mut m = PriceModel::from(card("a", 1.0));
        m.billing.minimum_secs = 60;
        // Out of order on purpose: the earliest start gets the minimum.
        let is = vec![
            interval("s1", "n", "t", 10_000, 20_000),
            interval("s1", "n", "t", 0, 10_000),
        ];
        let cs = m.price_all(&is);
        assert_eq!(cs[0].compute, 10.0);
        assert_eq!(cs[1].compute, 60.0);
    }

    #[test]
    fn splitting_a_run_does_not_change_its_price() {
        let mut m = PriceModel::from(card("a", 1.0));
        m.billing.minimum_secs = 60;
        m.billing.granularity_secs = 10;
        let whole = m.price_all(&[interval("s", "n", "t", 0, 113_000)])[0].total();
        assert_eq!(whole, 120.0);
        let mut b = interval("s", "n", "t", 12_000, 47_000);
        b.run_start_ms = Some(0);
        let mut c = interval("s", "n", "t", 47_000, 113_000);
        c.run_start_ms = Some(0);
        let parts = [interval("s", "n", "t", 0, 12_000), b, c];
        for order in [[0, 1, 2], [2, 1, 0], [1, 0, 2]] {
            let is: Vec<_> = order.iter().map(|n| parts[*n].clone()).collect();
            let sum: f64 = m.price_all(&is).iter().map(|c| c.total()).sum();
            assert_eq!(sum, whole, "{order:?}");
        }
    }

    #[test]
    fn the_minimum_goes_to_the_first_real_run() {
        let mut m = PriceModel::from(card("a", 1.0));
        m.billing.minimum_secs = 60;
        let total = |is: &[UsageInterval]| -> f64 {
            m.price_all(is).iter().map(|c| c.compute).sum::<f64>()
        };
        // Restored paused, then resumed.
        let empty = interval("s", "n", "t", 0, 0);
        let mut paused = interval("s", "n", "t", 0, 200);
        paused.interval_id = "p".into();
        paused.state = SandboxState::Paused;
        let run = |secs: u64| interval("s", "n", "t", 200, 200 + secs * 1_000);
        assert_eq!(total(&[empty.clone(), paused.clone(), run(100)]), 100.0);
        assert_eq!(total(&[empty.clone(), paused.clone(), run(5)]), 60.0);
        assert_eq!(total(&[empty.clone(), paused]), 0.0);
        // The agent stopped as it started: the rest continues the empty part.
        let mut rest = interval("s", "n", "t", 0, 5_000);
        rest.interval_id = "r".into();
        rest.run_start_ms = Some(0);
        assert_eq!(total(&[empty.clone(), rest]), 60.0);
        // A whole run nobody saw has no length, but it was one.
        let mut missed = empty;
        missed.flags = vec!["missed_start".into()];
        assert_eq!(total(&[missed]), 60.0);
    }

    #[test]
    fn a_window_does_not_move_the_minimum() {
        let mut m = PriceModel::from(card("a", 1.0));
        m.billing.minimum_secs = 60;
        let all = vec![
            interval("s", "n", "t", 0, 90_000),
            interval("s", "n", "t", 200_000, 201_000),
        ];
        let first = FirstRun::index(&all);
        assert_eq!(m.price_with(&all[1..], &first)[0].total(), 1.0);
    }

    #[test]
    fn typos_and_bad_prices_are_refused() {
        let base = r#""default":{"node_type":"x","vcpu_second":1,"gib_second":0,"gb_month_stored":0,"gb_egress":0}"#;
        for bad in [
            r#""billing":{"minimum_sec":60}"#,
            r#""adjustment":[]"#,
            r#""adjustments":[{"name":"a","match":{"tennant":"t"},"multiplier":1}]"#,
        ] {
            let e = PriceModel::from_json(&format!("{{{base},{bad}}}")).unwrap_err();
            assert!(e.to_string().contains("unknown field"), "{e}");
        }
        for v in [-1.0, f64::NAN, f64::INFINITY] {
            assert_eq!(PriceModel::from(card("a", v)).validate().len(), 1);
        }
        let mut m = PriceModel::from(card("a", 1.0));
        m.rate_cards.push(card("a", 2.0));
        assert_eq!(m.validate().len(), 1);
    }

    #[test]
    fn adjustments_compound_for_matching_intervals() {
        let mut m = PriceModel::from(card("a", 1.0));
        m.adjustments = vec![
            Adjustment {
                name: "acme".into(),
                selector: Selector {
                    tenant: Some("acme".into()),
                    ..Default::default()
                },
                multiplier: 0.5,
            },
            Adjustment {
                name: "all".into(),
                selector: Selector::default(),
                multiplier: 2.0,
            },
        ];
        let acme = m.price(&interval("s1", "n", "acme", 0, 10_000), false);
        let other = m.price(&interval("s2", "n", "globex", 0, 10_000), false);
        assert_eq!(acme.compute, 10.0);
        assert_eq!(other.compute, 20.0);
        assert_eq!(acme.total(), 10.0);
    }

    #[test]
    fn token_prices_parse_and_first_match_wins() {
        let m = PriceModel::from_json(
            r#"{"default":{"node_type":"x","vcpu_second":1,"gib_second":0,"gb_month_stored":0,"gb_egress":0},
                "tokens":[{"model":"big-*","input_per_mtok":2,"output_per_mtok":4},
                          {"model":"*","input_per_mtok":1,"output_per_mtok":1}]}"#,
        )
        .unwrap();
        assert!(m.validate().is_empty());
        let u = TokenUsage {
            model: Some("big-1".into()),
            input_tokens: 1_000_000,
            output_tokens: 1_000_000,
            ..Default::default()
        };
        assert_eq!(m.price_tokens(&u).total(), 6.0);
        let none = PriceModel::default().price_tokens(&u);
        assert!(!none.priced);
        assert_eq!(none.total(), 0.0);
    }

    #[test]
    fn overhead_can_be_left_unpriced() {
        let mut i = interval("vm", "node-1", "acme", 0, 10_000);
        i.resources.overhead_cpu_millis = 500;
        let mut m = PriceModel::from(card("t", 1.0));
        assert_eq!(m.price(&i, false).overhead, 5.0);
        m.billing.exclude_overhead = true;
        let c = m.price(&i, false);
        assert_eq!(c.overhead, 0.0);
        assert_eq!(c.total(), 10.0);
    }
}
