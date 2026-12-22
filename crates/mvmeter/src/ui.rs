//! The operator's cost page: one static page and the JSON it draws.
//!
//! It shows every tenant and has no login, so where it may be reached from
//! is decided by the caller (see `serve` in `main.rs`). Names in the ledger
//! can be chosen by tenants, so the page only ever inserts them as text and
//! its content security policy allows no inline script.

use std::{
    collections::{BTreeMap, BTreeSet},
    net::IpAddr,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use mvmeter_core::{
    whatif::{self, Policy},
    PriceModel, Rollup,
};
use serde::Serialize;

use crate::http::{query_param, Direct, Reply, Request};

/// Rows sent per level; what is left out is summed into one more row.
const MAX_TENANTS: usize = 200;
const MAX_SESSIONS: usize = 50;
/// A repeated question within this time gets the same answer.
const FRESH: Duration = Duration::from_secs(5);

const HEADERS: &str = "Cache-Control: no-store\r\n\
    X-Content-Type-Options: nosniff\r\n\
    Referrer-Policy: no-referrer\r\n\
    Cross-Origin-Resource-Policy: same-origin\r\n\
    Content-Security-Policy: default-src 'none'; script-src 'self'; style-src 'self'; \
    connect-src 'self'; img-src data:; base-uri 'none'; form-action 'none'; \
    frame-ancestors 'none'\r\n";

pub struct Ui {
    pub ledger: PathBuf,
    pub model: PriceModel,
    /// No `--rates` given: the page says its prices are only examples.
    pub example_prices: bool,
    /// `--spans` given: the page says it leaves token cost out.
    pub has_spans: bool,
    /// Served on a loopback address: refuse any other name for it, so a web
    /// site can't read the page by pointing its own name at 127.0.0.1 (DNS
    /// rebinding).
    pub local_only: bool,
}

/// The last answer, by query.
type Cache = Mutex<Option<(String, Instant, String)>>;

impl Ui {
    pub fn into_direct(self) -> Direct {
        let cache = Cache::default();
        Arc::new(move |r| self.route(r, &cache))
    }

    fn route(&self, r: &Request, cache: &Cache) -> Option<Reply> {
        let asset = |ctype, body: &str| Reply::new("200 OK", ctype, body.to_string());
        let known = matches!(
            r.path.as_str(),
            "/" | "/ui/app.js" | "/ui/style.css" | "/ui/summary"
        );
        if !known {
            return None;
        }
        let mut reply = if self.local_only && !r.host.as_deref().is_none_or(is_local_name) {
            Reply::new(
                "403 Forbidden",
                "text/plain",
                "open this page as localhost or 127.0.0.1\n".into(),
            )
        } else {
            match r.path.as_str() {
                "/" => asset("text/html; charset=utf-8", include_str!("ui/index.html")),
                "/ui/app.js" => asset("text/javascript; charset=utf-8", include_str!("ui/app.js")),
                "/ui/style.css" => asset("text/css; charset=utf-8", include_str!("ui/style.css")),
                _ => self.summary(&r.query, cache),
            }
        };
        reply.headers = HEADERS;
        Some(reply)
    }

    fn summary(&self, query: &str, cache: &Cache) -> Reply {
        let (window_ms, policy) = match parse(query) {
            Ok(p) => p,
            Err(e) => {
                return Reply::new("400 Bad Request", "text/plain", format!("{e:#}\n"));
            }
        };
        // Held while reading, so many open pages cost one read at a time.
        let mut last = cache.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((q, at, body)) = &*last {
            if q == query && at.elapsed() < FRESH {
                return Reply::json(body.clone());
            }
        }
        let body = self
            .read(window_ms, &policy, crate::now_ms())
            .map(|s| serde_json::to_string(&s).expect("summary serializes"));
        match body {
            Ok(body) => {
                *last = Some((query.to_string(), Instant::now(), body.clone()));
                Reply::json(body)
            }
            Err(e) => {
                eprintln!("mvmeter: cost page: {e}");
                Reply::new(
                    "500 Internal Server Error",
                    "text/plain",
                    format!("reading the ledger: {e}\n"),
                )
            }
        }
    }

    /// The same figures as `cost` and `idle --what-if` with `--since`.
    fn read(
        &self,
        window_ms: Option<u64>,
        policy: &Policy,
        now_ms: u64,
    ) -> mvmeter_store::Result<Summary> {
        let cutoff = window_ms.map_or(0, |w| now_ms.saturating_sub(w));
        let mut all = Group::default();
        let mut tenants: BTreeMap<Option<String>, Tenant> = BTreeMap::new();
        let mut nodes = BTreeSet::new();
        let (mut runs, mut measured) = (0, 0);
        let (mut unknown_size, mut last_end_ms) = (0, None);
        mvmeter_store::each_sandbox(&self.ledger, cutoff, |intervals, first| {
            let costs = self.model.price_with(intervals, first);
            // A sandbox can change hands; count it once for each.
            let mut seen = BTreeSet::new();
            let mut unknown = false;
            for (i, c) in intervals.iter().zip(&costs) {
                let (tenant, session) = (&i.identity.tenant, &i.identity.session);
                let t = tenants.entry(tenant.clone()).or_default();
                let s = t.sessions.entry(session.clone()).or_default();
                all.rollup.add(i, c);
                t.group.rollup.add(i, c);
                s.rollup.add(i, c);
                if seen.insert((tenant, Some(session))) {
                    s.rollup.sandboxes += 1;
                }
                if seen.insert((tenant, None)) {
                    t.group.rollup.sandboxes += 1;
                }
                if !nodes.contains(&i.node) {
                    nodes.insert(i.node.clone());
                }
                unknown |= crate::alloc_unknown(i);
                last_end_ms = last_end_ms.max(Some(i.end_ms));
            }
            all.rollup.sandboxes += 1;
            unknown_size += unknown as u64;
            for e in whatif::estimate_priced(intervals, &costs, policy, &self.model) {
                runs += 1;
                measured += e.exact as u64;
                let id = &intervals[e.first].identity;
                let t = tenants.entry(id.tenant.clone()).or_default();
                let s = t.sessions.entry(id.session.clone()).or_default();
                for g in [&mut all, &mut t.group, s] {
                    g.saved.0 += e.saved.0;
                    g.saved.1 += e.saved.1;
                }
            }
        })?;
        let tenants = tenants
            .into_iter()
            .map(|(name, t)| {
                let sessions = t.sessions.into_iter().map(|(n, g)| g.row(n)).collect();
                let mut row = t.group.row(name);
                row.sessions = Some(Rows::top(sessions, MAX_SESSIONS));
                row
            })
            .collect();
        Ok(Summary {
            now_ms,
            last_end_ms,
            currency: self.model.currency.clone(),
            example_prices: self.example_prices,
            has_spans: self.has_spans,
            node: nodes.first().cloned(),
            nodes: nodes.len(),
            unknown_size,
            runs,
            measured,
            idle_below: policy.idle_below,
            total: all.row(None),
            tenants: Rows::top(tenants, MAX_TENANTS),
        })
    }
}

/// `since=24h` (or `all`), `action=pause|snapshot`, `after=30s`.
fn parse(query: &str) -> anyhow::Result<(Option<u64>, Policy)> {
    let get = |key, default| query_param(query, key).unwrap_or(default);
    let window_ms = match get("since", "24h") {
        "all" => None,
        w => Some(crate::parse_window_ms(w)?),
    };
    let policy = format!("{}={}", get("action", "pause"), get("after", "30s"));
    Ok((window_ms, policy.parse().map_err(anyhow::Error::msg)?))
}

/// Whether a `Host` header names this machine's loopback interface.
fn is_local_name(host: &str) -> bool {
    let name = match host.strip_prefix('[') {
        Some(v6) => v6.split(']').next().unwrap_or(""),
        None => host.rsplit_once(':').map_or(host, |(h, _)| h),
    };
    let name = name.to_ascii_lowercase();
    name == "localhost"
        || name.ends_with(".localhost")
        || name.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

#[derive(Default)]
struct Group {
    rollup: Rollup,
    saved: (f64, f64),
}

#[derive(Default)]
struct Tenant {
    group: Group,
    sessions: BTreeMap<Option<String>, Group>,
}

impl Group {
    fn row(self, name: Option<String>) -> Row {
        let r = self.rollup;
        Row {
            name,
            sandboxes: r.sandboxes,
            wall_secs: r.wall_secs,
            active: (r.cpu_alloc_secs > 0.0).then(|| r.active_ratio()),
            cost: r.total,
            idle: r.idle_compute,
            saved: self.saved,
            sessions: None,
        }
    }
}

#[derive(Serialize)]
struct Summary {
    now_ms: u64,
    last_end_ms: Option<u64>,
    currency: String,
    example_prices: bool,
    has_spans: bool,
    /// One of the nodes, and how many there are.
    node: Option<String>,
    nodes: usize,
    /// Sandboxes that are partly unpriced for lack of a size.
    unknown_size: u64,
    /// Runs the what-if looked at, and how many of them were sampled.
    runs: u64,
    measured: u64,
    idle_below: f64,
    total: Row,
    tenants: Rows,
}

#[derive(Serialize)]
struct Row {
    /// `None` when the intervals carry no tenant or session.
    name: Option<String>,
    sandboxes: u64,
    wall_secs: f64,
    /// CPU used over CPU allocated; `None` when nothing was allocated.
    active: Option<f64>,
    cost: f64,
    /// The idle share of compute, part of `cost`.
    idle: f64,
    /// What the policy would have saved, low and high.
    saved: (f64, f64),
    #[serde(skip_serializing_if = "Option::is_none")]
    sessions: Option<Rows>,
}

/// The costliest rows, and the sum of those left out.
#[derive(Serialize)]
struct Rows {
    count: usize,
    top: Vec<Row>,
    rest: Option<Rest>,
}

#[derive(Default, Serialize)]
struct Rest {
    count: usize,
    cost: f64,
    idle: f64,
    saved: (f64, f64),
}

impl Rows {
    fn top(mut rows: Vec<Row>, max: usize) -> Self {
        rows.sort_by(|a, b| b.cost.total_cmp(&a.cost));
        let count = rows.len();
        let rest = (count > max).then(|| {
            rows.drain(max..).fold(Rest::default(), |mut r, row| {
                r.count += 1;
                r.cost += row.cost;
                r.idle += row.idle;
                r.saved.0 += row.saved.0;
                r.saved.1 += row.saved.1;
                r
            })
        });
        Rows {
            count,
            top: rows,
            rest,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_loopback_names_are_local() {
        for ok in [
            "localhost",
            "LOCALHOST:9464",
            "mvmeter.localhost:1",
            "127.0.0.1:9464",
            "127.0.0.2",
            "[::1]:9464",
        ] {
            assert!(is_local_name(ok), "{ok}");
        }
        for bad in [
            "",
            "evil.example:9464",
            "localhost.evil.example",
            "127.0.0.1.evil.example",
            "10.0.0.1:9464",
            "[2001:db8::1]:9464",
        ] {
            assert!(!is_local_name(bad), "{bad}");
        }
    }

    #[test]
    fn queries_have_defaults_and_bad_ones_are_errors() {
        let (w, p) = parse("").unwrap();
        assert_eq!((w, p.after_secs), (Some(86_400_000), 30.0));
        let (w, p) = parse("since=all&action=snapshot&after=5m").unwrap();
        assert_eq!((w, p.after_secs), (None, 300.0));
        assert_eq!(p.action, whatif::Action::Snapshot);
        for bad in [
            "since=x",
            "since=",
            "since=99999999999999999d",
            "action=stop",
            "after=-1s",
            "after=%3Cb%3E",
        ] {
            assert!(parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn rows_left_out_are_summed() {
        let row = |cost| Row {
            name: None,
            sandboxes: 1,
            wall_secs: 1.0,
            active: None,
            cost,
            idle: cost / 2.0,
            saved: (0.0, cost / 4.0),
            sessions: None,
        };
        let r = Rows::top(vec![row(1.0), row(4.0), row(2.0)], 1);
        assert_eq!((r.count, r.top.len(), r.top[0].cost), (3, 1, 4.0));
        let rest = r.rest.unwrap();
        assert_eq!((rest.count, rest.cost, rest.idle), (2, 3.0, 1.5));
        assert!(Rows::top(vec![row(1.0)], 1).rest.is_none());
    }
}
