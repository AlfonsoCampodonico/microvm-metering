use std::{collections::BTreeMap, str::FromStr};

use mvmeter_core::{CostRecord, SandboxState, UsageInterval};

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
#[derive(Debug, Clone, Default, PartialEq)]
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
    pub cost_idle_compute: f64,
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
        let p = snap.points.entry(key).or_default();
        let secs = i.duration_secs();
        let r = &i.resources;
        p.intervals += 1;
        p.wall_secs += secs;
        if i.state == SandboxState::Running {
            p.cpu_alloc_secs += r.vcpu_alloc as f64 * secs;
        }
        p.cpu_used_secs += r.cpu_usage_usec as f64 / 1e6;
        if i.state != SandboxState::Snapshotted {
            p.mem_alloc_gib_secs += r.mem_alloc_bytes as f64 / (1u64 << 30) as f64 * secs;
        }
        p.net_tx_bytes += r.net_tx_bytes;
        p.net_rx_bytes += r.net_rx_bytes;
        p.cost_compute += c.compute;
        p.cost_memory += c.memory;
        p.cost_storage += c.storage;
        p.cost_egress += c.egress;
        p.cost_idle_compute += c.idle_compute;
    }
    snap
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
}
