use std::{
    collections::{BTreeMap, HashMap},
    str::FromStr,
};

use mvmeter_core::{
    CostRecord, FirstRun, PriceModel, SandboxState, TokenCost, TokenUsage, UsageInterval,
};
use serde::{Deserialize, Serialize};

use crate::genai::SessionIndex;

/// A field that becomes a metric label.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum Dimension {
    Tenant,
    Session,
    Task,
    Sandbox,
    Node,
    Runtime,
    State,
    /// A key from `identity.labels`, exported as `label_<key>`.
    Label(String),
}

impl Dimension {
    /// Metric label name, sanitized to `[a-zA-Z_][a-zA-Z0-9_]*`.
    pub fn name(&self) -> String {
        match self {
            Dimension::Tenant => "tenant".into(),
            Dimension::Session => "session".into(),
            Dimension::Task => "task".into(),
            Dimension::Sandbox => "sandbox".into(),
            Dimension::Node => "node".into(),
            Dimension::Runtime => "runtime".into(),
            Dimension::State => "state".into(),
            Dimension::Label(k) => {
                let clean: String = k
                    .chars()
                    .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
                    .collect();
                format!("label_{clean}")
            }
        }
    }

    fn value(&self, i: &UsageInterval) -> String {
        let id = &i.identity;
        match self {
            Dimension::Tenant => id.tenant.clone(),
            Dimension::Session => id.session.clone(),
            Dimension::Task => id.task.clone(),
            Dimension::Sandbox => Some(i.sandbox_id.clone()),
            Dimension::Node => Some(i.node.clone()),
            Dimension::Runtime => Some(i.runtime.clone()),
            Dimension::State => Some(state_name(i.state).into()),
            Dimension::Label(k) => id.labels.get(k).cloned(),
        }
        .unwrap_or_default()
    }

    /// The label value for a model call. Only tenant, session and task
    /// apply; the rest are empty.
    fn token_value(&self, u: &TokenUsage) -> String {
        let id = &u.identity;
        match self {
            Dimension::Tenant => id.tenant.clone(),
            Dimension::Session => id.session.clone(),
            Dimension::Task => id.task.clone(),
            _ => None,
        }
        .unwrap_or_default()
    }

    /// Parse a comma-separated list such as `tenant,node,label:kind`.
    pub fn parse_list(s: &str) -> Result<Vec<Dimension>, String> {
        s.split(',')
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .map(str::parse)
            .collect()
    }
}

impl FromStr for Dimension {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, String> {
        Ok(match s {
            "tenant" => Dimension::Tenant,
            "session" => Dimension::Session,
            "task" => Dimension::Task,
            "sandbox" => Dimension::Sandbox,
            "node" => Dimension::Node,
            "runtime" => Dimension::Runtime,
            "state" => Dimension::State,
            _ => match s.strip_prefix("label:") {
                Some(k) if !k.is_empty() => Dimension::Label(k.into()),
                _ => {
                    return Err(format!(
                        "unknown dimension {s:?}; use tenant, session, task, sandbox, \
                         node, runtime, state or label:<key>"
                    ))
                }
            },
        })
    }
}

fn state_name(s: SandboxState) -> &'static str {
    match s {
        SandboxState::Running => "running",
        SandboxState::Paused => "paused",
        SandboxState::Snapshotted => "snapshotted",
    }
}

/// Totals for one label set.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct Point {
    pub intervals: u64,
    pub wall_secs: f64,
    pub cpu_alloc_secs: f64,
    pub cpu_used_secs: f64,
    pub mem_alloc_gib_secs: f64,
    pub net_tx_bytes: u64,
    pub net_rx_bytes: u64,
    pub cost_compute: f64,
    pub cost_memory: f64,
    pub cost_storage: f64,
    pub cost_egress: f64,
    pub cost_overhead: f64,
    pub cost_snapshot: f64,
    pub cost_idle_compute: f64,
    /// Snapshot storage held, in GB-seconds (1 GB = 10^9 bytes).
    pub snapshot_gb_secs: f64,
}

impl Point {
    /// Add one priced interval.
    fn add(&mut self, i: &UsageInterval, c: &CostRecord) {
        let secs = i.duration_secs();
        let r = &i.resources;
        self.intervals += 1;
        self.wall_secs += secs;
        if i.state == SandboxState::Running {
            self.cpu_alloc_secs += r.vcpu_alloc as f64 * secs;
        }
        self.cpu_used_secs += r.cpu_usage_usec as f64 / 1e6;
        if i.state != SandboxState::Snapshotted {
            self.mem_alloc_gib_secs += r.mem_alloc_bytes as f64 / (1u64 << 30) as f64 * secs;
        }
        self.net_tx_bytes += r.net_tx_bytes;
        self.net_rx_bytes += r.net_rx_bytes;
        self.snapshot_gb_secs += (r.snapshot_bytes + r.snapshot_object_bytes) as f64 / 1e9 * secs;
        self.add_cost(c, 1.0);
    }

    /// Add `sign` times a cost (only the cost counters).
    fn add_cost(&mut self, c: &CostRecord, sign: f64) {
        self.cost_compute += sign * c.compute;
        self.cost_memory += sign * c.memory;
        self.cost_storage += sign * c.storage;
        self.cost_egress += sign * c.egress;
        self.cost_overhead += sign * c.overhead;
        self.cost_snapshot += sign * c.snapshot;
        self.cost_idle_compute += sign * c.idle_compute;
    }
}

impl Point {
    /// Add `sign` times the cost counters of `p`.
    fn add_costs_of(&mut self, p: &Point, sign: f64) {
        self.cost_compute += sign * p.cost_compute;
        self.cost_memory += sign * p.cost_memory;
        self.cost_storage += sign * p.cost_storage;
        self.cost_egress += sign * p.cost_egress;
        self.cost_overhead += sign * p.cost_overhead;
        self.cost_snapshot += sign * p.cost_snapshot;
        self.cost_idle_compute += sign * p.cost_idle_compute;
    }
}

/// Model token totals for one label set plus model.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TokenPoint {
    pub calls: u64,
    /// Input tokens not read from or written to the cache.
    pub input_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    pub output_tokens: u64,
    pub cost_input: f64,
    pub cost_cache_read: f64,
    pub cost_cache_write: f64,
    pub cost_output: f64,
}

impl TokenPoint {
    fn add(&mut self, u: &TokenUsage, c: &TokenCost) {
        self.calls += 1;
        self.input_tokens += u.uncached_input_tokens();
        self.cache_read_tokens += u.cache_read_tokens;
        self.cache_write_tokens += u.cache_write_tokens;
        self.output_tokens += u.output_tokens;
        self.cost_input += c.input;
        self.cost_cache_read += c.cache_read;
        self.cost_cache_write += c.cache_write;
        self.cost_output += c.output;
    }
}

/// Everything an exporter needs: grouped totals plus ledger time bounds.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Snapshot {
    pub currency: String,
    /// Label names, in the same order as each key in `points`.
    pub label_names: Vec<String>,
    pub points: BTreeMap<Vec<String>, Point>,
    /// Earliest interval start, epoch ms (counter start time).
    pub first_start_ms: u64,
    /// Latest interval end, epoch ms (ledger freshness).
    pub last_end_ms: u64,
    /// Model token totals, keyed by the `label_names` values plus the
    /// model. Only tenant, session and task labels have values here.
    pub tokens: BTreeMap<Vec<String>, TokenPoint>,
}

impl Snapshot {
    /// Add priced model calls. `costs[n]` must be the price of `usage[n]`.
    pub fn add_tokens(&mut self, usage: &[TokenUsage], costs: &[TokenCost], dims: &[Dimension]) {
        assert_eq!(usage.len(), costs.len(), "one cost per call");
        for (u, c) in usage.iter().zip(costs) {
            let mut key: Vec<String> = dims.iter().map(|d| d.token_value(u)).collect();
            key.push(u.model.clone().unwrap_or_default());
            self.tokens.entry(key).or_default().add(u, c);
        }
    }
}

/// Group priced intervals by `dims`. `costs[n]` must be the price of
/// `intervals[n]`.
pub fn aggregate(
    intervals: &[UsageInterval],
    costs: &[CostRecord],
    dims: &[Dimension],
    currency: &str,
) -> Snapshot {
    assert_eq!(intervals.len(), costs.len(), "one cost per interval");
    let mut snap = Snapshot {
        currency: currency.into(),
        label_names: dims.iter().map(Dimension::name).collect(),
        first_start_ms: intervals.iter().map(|i| i.start_ms).min().unwrap_or(0),
        last_end_ms: intervals.iter().map(|i| i.end_ms).max().unwrap_or(0),
        ..Default::default()
    };
    for (i, c) in intervals.iter().zip(costs) {
        let key = dims.iter().map(|d| d.value(i)).collect();
        snap.points.entry(key).or_default().add(i, c);
    }
    snap
}

/// Keeps a [`Snapshot`] up to date as intervals arrive, so a long-running
/// exporter prices each interval once instead of re-reading the whole
/// ledger per scrape.
///
/// Matches [`aggregate`] over [`PriceModel::price_all`] for the same
/// intervals in any order, including `minimum_secs`: when an interval turns
/// out to start before the one that got its sandbox's minimum, the minimum
/// moves to it. Memory is one [`Point`] per label set, plus one small entry
/// per sandbox seen if the model has a `minimum_secs`.
pub struct Accumulator<'a> {
    model: &'a PriceModel,
    dims: Vec<Dimension>,
    snap: Snapshot,
    first: HashMap<String, First>,
    /// `None` when no model calls will be added.
    sessions: Option<SessionIndex>,
}

/// A sandbox's first stretch and what `minimum_secs` changed about its
/// price, so it can be taken back if an earlier stretch turns up.
#[derive(Serialize, Deserialize)]
struct First {
    run: FirstRun,
    /// Per label set: price(first = true) minus price(first = false), as
    /// the cost fields of a [`Point`].
    surcharge: Vec<(Vec<String>, Point)>,
}

/// The ledger side of an [`Accumulator`], to continue from after a restart.
/// Model token totals are not part of it: they come from span files, which
/// are read again.
#[derive(Serialize, Deserialize)]
pub struct Saved {
    points: Vec<(Vec<String>, Point)>,
    first_start_ms: u64,
    last_end_ms: u64,
    first: HashMap<String, First>,
    sessions: Option<SessionIndex>,
}

impl<'a> Accumulator<'a> {
    pub fn new(model: &'a PriceModel, dims: &[Dimension]) -> Self {
        let mut a = Self {
            model,
            dims: dims.to_vec(),
            snap: Snapshot::default(),
            first: HashMap::new(),
            sessions: Some(SessionIndex::default()),
        };
        a.reset();
        a
    }

    /// Don't remember which tenant and task each session belongs to. Saves
    /// memory when [`Accumulator::add_tokens`] is never called.
    pub fn without_tokens(mut self) -> Self {
        self.sessions = None;
        self
    }

    /// Forget the ledger's intervals (the ledger was replaced). Token
    /// totals come from span files, not the ledger, so they stay.
    pub fn reset(&mut self) {
        self.snap = Snapshot {
            currency: self.model.currency.clone(),
            label_names: self.dims.iter().map(Dimension::name).collect(),
            tokens: std::mem::take(&mut self.snap.tokens),
            ..Default::default()
        };
        self.first.clear();
    }

    /// Price model calls and add them. A call with no tenant or task takes
    /// them from the intervals seen so far for its session.
    pub fn add_tokens(&mut self, usage: &[TokenUsage]) {
        let mut usage = usage.to_vec();
        crate::genai::join_identity(
            &mut usage,
            self.sessions.as_ref().unwrap_or(&Default::default()),
        );
        let costs: Vec<TokenCost> = usage.iter().map(|u| self.model.price_tokens(u)).collect();
        self.snap.add_tokens(&usage, &costs, &self.dims);
    }

    pub fn add(&mut self, intervals: &[UsageInterval]) {
        if let Some(s) = &mut self.sessions {
            s.add(intervals);
        }
        for i in intervals {
            self.add_one(i);
        }
    }

    fn add_one(&mut self, i: &UsageInterval) {
        let s = &mut self.snap;
        let empty = s.points.is_empty();
        s.first_start_ms = if empty {
            i.start_ms
        } else {
            s.first_start_ms.min(i.start_ms)
        };
        s.last_end_ms = if empty {
            i.end_ms
        } else {
            s.last_end_ms.max(i.end_ms)
        };

        let key: Vec<String> = self.dims.iter().map(|d| d.value(i)).collect();
        let base = self.model.price(i, false);
        s.points.entry(key.clone()).or_default().add(i, &base);

        if self.model.billing.minimum_secs == 0 {
            return;
        }
        let Some(run) = FirstRun::new(i) else {
            return;
        };
        let f = self
            .first
            .entry(i.sandbox_id.clone())
            .or_insert_with(|| First {
                run: run.clone(),
                surcharge: vec![],
            });
        if f.run.starts_after(i) {
            for (key, p) in f.surcharge.drain(..) {
                s.points.entry(key).or_default().add_costs_of(&p, -1.0);
            }
            f.run = run;
        } else if f.run.covers(i) {
            f.run.extend(i);
        } else {
            return;
        }
        let mut surcharge = Point::default();
        surcharge.add_cost(&self.model.price(i, true), 1.0);
        surcharge.add_cost(&base, -1.0);
        if surcharge == Point::default() {
            return;
        }
        s.points
            .entry(key.clone())
            .or_default()
            .add_costs_of(&surcharge, 1.0);
        match f.surcharge.iter_mut().find(|(k, _)| *k == key) {
            Some((_, p)) => p.add_costs_of(&surcharge, 1.0),
            None => f.surcharge.push((key, surcharge)),
        }
    }

    /// The state to hand to [`Accumulator::restore`] later, as JSON.
    pub fn save(&self) -> serde_json::Result<serde_json::Value> {
        #[derive(Serialize)]
        struct Ref<'a> {
            points: Vec<(&'a Vec<String>, &'a Point)>,
            first_start_ms: u64,
            last_end_ms: u64,
            first: &'a HashMap<String, First>,
            sessions: &'a Option<SessionIndex>,
        }
        serde_json::to_value(Ref {
            points: self.snap.points.iter().collect(),
            first_start_ms: self.snap.first_start_ms,
            last_end_ms: self.snap.last_end_ms,
            first: &self.first,
            sessions: &self.sessions,
        })
    }

    /// Replace the ledger totals with saved ones. They must come from the
    /// same price model and dimensions.
    pub fn restore(&mut self, s: Saved) {
        self.snap.points = s.points.into_iter().collect();
        self.snap.first_start_ms = s.first_start_ms;
        self.snap.last_end_ms = s.last_end_ms;
        self.first = s.first;
        if self.sessions.is_some() {
            self.sessions = Some(s.sessions.unwrap_or_default());
        }
    }

    pub fn snapshot(&self) -> &Snapshot {
        &self.snap
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use mvmeter_core::{Identity, PriceModel, RateCard, Resources};

    pub(crate) fn sample() -> (Vec<UsageInterval>, Vec<CostRecord>) {
        let mk = |sandbox: &str, tenant: Option<&str>, state, start_ms, end_ms| UsageInterval {
            interval_id: format!("{sandbox}-{start_ms}"),
            sandbox_id: sandbox.into(),
            node: "node-1".into(),
            runtime: "firecracker".into(),
            state,
            start_ms,
            end_ms,
            identity: Identity {
                tenant: tenant.map(Into::into),
                labels: [("kind".to_string(), "build".to_string())].into(),
                ..Default::default()
            },
            resources: Resources {
                vcpu_alloc: 2,
                cpu_usage_usec: 5_000_000,
                net_tx_bytes: 100,
                ..Default::default()
            },
            flags: vec![],
            run_start_ms: None,
        };
        let is = vec![
            mk("a", Some("acme"), SandboxState::Running, 1_000, 11_000),
            mk("a", Some("acme"), SandboxState::Paused, 11_000, 21_000),
            mk("b", None, SandboxState::Running, 2_000, 12_000),
        ];
        let model = PriceModel::from(RateCard {
            node_type: "t".into(),
            vcpu_second: 1.0,
            gib_second: 0.0,
            gb_month_stored: 0.0,
            gb_egress: 0.0,
            snapshot_gb_month: None,
            object_gb_month: None,
        });
        let cs = model.price_all(&is);
        (is, cs)
    }

    #[test]
    fn groups_by_dimensions() {
        let (is, cs) = sample();
        let s = aggregate(&is, &cs, &[Dimension::Tenant], "USD");
        assert_eq!(s.label_names, vec!["tenant"]);
        assert_eq!(s.points.len(), 2);
        let acme = &s.points[&vec!["acme".to_string()]];
        assert_eq!(acme.intervals, 2);
        assert_eq!(acme.cost_compute, 20.0); // paused interval pays no compute
        assert_eq!(acme.cpu_alloc_secs, 20.0);
        assert_eq!(s.points[&vec![String::new()]].intervals, 1);
        assert_eq!((s.first_start_ms, s.last_end_ms), (1_000, 21_000));
    }

    #[test]
    fn parses_dimension_lists() {
        assert_eq!(
            Dimension::parse_list("tenant, state,label:team-name").unwrap(),
            vec![
                Dimension::Tenant,
                Dimension::State,
                Dimension::Label("team-name".into())
            ]
        );
        assert_eq!(
            Dimension::Label("team-name".into()).name(),
            "label_team_name"
        );
        assert!(Dimension::parse_list("bogus").is_err());
    }

    #[test]
    fn accumulator_matches_batch_aggregate_in_any_order() {
        let (mut is, _) = sample();
        let mut model = PriceModel::from(RateCard {
            node_type: "t".into(),
            vcpu_second: 1.0,
            gib_second: 0.0,
            gb_month_stored: 0.0,
            gb_egress: 0.0,
            snapshot_gb_month: None,
            object_gb_month: None,
        });
        model.billing.minimum_secs = 60;
        let dims = [Dimension::Tenant, Dimension::State];
        // Feed a's second run, b, a's paused interval, then a's first run,
        // which must take over a's minimum.
        let mut again = is[0].clone();
        again.interval_id = "a-again".into();
        (again.start_ms, again.end_ms) = (30_000, 40_000);
        is.push(again);
        is.reverse();
        let mut acc = Accumulator::new(&model, &dims);
        for i in &is {
            acc.add(std::slice::from_ref(i));
        }
        let want = aggregate(&is, &model.price_all(&is), &dims, &model.currency);
        let got = acc.snapshot();
        assert_eq!(got.label_names, want.label_names);
        assert_eq!(
            (got.first_start_ms, got.last_end_ms),
            (want.first_start_ms, want.last_end_ms)
        );
        assert_eq!(got.points.len(), want.points.len());
        for (k, w) in &want.points {
            let g = &got.points[k];
            assert_eq!(g.intervals, w.intervals, "{k:?}");
            assert!(
                (g.cost_compute - w.cost_compute).abs() < 1e-9,
                "{k:?}: {g:?} vs {w:?}"
            );
            assert!(
                (g.cost_idle_compute - w.cost_idle_compute).abs() < 1e-9,
                "{k:?}"
            );
            assert!((g.wall_secs - w.wall_secs).abs() < 1e-9, "{k:?}");
        }
        // The paused interval came first but a's running one is earlier.
        let paused = &got.points[&vec!["acme".to_string(), "paused".to_string()]];
        assert!(paused.cost_compute.abs() < 1e-9);
        let running = &got.points[&vec!["acme".to_string(), "running".to_string()]];
        assert!((running.cost_compute - 140.0).abs() < 1e-9, "{running:?}");
    }

    #[test]
    fn accumulator_prices_split_runs_and_resumes_from_saved_state() {
        let (is, _) = sample();
        let mut model = PriceModel::default();
        model.billing.minimum_secs = 60;
        model.billing.granularity_secs = 7;
        let mut parts = vec![];
        let part = |n: u64, from: u64, to: u64| {
            let mut i = is[0].clone();
            i.interval_id = format!("p{n}");
            i.start_ms = from;
            i.end_ms = to;
            i.run_start_ms = (n > 0).then_some(1_000);
            // The tenant became known halfway.
            i.identity.tenant = (n > 1).then(|| "acme".to_string());
            i
        };
        for (n, (from, to)) in [(1_000, 11_000), (11_000, 45_000), (45_000, 99_000)]
            .into_iter()
            .enumerate()
        {
            parts.push(part(n as u64, from, to));
        }
        let mut before = is[1].clone();
        (before.start_ms, before.end_ms) = (500, 900);
        parts.push(before);
        let dims = [Dimension::Tenant, Dimension::State];
        for order in [[0, 1, 2, 3], [3, 2, 1, 0], [2, 0, 3, 1], [1, 3, 0, 2]] {
            let is: Vec<_> = order.iter().map(|n| parts[*n].clone()).collect();
            let want = aggregate(&is, &model.price_all(&is), &dims, &model.currency);
            let mut acc = Accumulator::new(&model, &dims);
            for i in &is {
                acc.add(std::slice::from_ref(i));
                // Restart after every interval.
                let saved = serde_json::to_string(&acc.save().unwrap()).unwrap();
                acc = Accumulator::new(&model, &dims);
                acc.restore(serde_json::from_str(&saved).unwrap());
            }
            for (k, w) in &want.points {
                let g = &acc.snapshot().points[k];
                assert!(
                    (g.cost_compute - w.cost_compute).abs() < 1e-9
                        && (g.cost_memory - w.cost_memory).abs() < 1e-9,
                    "{order:?} {k:?}: {g:?} vs {w:?}"
                );
            }
        }
    }

    #[test]
    fn accumulator_tokens_take_tenant_from_the_session_and_survive_reset() {
        let model = PriceModel::from_json(
            r#"{"default":{"node_type":"x","vcpu_second":1,"gib_second":0,"gb_month_stored":0,"gb_egress":0},
                "tokens":[{"model":"*","input_per_mtok":1,"output_per_mtok":1}]}"#,
        )
        .unwrap();
        let (mut is, _) = sample();
        is[0].identity.session = Some("s1".into());
        let mut acc = Accumulator::new(&model, &[Dimension::Tenant]);
        acc.add(&is);
        let u = TokenUsage {
            id: "t/1".into(),
            identity: Identity {
                session: Some("s1".into()),
                ..Default::default()
            },
            model: Some("m".into()),
            input_tokens: 1_000_000,
            ..Default::default()
        };
        acc.add_tokens(&[u]);
        let key = vec!["acme".to_string(), "m".to_string()];
        assert_eq!(acc.snapshot().tokens[&key].cost_input, 1.0);
        acc.reset();
        assert!(acc.snapshot().points.is_empty());
        assert_eq!(acc.snapshot().tokens[&key].calls, 1);
    }
}
