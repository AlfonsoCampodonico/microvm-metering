//! `mvmeter`: price and summarize a ledger of usage intervals.

mod http;
mod tls;

use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet},
    io::BufReader,
    path::{Path, PathBuf},
};

use anyhow::{bail, Context};
use clap::{Parser, Subcommand, ValueEnum};
use mvmeter_core::{CostRecord, PriceModel, Rollup, UsageInterval};
use mvmeter_export::{aggregate, otlp, prometheus, Accumulator, Dimension};
use mvmeter_store::{Follower, Format as LedgerFormat, SqliteLedger};

#[derive(Parser)]
#[command(version, about)]
struct Cli {
    /// Ledger of usage intervals: SQLite (`.db`, `.sqlite`, `.sqlite3`) or
    /// JSON lines (anything else). `-` reads JSON lines from stdin.
    #[arg(
        long,
        global = true,
        default_value = "/var/lib/mvmeter/intervals.jsonl"
    )]
    ledger: PathBuf,

    /// Price model JSON (or a bare rate card). Defaults to illustrative
    /// example prices.
    #[arg(long, global = true)]
    rates: Option<PathBuf>,

    /// Only intervals that ended within this window, e.g. 30m, 24h, 7d.
    #[arg(long, global = true)]
    since: Option<String>,

    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Cost grouped by an identity field.
    Cost {
        #[arg(long, value_enum, default_value_t = By::Session)]
        by: By,
    },
    /// Idle time and the compute spend it cost, grouped by an identity field.
    Idle {
        #[arg(long, value_enum, default_value_t = By::Session)]
        by: By,
    },
    /// One priced line per interval.
    Intervals,
    /// Print metrics once (Prometheus text or OTLP JSON), or push OTLP to a
    /// collector with --endpoint.
    Export {
        #[arg(long, value_enum, default_value_t = Format::Prometheus)]
        format: Format,
        #[command(flatten)]
        dims: Dims,
        /// OTLP/HTTP endpoint to POST to (http or https), e.g.
        /// https://otel-collector:4318/v1/metrics. Implies --format otlp-json.
        #[arg(long, env = "OTEL_EXPORTER_OTLP_METRICS_ENDPOINT")]
        endpoint: Option<String>,
        #[command(flatten)]
        push: PushArgs,
        /// service.name resource attribute for OTLP.
        #[arg(long, default_value = "mvmeter")]
        service_name: String,
    },
    /// Copy a JSON-lines ledger into the SQLite ledger given by --ledger.
    /// Intervals already there are skipped, so it is safe to re-run.
    Import {
        /// JSON-lines file to read. `-` reads stdin.
        from: PathBuf,
    },
    /// Serve Prometheus metrics over HTTP. Each scrape reads only the
    /// intervals added since the last one.
    Serve {
        #[arg(long, default_value = "127.0.0.1:9464")]
        listen: String,
        /// PEM certificate chain; with --tls-key, serves HTTPS. Reloaded
        /// when the file changes.
        #[arg(long, requires = "tls_key")]
        tls_cert: Option<PathBuf>,
        /// PEM private key for --tls-cert.
        #[arg(long, requires = "tls_cert")]
        tls_key: Option<PathBuf>,
        /// PEM CA bundle; when set, scrapers must present a client
        /// certificate signed by it (mutual TLS).
        #[arg(long, requires = "tls_cert")]
        tls_client_ca: Option<PathBuf>,
        /// Refuse scrapers that can't do post-quantum (X25519MLKEM768) key
        /// exchange. Without it, post-quantum is preferred but not required.
        #[arg(long, requires = "tls_cert")]
        require_post_quantum: bool,
        #[command(flatten)]
        dims: Dims,
    },
}

#[derive(clap::Args)]
struct PushArgs {
    /// Request headers for the push, as key=value,key2=value2 (values may be
    /// percent-encoded).
    #[arg(long, env = "OTEL_EXPORTER_OTLP_HEADERS", hide_env_values = true)]
    headers: Option<String>,
    /// PEM bundle of CAs to trust instead of the built-in web roots.
    #[arg(long, env = "OTEL_EXPORTER_OTLP_CERTIFICATE")]
    ca_cert: Option<PathBuf>,
    /// PEM client certificate for mutual TLS (needs --client-key).
    #[arg(
        long,
        env = "OTEL_EXPORTER_OTLP_CLIENT_CERTIFICATE",
        requires = "client_key"
    )]
    client_cert: Option<PathBuf>,
    /// PEM private key for --client-cert.
    #[arg(long, env = "OTEL_EXPORTER_OTLP_CLIENT_KEY", requires = "client_cert")]
    client_key: Option<PathBuf>,
    /// Refuse collectors that can't do post-quantum (X25519MLKEM768) key
    /// exchange. Without it, post-quantum is preferred but not required.
    #[arg(long)]
    require_post_quantum: bool,
    /// Push timeout in seconds.
    #[arg(long, default_value_t = 30)]
    timeout_secs: u64,
}

#[derive(clap::Args)]
struct Dims {
    /// Metric labels, comma-separated: tenant, session, task, sandbox, node,
    /// runtime, state or label:<key>. Session, task and sandbox create one
    /// series per value.
    #[arg(long = "labels", default_value = "tenant,node,state", value_parser = parse_dims)]
    dims: DimList,
}

/// A newtype so clap parses the whole comma-separated list as one value.
#[derive(Clone)]
struct DimList(Vec<Dimension>);

fn parse_dims(s: &str) -> Result<DimList, String> {
    Dimension::parse_list(s).map(DimList)
}

#[derive(Clone, Copy, ValueEnum)]
enum Format {
    Prometheus,
    OtlpJson,
}

#[derive(Clone, Copy, ValueEnum)]
enum By {
    Tenant,
    Session,
    Task,
    Sandbox,
    Node,
}

impl By {
    fn key(self, i: &UsageInterval) -> String {
        let id = &i.identity;
        match self {
            By::Tenant => id.tenant.clone(),
            By::Session => id.session.clone(),
            By::Task => id.task.clone(),
            By::Sandbox => Some(i.sandbox_id.clone()),
            By::Node => Some(i.node.clone()),
        }
        .unwrap_or_else(|| "(unattributed)".into())
    }
}

fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    let model = match &cli.rates {
        Some(p) => load_model(p)?,
        None => PriceModel::default(),
    };
    let window_ms = cli.since.as_deref().map(parse_window_ms).transpose()?;
    let load = || -> anyhow::Result<(Vec<UsageInterval>, Vec<CostRecord>)> {
        let cutoff = window_ms.map_or(0, |w| now_ms().saturating_sub(w));
        let intervals = mvmeter_store::read(&cli.ledger, cutoff)
            .with_context(|| format!("reading ledger {}", cli.ledger.display()))?;
        let costs = model.price_all(&intervals);
        Ok((intervals, costs))
    };

    if let Cmd::Import { from } = &cli.cmd {
        return import(&cli.ledger, from);
    }
    if let Cmd::Serve {
        listen,
        dims,
        tls_cert,
        tls_key,
        tls_client_ca,
        require_post_quantum,
    } = &cli.cmd
    {
        if window_ms.is_some() {
            bail!("--since would make served counters go down as the window slides; drop it");
        }
        if cli.ledger.as_os_str() == "-" {
            bail!("serve needs a ledger file to follow, not stdin");
        }
        let tls = match (tls_cert, tls_key) {
            (Some(cert), Some(key)) => Some(tls::Reloader::new(tls::TlsFiles {
                cert: cert.clone(),
                key: key.clone(),
                client_ca: tls_client_ca.clone(),
                pq_only: *require_post_quantum,
            })?),
            _ => None,
        };
        let follower = Follower::open(&cli.ledger)
            .with_context(|| format!("opening ledger {}", cli.ledger.display()))?;
        // `http::serve` takes an `Fn` and handles one scrape at a time, so
        // the borrow never overlaps.
        let state = RefCell::new((follower, Accumulator::new(&model, &dims.dims.0)));
        return http::serve(listen, tls, || {
            let mut guard = state.borrow_mut();
            let (follower, acc) = &mut *guard;
            let batch = match follower_poll(follower)? {
                Some(b) => b,
                None => {
                    eprintln!("mvmeter: ledger was replaced; recounting from the top");
                    acc.reset();
                    follower_poll(follower)?.unwrap_or_default()
                }
            };
            acc.add(&batch);
            Ok(prometheus::render(acc.snapshot()))
        });
    }
    let (intervals, costs) = load()?;

    match &cli.cmd {
        Cmd::Serve { .. } | Cmd::Import { .. } => unreachable!(),
        Cmd::Export {
            format,
            dims,
            endpoint,
            push,
            service_name,
        } => {
            let snap = aggregate(&intervals, &costs, &dims.dims.0, &model.currency);
            match (format, endpoint) {
                (_, Some(url)) => {
                    let body = otlp::request(&snap, now_ms(), service_name).to_string();
                    let opts = http::PushOptions {
                        endpoint: url.clone(),
                        headers: match &push.headers {
                            Some(h) => http::parse_headers(h)?,
                            None => vec![],
                        },
                        ca_cert: push.ca_cert.clone(),
                        client_cert: push.client_cert.clone().zip(push.client_key.clone()),
                        timeout: std::time::Duration::from_secs(push.timeout_secs),
                        pq_only: push.require_post_quantum,
                    };
                    let code = http::post_json(&opts, &body)?;
                    eprintln!(
                        "mvmeter: pushed {} series to {url} ({code})",
                        snap.points.len()
                    );
                }
                (Format::Prometheus, None) => print!("{}", prometheus::render(&snap)),
                (Format::OtlpJson, None) => {
                    println!("{}", otlp::request(&snap, now_ms(), service_name))
                }
            }
        }
        Cmd::Intervals => {
            println!(
                "{:<24} {:<12} {:<16} {:>8} {:>7} {:>12}",
                "SANDBOX", "STATE", "SESSION", "SECS", "ACTIVE", "COST"
            );
            for (i, c) in intervals.iter().zip(&costs) {
                println!(
                    "{:<24} {:<12} {:<16} {:>8.1} {:>7} {:>12}",
                    i.sandbox_id,
                    format!("{:?}", i.state).to_lowercase(),
                    i.identity.session.as_deref().unwrap_or("-"),
                    i.duration_secs(),
                    pct(i.resources.vcpu_alloc > 0, i.active_ratio()),
                    usd(c.total())
                );
            }
        }
        &Cmd::Cost { by } | &Cmd::Idle { by } => {
            let idle = matches!(cli.cmd, Cmd::Idle { .. });
            let mut groups: BTreeMap<String, (Rollup, BTreeSet<String>)> = BTreeMap::new();
            for (i, c) in intervals.iter().zip(&costs) {
                let g = groups.entry(by.key(i)).or_default();
                g.0.add(i, c);
                g.1.insert(i.sandbox_id.clone());
            }
            let mut rows: Vec<(String, Rollup)> = groups
                .into_iter()
                .map(|(k, (mut r, s))| {
                    r.sandboxes = s.len() as u64;
                    (k, r)
                })
                .collect();
            rows.sort_by(|a, b| b.1.total.total_cmp(&a.1.total));
            let total: f64 = rows.iter().map(|r| r.1.total).sum();
            let idle_total: f64 = rows.iter().map(|r| r.1.idle_compute).sum();
            if idle {
                println!(
                    "{:<24} {:>9} {:>10} {:>7} {:>12} {:>12}",
                    "GROUP", "SANDBOXES", "WALL SECS", "ACTIVE", "IDLE COST", "TOTAL"
                );
                for (k, r) in &rows {
                    println!(
                        "{:<24} {:>9} {:>10.1} {:>6.0}% {:>12} {:>12}",
                        k,
                        r.sandboxes,
                        r.wall_secs,
                        r.active_ratio() * 100.0,
                        usd(r.idle_compute),
                        usd(r.total)
                    );
                }
                println!(
                    "{:<24} {:>9} {:>10} {:>7} {:>12} {:>12}",
                    "TOTAL",
                    "",
                    "",
                    "",
                    usd(idle_total),
                    usd(total)
                );
            } else {
                println!(
                    "{:<24} {:>9} {:>9} {:>10} {:>12}",
                    "GROUP", "SANDBOXES", "INTERVALS", "WALL SECS", "COST"
                );
                for (k, r) in &rows {
                    println!(
                        "{:<24} {:>9} {:>9} {:>10.1} {:>12}",
                        k,
                        r.sandboxes,
                        r.intervals,
                        r.wall_secs,
                        usd(r.total)
                    );
                }
                println!(
                    "{:<24} {:>9} {:>9} {:>10} {:>12}",
                    "TOTAL",
                    "",
                    "",
                    "",
                    usd(total)
                );
            }
        }
    }
    Ok(())
}

fn load_model(path: &PathBuf) -> anyhow::Result<PriceModel> {
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("reading price model {}", path.display()))?;
    let model = PriceModel::from_json(&text)
        .with_context(|| format!("parsing price model {}", path.display()))?;
    let problems = model.validate();
    if !problems.is_empty() {
        bail!("invalid price model: {}", problems.join("; "));
    }
    Ok(model)
}

fn follower_poll(f: &mut Follower) -> anyhow::Result<Option<Vec<UsageInterval>>> {
    f.poll().context("reading new ledger intervals")
}

fn import(ledger: &Path, from: &Path) -> anyhow::Result<()> {
    if LedgerFormat::detect(ledger) != LedgerFormat::Sqlite {
        bail!(
            "--ledger {} is not SQLite; name it *.db to import into it",
            ledger.display()
        );
    }
    let intervals = if from.as_os_str() == "-" {
        mvmeter_store::parse_jsonl(std::io::stdin().lock())?
    } else {
        let f = std::fs::File::open(from).with_context(|| format!("opening {}", from.display()))?;
        mvmeter_store::parse_jsonl(BufReader::new(f))?
    };
    let mut db = SqliteLedger::open(ledger)
        .with_context(|| format!("opening ledger {}", ledger.display()))?;
    let added = db.append_all(&intervals)?;
    eprintln!(
        "mvmeter: imported {added} of {} intervals into {} ({} already there)",
        intervals.len(),
        ledger.display(),
        intervals.len() - added
    );
    Ok(())
}

fn parse_window_ms(s: &str) -> anyhow::Result<u64> {
    let (num, unit) = s.split_at(s.trim_end_matches(char::is_alphabetic).len());
    let n: u64 = num.parse().with_context(|| format!("bad window {s:?}"))?;
    let mult = match unit {
        "s" => 1_000,
        "m" => 60_000,
        "h" => 3_600_000,
        "d" => 86_400_000,
        _ => bail!("bad window unit in {s:?}; use s, m, h or d"),
    };
    Ok(n * mult)
}

/// Active ratio as a percentage, or `-` when allocation is unknown.
fn pct(known: bool, ratio: f64) -> String {
    if known {
        format!("{:.0}%", ratio * 100.0)
    } else {
        "-".into()
    }
}

fn usd(v: f64) -> String {
    format!("${v:.6}")
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}
