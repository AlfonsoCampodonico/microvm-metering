//! `mvmeter fleet`: the aggregator, and the node API it pulls from.

use std::{
    cell::RefCell,
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{bail, Context};
use clap::{Args, Subcommand};
use mvmeter_core::{PriceModel, UsageInterval};
use mvmeter_fleet::{
    alloc::{allocate, AllocationConfig, FleetReport},
    host, open,
    pull::BoxError,
    pull_once,
    reconcile::{reconcile, Bill, Reconciliation},
    wire::{self, IntervalsPage, NodeInfo},
    FleetStore, Source,
};
use mvmeter_store::LedgerFile;

use crate::http::{self, PushOptions, Reply};

// ---------------------------------------------------------------- node side

/// `/v1/node` and `/v1/intervals` for `mvmeter serve`.
pub struct NodeApi {
    ledger: RefCell<LedgerFile>,
    node: String,
    instance_id: Option<String>,
    /// The agent's checkpoint, with what is not in the ledger yet.
    checkpoint: Option<PathBuf>,
}

impl NodeApi {
    pub fn open(
        ledger: &Path,
        node: String,
        instance_id: Option<String>,
        checkpoint: Option<PathBuf>,
    ) -> anyhow::Result<Self> {
        Ok(NodeApi {
            ledger: LedgerFile::open(ledger)
                .with_context(|| format!("opening ledger {}", ledger.display()))?
                .into(),
            node,
            instance_id: instance_id.or_else(detect_instance_id),
            checkpoint,
        })
    }

    pub fn route(&self, path: &str, query: &str) -> Option<anyhow::Result<Reply>> {
        match path {
            "/v1/node" => Some(self.node_info().map(|n| json(&n))),
            "/v1/intervals" => Some(self.intervals(query).map(|p| json(&p))),
            _ => None,
        }
    }

    fn node_info(&self) -> anyhow::Result<NodeInfo> {
        let h = host::read(Path::new("/")).context("reading host capacity")?;
        let mut file = self.ledger.borrow_mut();
        file.refresh().context("reopening the ledger")?;
        Ok(NodeInfo {
            node: self.node.clone(),
            ledger_id: file.ledger_id().to_string(),
            vcpus: h.vcpus,
            mem_bytes: h.mem_bytes,
            boot_ms: h.boot_ms,
            instance_id: self.instance_id.clone(),
            max_seq: file.ledger().max_seq()?,
            open: self.still_open(),
        })
    }

    /// An unreadable checkpoint must not stop the pull or the node's uptime.
    fn still_open(&self) -> Option<Vec<UsageInterval>> {
        let path = self.checkpoint.as_ref()?;
        open::read(path, &self.node, crate::now_ms()).unwrap_or_else(|e| {
            eprintln!("mvmeter: reading {}: {e}", path.display());
            None
        })
    }

    fn intervals(&self, query: &str) -> anyhow::Result<IntervalsPage> {
        let num = |k: &str| -> anyhow::Result<Option<i64>> {
            http::query_param(query, k)
                .map(|v| v.parse::<i64>().with_context(|| format!("bad {k}={v}")))
                .transpose()
        };
        let after = num("after")?.unwrap_or(0);
        let limit = num("limit")?.map_or(wire::DEFAULT_PAGE, |l| {
            l.clamp(1, wire::MAX_PAGE as i64) as u32
        });
        let mut file = self.ledger.borrow_mut();
        file.refresh().context("reopening the ledger")?;
        let p = file.ledger().read_page(after, limit)?;
        Ok(IntervalsPage {
            node: self.node.clone(),
            ledger_id: file.ledger_id().to_string(),
            next: p.next,
            max: p.max,
            intervals: p.intervals,
        })
    }
}

fn json<T: serde::Serialize>(v: &T) -> Reply {
    Reply::json(serde_json::to_string(v).expect("wire types serialize"))
}

/// On AWS Nitro instances the DMI board asset tag is the instance ID, so
/// bill lines can be matched without asking the metadata service.
fn detect_instance_id() -> Option<String> {
    std::fs::read_to_string("/sys/devices/virtual/dmi/id/board_asset_tag")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| s.starts_with("i-"))
}

// --------------------------------------------------------------- aggregator

#[derive(Subcommand)]
pub enum FleetCmd {
    /// Pull every node's ledger into the fleet store, once or forever.
    Pull(PullArgs),
    /// Fleet cost over a window, with shared cost allocated by the policies
    /// in the price model's `allocation` section.
    Cost {
        #[command(flatten)]
        window: Window,
        /// Owner field, overriding `allocation.group_by`: tenant, session,
        /// task, sandbox, node, runtime or label:<key>.
        #[arg(long)]
        by: Option<String>,
        /// Print JSON instead of a table.
        #[arg(long)]
        json: bool,
    },
    /// Compare what each node cost by the meter with the cloud bill. Exits
    /// non-zero when the fleet total is off by more than --tolerance.
    Reconcile {
        #[command(flatten)]
        window: Window,
        /// Bill as CSV with a header row, e.g. a Cost and Usage Report
        /// export filtered to instance usage.
        #[arg(long)]
        bill: PathBuf,
        /// Column holding the node name or instance ID.
        #[arg(long, default_value = "node")]
        bill_node_column: String,
        /// Column holding the cost.
        #[arg(long, default_value = "cost")]
        bill_cost_column: String,
        /// Allowed difference of the fleet total, in percent.
        #[arg(long, default_value_t = 5.0)]
        tolerance: f64,
        #[arg(long)]
        json: bool,
    },
    /// Node boots seen by the aggregator, with capacity and uptime.
    Nodes {
        #[command(flatten)]
        window: Window,
    },
}

#[derive(Args)]
pub struct FleetArgs {
    /// Fleet store (a SQLite ledger with cursor and node tables).
    #[arg(long, default_value = "/var/lib/mvmeter/fleet.db")]
    store: PathBuf,
    #[command(subcommand)]
    cmd: FleetCmd,
}

#[derive(Args)]
pub struct PullArgs {
    /// Node base URL, e.g. https://node-1:9464. Repeatable.
    #[arg(long = "target")]
    targets: Vec<String>,
    /// File with one base URL per line (# comments allowed). Re-read every
    /// round, so a ConfigMap or a discovery sidecar can keep it current.
    #[arg(long)]
    targets_file: Option<PathBuf>,
    /// Base URL whose host name resolves to every node (e.g. a headless
    /// Service). Each address becomes a target, every round.
    #[arg(long)]
    targets_dns: Option<String>,
    /// Seconds between rounds. 0 pulls once and exits.
    #[arg(long, default_value_t = 30)]
    every: u64,
    /// Intervals per request.
    #[arg(long, default_value_t = wire::DEFAULT_PAGE)]
    page_size: u32,
    /// Pages per node per round; a node further behind catches up over the
    /// next rounds.
    #[arg(long, default_value_t = 20)]
    max_pages: u32,
    /// Nodes pulled at the same time.
    #[arg(long, default_value_t = 16)]
    parallel: usize,
    /// PEM bundle of CAs that signed the nodes' serving certificates.
    #[arg(long)]
    ca_cert: Option<PathBuf>,
    /// PEM client certificate for mutual TLS (needs --client-key).
    #[arg(long, requires = "client_key")]
    client_cert: Option<PathBuf>,
    #[arg(long, requires = "client_cert")]
    client_key: Option<PathBuf>,
    /// Offer only post-quantum (X25519MLKEM768) key exchange.
    #[arg(long)]
    require_post_quantum: bool,
    /// Request timeout per page, in seconds.
    #[arg(long, default_value_t = 30)]
    timeout_secs: u64,
}

/// `[--from, --to)`. Dates are UTC (`2026-11-01` or `2026-11-01T06:00:00Z`).
/// Without --from, the global --since applies; without either, all time.
#[derive(Args)]
pub struct Window {
    #[arg(long)]
    from: Option<String>,
    /// Defaults to now.
    #[arg(long)]
    to: Option<String>,
}

impl Window {
    fn resolve(&self, since_ms: Option<u64>, now: u64) -> anyhow::Result<(u64, u64)> {
        let to = self
            .to
            .as_deref()
            .map(parse_time)
            .transpose()?
            .unwrap_or(now);
        let from = match (&self.from, since_ms) {
            (Some(f), _) => parse_time(f)?,
            (None, Some(w)) => to.saturating_sub(w),
            (None, None) => 0,
        };
        if from >= to {
            bail!("--from must be before --to");
        }
        Ok((from, to))
    }
}

pub fn run(
    args: &FleetArgs,
    model: &PriceModel,
    rates: Option<&Path>,
    since_ms: Option<u64>,
) -> anyhow::Result<()> {
    let now = crate::now_ms();
    match &args.cmd {
        FleetCmd::Pull(p) => pull(&args.store, p),
        FleetCmd::Cost { window, by, json } => {
            let (from, to) = window.resolve(since_ms, now)?;
            let mut cfg = allocation(rates)?;
            if let Some(b) = by {
                cfg.group_by = b.clone();
                let problems = cfg.validate();
                if !problems.is_empty() {
                    bail!("{}", problems.join("; "));
                }
            }
            let (report, silent) = report(&args.store, model, &cfg, from, to)?;
            if *json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                print_cost(&report, &silent, now);
            }
            Ok(())
        }
        FleetCmd::Reconcile {
            window,
            bill,
            bill_node_column,
            bill_cost_column,
            tolerance,
            json,
        } => {
            let (from, to) = window.resolve(since_ms, now)?;
            let text = std::fs::read_to_string(bill)
                .with_context(|| format!("reading bill {}", bill.display()))?;
            let bill = Bill::from_csv(&text, bill_node_column, bill_cost_column)
                .map_err(anyhow::Error::msg)?;
            let (report, _) = report(&args.store, model, &allocation(rates)?, from, to)?;
            let r = reconcile(&report.nodes, &bill, *tolerance);
            if *json {
                println!("{}", serde_json::to_string_pretty(&r)?);
            } else {
                print_reconciliation(&r, &report);
            }
            if !r.passes() {
                std::process::exit(1);
            }
            Ok(())
        }
        FleetCmd::Nodes { window } => {
            let (from, to) = window.resolve(since_ms, now)?;
            let store = FleetStore::open(&args.store)?;
            println!(
                "{:<28} {:<20} {:>5} {:>8} {:>10} {:<20} {:<20}",
                "NODE", "INSTANCE", "VCPUS", "MEM GIB", "UP HOURS", "BOOTED", "LAST SEEN"
            );
            for b in store.nodes_in(from, to)? {
                println!(
                    "{:<28} {:<20} {:>5} {:>8.1} {:>10.2} {:<20} {:<20}",
                    b.node,
                    b.instance_id.as_deref().unwrap_or("-"),
                    b.vcpus,
                    b.mem_bytes as f64 / (1u64 << 30) as f64,
                    b.up_ms_in(from, to) as f64 / 3_600_000.0,
                    fmt_time(b.boot_ms),
                    fmt_time(b.last_seen_ms)
                );
            }
            Ok(())
        }
    }
}

fn allocation(rates: Option<&Path>) -> anyhow::Result<AllocationConfig> {
    match rates {
        None => Ok(AllocationConfig::default()),
        Some(p) => {
            let text = std::fs::read_to_string(p)?;
            AllocationConfig::from_price_model_json(&text)
                .map_err(|e| anyhow::anyhow!("allocation in {}: {e}", p.display()))
        }
    }
}

/// The report, and the nodes in it that did not say what is still open there.
fn report(
    store: &Path,
    model: &PriceModel,
    cfg: &AllocationConfig,
    from: u64,
    to: u64,
) -> anyhow::Result<(FleetReport, Vec<String>)> {
    let store = FleetStore::open(store)
        .with_context(|| format!("opening fleet store {}", store.display()))?;
    // Open intervals first: a pull in between may close some, not lose them.
    let by_node = store.open_by_node()?;
    let mut intervals = store.intervals_in(from, to)?;
    let nodes = store.nodes_in(from, to)?;
    let mut silent: Vec<String> = nodes
        .iter()
        .map(|b| b.node.clone())
        .filter(|n| !by_node.contains_key(n))
        .collect();
    silent.dedup();
    let open = open::not_closed(by_node.into_values().flatten().collect(), &intervals);
    intervals.extend(open);
    Ok((allocate(&intervals, &nodes, model, cfg, from, to), silent))
}

// ------------------------------------------------------------------- pull

/// `mvmeter serve` on one node, over HTTP(S).
struct HttpSource {
    base: String,
    opts: PushOptions,
}

impl Source for HttpSource {
    fn label(&self) -> String {
        self.base.clone()
    }

    fn node(&self) -> Result<NodeInfo, BoxError> {
        let body = http::get(&self.opts, &format!("{}/v1/node", self.base))?;
        Ok(serde_json::from_str(&body)?)
    }

    fn page(&self, after: i64, limit: u32) -> Result<IntervalsPage, BoxError> {
        let url = format!("{}/v1/intervals?after={after}&limit={limit}", self.base);
        Ok(serde_json::from_str(&http::get(&self.opts, &url)?)?)
    }
}

fn pull(store_path: &Path, p: &PullArgs) -> anyhow::Result<()> {
    if p.targets.is_empty() && p.targets_file.is_none() && p.targets_dns.is_none() {
        bail!("give at least one --target, --targets-file or --targets-dns");
    }
    // Create the store (and its tables) before the workers open it.
    drop(FleetStore::open(store_path)?);
    let opts = PushOptions {
        endpoint: String::new(),
        headers: vec![],
        ca_cert: p.ca_cert.clone(),
        client_cert: p.client_cert.clone().zip(p.client_key.clone()),
        timeout: Duration::from_secs(p.timeout_secs),
        pq_only: p.require_post_quantum,
    };
    loop {
        let started = std::time::Instant::now();
        let targets = match targets(p) {
            Ok(t) => t,
            Err(e) if p.every > 0 => {
                eprintln!("mvmeter: listing targets: {e:#}");
                vec![]
            }
            Err(e) => return Err(e),
        };
        let mut failed = 0;
        for chunk in targets.chunks(p.parallel.max(1)) {
            let results: Vec<_> = std::thread::scope(|s| {
                let handles: Vec<_> = chunk
                    .iter()
                    .map(|base| {
                        let src = HttpSource {
                            base: base.clone(),
                            opts: opts.clone(),
                        };
                        s.spawn(move || -> Result<_, BoxError> {
                            let mut store = FleetStore::open(store_path)?;
                            pull_once(&mut store, &src, p.page_size, p.max_pages, crate::now_ms())
                        })
                    })
                    .collect();
                handles.into_iter().map(|h| h.join()).collect()
            });
            for (base, r) in chunk.iter().zip(results) {
                match r {
                    Ok(Ok(st)) => {
                        if st.added > 0 || st.behind || st.ledger_changed {
                            eprintln!(
                                "mvmeter: {} ({base}): +{} intervals, cursor {}{}{}",
                                st.node,
                                st.added,
                                st.cursor,
                                if st.behind { ", still behind" } else { "" },
                                if st.ledger_changed {
                                    ", ledger replaced"
                                } else {
                                    ""
                                },
                            );
                        }
                    }
                    Ok(Err(e)) => {
                        failed += 1;
                        eprintln!("mvmeter: {base}: {e}");
                    }
                    Err(_) => {
                        failed += 1;
                        eprintln!("mvmeter: {base}: pull panicked");
                    }
                }
            }
        }
        if p.every == 0 {
            if failed > 0 {
                bail!("{failed} of {} nodes failed", targets.len());
            }
            return Ok(());
        }
        let period = Duration::from_secs(p.every);
        if let Some(rest) = period.checked_sub(started.elapsed()) {
            std::thread::sleep(rest);
        }
    }
}

fn targets(p: &PullArgs) -> anyhow::Result<Vec<String>> {
    let mut out: Vec<String> = p.targets.iter().map(|t| trim_base(t)).collect();
    if let Some(f) = &p.targets_file {
        let text =
            std::fs::read_to_string(f).with_context(|| format!("reading {}", f.display()))?;
        out.extend(
            text.lines()
                .map(|l| l.split('#').next().unwrap_or("").trim())
                .filter(|l| !l.is_empty())
                .map(trim_base),
        );
    }
    if let Some(d) = &p.targets_dns {
        out.extend(resolve_dns(d)?);
    }
    out.sort();
    out.dedup();
    Ok(out)
}

fn trim_base(s: &str) -> String {
    s.trim().trim_end_matches('/').to_string()
}

/// `https://svc:9464` → one `https://<ip>:9464` per address of `svc`.
fn resolve_dns(base: &str) -> anyhow::Result<Vec<String>> {
    use std::net::ToSocketAddrs;
    let (scheme, rest) = base
        .split_once("://")
        .context("--targets-dns needs a scheme, e.g. https://svc:9464")?;
    let authority = rest.split('/').next().unwrap_or(rest);
    let (host, port) = authority
        .rsplit_once(':')
        .context("--targets-dns needs a port")?;
    let mut addrs: Vec<String> = (host, port.parse::<u16>()?)
        .to_socket_addrs()
        .with_context(|| format!("resolving {host}"))?
        .map(|a| format!("{scheme}://{a}"))
        .collect();
    addrs.sort();
    addrs.dedup();
    Ok(addrs)
}

// ----------------------------------------------------------------- output

fn money(v: f64) -> String {
    format!("{v:.4}")
}

/// The agent's default `--rollover`.
const ROLLOVER_MS: u64 = 3_600_000;

fn print_cost(r: &FleetReport, silent: &[String], now_ms: u64) {
    println!(
        "{} to {}, by {}, in {}",
        fmt_time(r.from_ms),
        fmt_time(r.to_ms),
        r.group_by,
        r.currency
    );
    println!(
        "{:<24} {:>9} {:>12} {:>12} {:>12} {:>12} {:>12} {:>12} {:>12}",
        "OWNER",
        "SANDBOXES",
        "COMPUTE+MEM",
        "OVERHEAD",
        "VMM",
        "WARM POOL",
        "IDLE CAP",
        "STORAGE+NET",
        "TOTAL"
    );
    for row in r.rows.iter().chain(std::iter::once(&r.totals)) {
        println!(
            "{:<24} {:>9} {:>12} {:>12} {:>12} {:>12} {:>12} {:>12} {:>12}",
            row.owner,
            if row.owner == "TOTAL" {
                String::new()
            } else {
                row.sandboxes.to_string()
            },
            money(row.compute + row.memory),
            money(row.pod_overhead),
            money(row.vmm_overhead),
            money(row.warm_pool),
            money(row.idle_capacity),
            money(row.storage + row.snapshot + row.egress),
            money(row.total),
        );
    }
    println!(
        "\nnode capacity {} over {} nodes",
        money(r.capacity()),
        r.nodes.len()
    );
    if r.to_ms.saturating_add(ROLLOVER_MS) > now_ms && !silent.is_empty() {
        println!(
            "note: {} did not say what is still running there (mvmeter before 0.4, or no agent \
             checkpoint); up to an hour of it counts as idle capacity",
            silent.join(", ")
        );
    }
    for n in r.nodes.iter().filter(|n| n.idle() < 0.0) {
        println!(
            "warning: {} is overcommitted by {} (more allocated than it has)",
            n.node,
            money(-n.idle())
        );
    }
    if !r.nodes_without_capacity.is_empty() {
        println!(
            "warning: no capacity for {} (never pulled over /v1/node); their idle capacity is missing",
            r.nodes_without_capacity.join(", ")
        );
    }
}

fn print_reconciliation(r: &Reconciliation, report: &FleetReport) {
    println!(
        "{} to {}, tolerance {}%",
        fmt_time(report.from_ms),
        fmt_time(report.to_ms),
        r.tolerance_pct
    );
    println!(
        "{:<28} {:<12} {:>9} {:>12} {:>12} {:>8}",
        "NODE", "STATUS", "UP HOURS", "METERED", "BILLED", "DIFF"
    );
    let pct = |d: Option<f64>| d.map_or("-".into(), |d| format!("{d:+.1}%"));
    for row in &r.rows {
        println!(
            "{:<28} {:<12} {:>9.1} {:>12} {:>12} {:>8}",
            row.node,
            row.status(),
            row.up_hours,
            money(row.metered),
            money(row.billed),
            pct(row.diff_pct())
        );
    }
    println!(
        "{:<28} {:<12} {:>9} {:>12} {:>12} {:>8}",
        "TOTAL",
        if r.passes() { "PASS" } else { "FAIL" },
        "",
        money(r.metered),
        money(r.billed),
        pct(r.diff_pct())
    );
}

// ------------------------------------------------------------------- time

/// `YYYY-MM-DD`, `YYYY-MM-DDTHH:MM[:SS]Z`, or epoch milliseconds. UTC only.
pub fn parse_time(s: &str) -> anyhow::Result<u64> {
    if let Ok(ms) = s.parse::<u64>() {
        return Ok(ms);
    }
    let bad = || anyhow::anyhow!("bad time {s:?}; use 2026-11-01 or 2026-11-01T06:00:00Z");
    let (date, time) = match s.split_once('T') {
        Some((d, t)) => (d, Some(t.strip_suffix('Z').ok_or_else(bad)?)),
        None => (s, None),
    };
    let d: Vec<i64> = date
        .split('-')
        .map(|p| p.parse().map_err(|_| bad()))
        .collect::<Result<_, _>>()?;
    let [y, m, day] = d[..] else {
        return Err(bad());
    };
    if !(1..=12).contains(&m) || !(1..=31).contains(&day) {
        return Err(bad());
    }
    let mut secs = days_from_civil(y, m, day) * 86_400;
    if let Some(t) = time {
        let hms: Vec<i64> = t
            .split(':')
            .map(|p| p.parse().map_err(|_| bad()))
            .collect::<Result<_, _>>()?;
        match hms[..] {
            [h, mi] => secs += h * 3600 + mi * 60,
            [h, mi, se] => secs += h * 3600 + mi * 60 + se,
            _ => return Err(bad()),
        }
    }
    u64::try_from(secs * 1000).map_err(|_| bad())
}

fn fmt_time(ms: u64) -> String {
    let secs = (ms / 1000) as i64;
    let (y, m, d) = civil_from_days(secs.div_euclid(86_400));
    let r = secs.rem_euclid(86_400);
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z",
        r / 3600,
        r % 3600 / 60,
        r % 60
    )
}

// Howard Hinnant's civil calendar algorithms.
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (
        if m <= 2 {
            yoe + era * 400 + 1
        } else {
            yoe + era * 400
        },
        m,
        d,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times_round_trip() {
        assert_eq!(parse_time("1970-01-01").unwrap(), 0);
        assert_eq!(parse_time("2026-11-01").unwrap(), 1_793_491_200_000);
        assert_eq!(parse_time("2026-11-01T06:30Z").unwrap(), 1_793_514_600_000);
        assert_eq!(fmt_time(1_793_514_645_000), "2026-11-01T06:30:45Z");
        assert_eq!(
            parse_time("2024-02-29T23:59:59Z").unwrap() / 1000 % 86_400,
            86_399
        );
        assert!(parse_time("2026-13-01").is_err());
        assert!(parse_time("2026-11-01T06:00").is_err());
        assert_eq!(parse_time("1797778480711").unwrap(), 1_797_778_480_711);
    }

    #[test]
    fn pulls_a_served_ledger_over_http() {
        use mvmeter_core::{Identity, Resources, SandboxState, UsageInterval};
        let dir = tempfile::tempdir().unwrap();
        let node_db = dir.path().join("node.db");
        let mut ledger = mvmeter_store::SqliteLedger::open(&node_db).unwrap();
        for n in 0..5u64 {
            ledger
                .append(&UsageInterval {
                    interval_id: format!("i{n}"),
                    sandbox_id: "vm".into(),
                    node: "node-1".into(),
                    runtime: "firecracker".into(),
                    state: SandboxState::Running,
                    start_ms: n * 1000,
                    end_ms: n * 1000 + 1000,
                    identity: Identity::default(),
                    resources: Resources::default(),
                    flags: vec![],
                    run_start_ms: None,
                })
                .unwrap();
        }
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap().to_string();
        drop(l);
        let (a, db) = (addr.clone(), node_db.clone());
        std::thread::spawn(move || {
            let api = NodeApi::open(&db, "node-1".into(), Some("i-1".into()), None).unwrap();
            http::serve_routes(&a, None, None, |p, q| api.route(p, q))
        });
        std::thread::sleep(Duration::from_millis(150));

        let src = HttpSource {
            base: format!("http://{addr}"),
            opts: PushOptions {
                timeout: Duration::from_secs(5),
                ..Default::default()
            },
        };
        let mut fleet = FleetStore::open(&dir.path().join("fleet.db")).unwrap();
        let st = pull_once(&mut fleet, &src, 2, 10, 1).unwrap();
        assert_eq!(
            (st.node.as_str(), st.pages, st.added, st.cursor),
            ("node-1", 3, 5, 5)
        );
        let st = pull_once(&mut fleet, &src, 2, 10, 2).unwrap();
        assert_eq!(st.added, 0);
        let boots = fleet.nodes_in(0, u64::MAX).unwrap();
        assert_eq!(boots[0].instance_id.as_deref(), Some("i-1"));
        assert!(boots[0].vcpus > 0);
        assert!(http::get(&src.opts, &format!("http://{addr}/v1/intervals?limit=x")).is_err());
    }

    #[test]
    fn dns_targets_keep_scheme_and_port() {
        let t = resolve_dns("http://localhost:9464").unwrap();
        assert!(t
            .iter()
            .any(|a| a == "http://127.0.0.1:9464" || a == "http://[::1]:9464"));
        assert!(resolve_dns("localhost:9464").is_err());
    }
}
