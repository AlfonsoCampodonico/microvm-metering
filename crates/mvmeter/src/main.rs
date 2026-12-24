//! `mvmeter`: price and summarize a ledger of usage intervals.

mod checkpoint;
mod fleet;
mod http;
mod state;
mod tls;
mod ui;

use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet, HashMap},
    io::BufReader,
    path::{Path, PathBuf},
};

use anyhow::{bail, Context};
use clap::{
    parser::ValueSource, ArgMatches, CommandFactory, FromArgMatches, Parser, Subcommand, ValueEnum,
};
use mvmeter_core::{
    whatif::{self, Policy},
    CostRecord, FirstRun, PriceModel, Rollup, SandboxState, TokenCost, TokenUsage, UsageInterval,
};
use mvmeter_export::{aggregate, cloudevents, genai, otlp, prometheus, Accumulator, Dimension};
use mvmeter_store::{Follower, Format as LedgerFormat, SqliteLedger};

#[derive(Parser)]
#[command(version, about)]
struct Cli {
    /// Ledger of usage intervals: SQLite (`.db`, `.sqlite`, `.sqlite3`) or
    /// JSON lines (anything else). `-` reads JSON lines from stdin.
    #[arg(long, global = true, default_value = "/var/lib/mvmeter/intervals.db")]
    ledger: PathBuf,

    /// Price model JSON (or a bare rate card). Defaults to illustrative
    /// example prices.
    #[arg(long, global = true)]
    rates: Option<PathBuf>,

    /// Only intervals that ended within this window, e.g. 30m, 24h, 7d.
    #[arg(long, global = true)]
    since: Option<String>,

    /// OpenTelemetry trace data (OTLP/JSON, e.g. the Collector's file
    /// exporter output) with GenAI spans. Their token usage is priced with
    /// the model's `tokens` prices and joined to sandbox usage by session.
    /// Repeat for several files; `-` reads stdin. See docs/tokens.md.
    #[arg(long, global = true, value_name = "PATH")]
    spans: Vec<PathBuf>,

    /// Span or resource attributes that hold the session id, in order.
    #[arg(
        long,
        global = true,
        value_delimiter = ',',
        default_value = "mvmeter.session,session.id,gen_ai.conversation.id"
    )]
    session_attrs: Vec<String>,

    /// Span or resource attributes that hold the tenant, in order.
    #[arg(
        long,
        global = true,
        value_delimiter = ',',
        default_value = "mvmeter.tenant,tenant.id"
    )]
    tenant_attrs: Vec<String>,

    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Cost grouped by an identity field. With --spans, model token cost
    /// is joined in by session and shown next to sandbox cost.
    Cost {
        #[arg(long, value_enum, default_value_t = By::Session)]
        by: By,
    },
    /// Model token usage and cost from --spans, by model or identity.
    Tokens {
        #[arg(long, value_enum, default_value_t = TokensBy::Model)]
        by: TokensBy,
    },
    /// Idle time and the compute spend it cost, grouped by an identity field.
    Idle {
        #[arg(long, value_enum, default_value_t = By::Session)]
        by: By,
        /// Estimate what a timeout policy would have saved, e.g. pause=30s
        /// or snapshot=5m. Prints a low and a high estimate; see
        /// docs/what-if.md.
        #[arg(long, value_name = "ACTION=AFTER")]
        what_if: Option<Policy>,
        /// With --what-if: a run whose CPU use stayed under this percentage
        /// of its vCPUs counts as idle throughout (the low estimate).
        #[arg(long, default_value_t = 5.0, value_name = "PCT")]
        idle_below: f64,
    },
    /// One priced line per interval.
    Intervals,
    /// Print metrics once (Prometheus text or OTLP JSON), or push OTLP to a
    /// collector with --endpoint. With --format cloudevents, print one
    /// CloudEvent per interval, or push them with --events-endpoint.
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
        #[command(flatten)]
        events: EventArgs,
    },
    /// Copy a JSON-lines ledger into the SQLite ledger given by --ledger.
    /// Intervals already there are skipped, so it is safe to re-run.
    Import {
        /// JSON-lines file to read. `-` reads stdin.
        from: PathBuf,
    },
    /// Delete old intervals from the SQLite ledger. Only sandboxes whose
    /// intervals all ended before the cutoff are deleted, so prices of the
    /// rest don't change. Make sure they were exported or pulled first.
    Prune {
        /// Age to keep, e.g. 90d.
        #[arg(long, value_name = "WINDOW")]
        older_than: String,
    },
    /// Serve Prometheus metrics over HTTP. Each scrape reads only the
    /// intervals added since the last one. On a loopback address, `/` is a
    /// read-only page with cost per tenant and session; see docs/ui.md.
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
        /// Node name reported on /v1/node; must match the agent's --node.
        /// Defaults to the hostname.
        #[arg(long, env = "NODE_NAME")]
        node: Option<String>,
        /// Cloud instance ID reported on /v1/node, to match bill lines.
        /// Read from the DMI asset tag on AWS Nitro when not given.
        #[arg(long, env = "MVMETER_INSTANCE_ID")]
        instance_id: Option<String>,
        /// Serve /v1/node and /v1/intervals, the fleet aggregator's pull
        /// API (SQLite ledgers only). They return every interval with its
        /// tenant and session, so they are on by default only when --listen
        /// is a loopback address or --tls-client-ca is set.
        #[arg(long, conflicts_with = "no_fleet_api")]
        fleet_api: bool,
        /// The agent's checkpoint, which has the intervals still open; the
        /// pull API reports them too. Match the agent's --checkpoint: a
        /// path, or "none". Default: <ledger>.open.json.
        #[arg(long, value_name = "PATH")]
        checkpoint: Option<PathBuf>,
        /// Never serve the pull API.
        #[arg(long)]
        no_fleet_api: bool,
        /// Serve the cost page on this address, e.g. 127.0.0.1:9465. It
        /// shows every tenant and has no login. Without this flag it is on
        /// --listen, and only when that is a loopback address. A loopback
        /// address of its own is plain HTTP; elsewhere the --tls flags apply.
        #[arg(long, env = "MVMETER_UI_LISTEN", value_name = "ADDR")]
        ui_listen: Option<String>,
        /// Never serve the cost page.
        #[arg(long, conflicts_with = "ui_listen")]
        no_ui: bool,
        /// Keep the running totals in this file, so a restart continues from
        /// them instead of recounting the ledger. Needed for counters to
        /// survive a restart when old intervals are pruned. SQLite ledgers
        /// only.
        #[arg(long, env = "MVMETER_STATE", value_name = "FILE")]
        state: Option<PathBuf>,
        /// With --spans: count a trace's model calls once its root span
        /// arrives, or once no span of it has arrived for this long, e.g.
        /// 2m. The root span often carries the session id.
        #[arg(long, default_value = "2m", value_name = "WINDOW")]
        trace_idle: String,
    },
    /// Fleet aggregator: pull node ledgers, allocate shared cost, reconcile
    /// with the cloud bill. See docs/fleet.md.
    Fleet(fleet::FleetArgs),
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

/// CloudEvents export: one event per interval (see docs/cloudevents.md).
#[derive(clap::Args)]
struct EventArgs {
    /// URL to POST CloudEvents to, e.g. an OpenMeter
    /// https://openmeter.example/api/v1/events. Implies --format cloudevents.
    /// The TLS flags (--ca-cert, --client-cert, --client-key,
    /// --require-post-quantum, --timeout-secs) apply when given as flags; the
    /// OTEL_EXPORTER_OTLP_* variables do not.
    #[arg(long, env = "MVMETER_EVENTS_ENDPOINT")]
    events_endpoint: Option<String>,
    /// Request headers for the CloudEvents push, as key=value,key2=value2
    /// (values may be percent-encoded), e.g. authorization=Bearer%20<token>.
    #[arg(long, env = "MVMETER_EVENTS_HEADERS", hide_env_values = true)]
    events_headers: Option<String>,
    /// Identity field used as the event subject (the billable entity).
    /// Intervals without one get the subject "unattributed".
    #[arg(long, value_enum, default_value_t = By::Tenant)]
    subject: By,
    /// Prefix of the event source; the node name is appended
    /// (mvmeter/<node>). Keep it stable: receivers deduplicate on source
    /// and id.
    #[arg(long, default_value = "mvmeter")]
    source: String,
    /// Send only intervals added since the last run, keeping the cursor in
    /// this file (written after every accepted batch). Needs a SQLite
    /// ledger. Implies --format cloudevents.
    #[arg(long, env = "MVMETER_EVENTS_CHECKPOINT")]
    events_checkpoint: Option<PathBuf>,
    /// Events per POST, sent as application/cloudevents-batch+json. 1 sends
    /// each event alone as application/cloudevents+json.
    #[arg(long, default_value_t = 100, value_parser = clap::value_parser!(u64).range(1..))]
    batch_size: u64,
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
    /// One CloudEvent (JSON structured mode) per interval, one per line.
    Cloudevents,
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
        self.value(i).unwrap_or_else(|| "(unattributed)".into())
    }

    fn value(self, i: &UsageInterval) -> Option<String> {
        let id = &i.identity;
        match self {
            By::Tenant => id.tenant.clone(),
            By::Session => id.session.clone(),
            By::Task => id.task.clone(),
            By::Sandbox => Some(i.sandbox_id.clone()),
            By::Node => Some(i.node.clone()),
        }
    }
}

#[derive(Clone, Copy, ValueEnum)]
enum TokensBy {
    Model,
    Tenant,
    Session,
    Task,
}

fn main() -> anyhow::Result<()> {
    let matches = Cli::command().get_matches();
    let cli = Cli::from_arg_matches(&matches)?;
    let model = match &cli.rates {
        Some(p) => load_model(p)?,
        None => PriceModel::default(),
    };
    let window_ms = cli.since.as_deref().map(parse_window_ms).transpose()?;
    let load = || -> anyhow::Result<(Vec<UsageInterval>, Vec<CostRecord>)> {
        let cutoff = window_ms.map_or(0, |w| now_ms().saturating_sub(w));
        let (intervals, first) = mvmeter_store::read_priced(&cli.ledger, cutoff)
            .with_context(|| format!("reading ledger {}", cli.ledger.display()))?;
        let costs = model.price_with(&intervals, &first);
        warn_unknown_alloc(&intervals);
        Ok((intervals, costs))
    };

    if !cli.spans.is_empty()
        && !matches!(
            cli.cmd,
            Cmd::Cost { .. } | Cmd::Tokens { .. } | Cmd::Export { .. } | Cmd::Serve { .. }
        )
    {
        bail!("--spans works with cost, tokens, export and serve");
    }
    let keys = genai::Keys {
        tenant: cli.tenant_attrs.clone(),
        session: cli.session_attrs.clone(),
        ..Default::default()
    };
    if let Cmd::Import { from } = &cli.cmd {
        return import(&cli.ledger, from);
    }
    if let Cmd::Prune { older_than } = &cli.cmd {
        return prune(&cli.ledger, parse_window_ms(older_than)?);
    }
    if let Cmd::Serve {
        listen,
        dims,
        tls_cert,
        tls_key,
        tls_client_ca,
        require_post_quantum,
        node,
        instance_id,
        fleet_api,
        no_fleet_api,
        checkpoint,
        ui_listen,
        no_ui,
        state: state_file,
        trace_idle,
    } = &cli.cmd
    {
        if window_ms.is_some() {
            bail!("--since would make served counters go down as the window slides; drop it");
        }
        if cli.ledger.as_os_str() == "-" {
            bail!("serve needs a ledger file to follow, not stdin");
        }
        let load_tls = || match (tls_cert, tls_key) {
            (Some(cert), Some(key)) => tls::Reloader::new(tls::TlsFiles {
                cert: cert.clone(),
                key: key.clone(),
                client_ca: tls_client_ca.clone(),
                pq_only: *require_post_quantum,
            })
            .map(Some),
            _ => Ok(None),
        };
        let tls = load_tls()?;
        let follower = Follower::open(&cli.ledger)
            .with_context(|| format!("opening ledger {}", cli.ledger.display()))?;
        let sqlite = LedgerFormat::detect(&cli.ledger) == LedgerFormat::Sqlite;
        let mut acc = Accumulator::new(&model, &dims.dims.0);
        if cli.spans.is_empty() {
            acc = acc.without_tokens();
        }
        let mut totals = Totals {
            follower,
            acc,
            file: None,
        };
        if let Some(path) = state_file {
            if !sqlite {
                bail!("--state needs a SQLite ledger (*.db)");
            }
            let mut f = state::StateFile::new(path, &model, &dims.dims.0);
            f.load(&mut totals.follower, &mut totals.acc)?;
            totals.file = Some(f);
        }
        // Routes run one at a time, so the borrow never overlaps.
        let totals = RefCell::new(totals);
        if cli.spans.iter().any(|p| p.as_os_str() == "-") {
            bail!("serve follows span files; stdin can't be followed");
        }
        let idle = std::time::Duration::from_millis(parse_window_ms(trace_idle)?);
        let spans = RefCell::new(genai::Follower::new(&cli.spans, keys.clone(), idle));
        if *fleet_api && !sqlite {
            bail!("--fleet-api needs a SQLite ledger (*.db)");
        }
        let private = tls_client_ca.is_some() || is_loopback(listen);
        if sqlite && !private && !fleet_api && !no_fleet_api {
            eprintln!(
                "mvmeter: not serving /v1/node and /v1/intervals on {listen}; \
                 pass --fleet-api, or --tls-client-ca, for the fleet aggregator"
            );
        }
        let api = if sqlite && !no_fleet_api && (*fleet_api || private) {
            Some(fleet::NodeApi::open(
                &cli.ledger,
                node.clone().unwrap_or_else(hostname),
                instance_id.clone(),
                match checkpoint {
                    Some(p) if p.as_os_str() == "none" => None,
                    Some(p) => Some(p.clone()),
                    None => Some(mvmeter_fleet::open::default_checkpoint(&cli.ledger)),
                },
            )?)
        } else {
            None
        };
        let metrics = || -> anyhow::Result<String> {
            let mut t = totals.borrow_mut();
            t.catch_up()?;
            if !cli.spans.is_empty() {
                let calls = spans.borrow_mut().poll(std::time::Instant::now());
                t.acc.add_tokens(&calls);
            }
            Ok(prometheus::render(t.acc.snapshot()))
        };
        let page = |addr: &str| {
            ui::Ui {
                ledger: cli.ledger.clone(),
                model: model.clone(),
                example_prices: cli.rates.is_none(),
                has_spans: !cli.spans.is_empty(),
                local_only: is_loopback(addr),
            }
            .into_direct()
        };
        let direct = match ui_listen {
            Some(addr) => {
                let local = is_loopback(addr);
                if !local && tls_client_ca.is_none() {
                    eprintln!(
                        "mvmeter: the cost page on {addr} shows every tenant to anyone who can \
                         reach it; --tls-client-ca or a loopback address limits that"
                    );
                }
                if same_addr(addr, listen) {
                    Some(page(addr))
                } else {
                    let tls = if local { None } else { load_tls()? };
                    http::serve_direct(addr, tls, page(addr))?;
                    None
                }
            }
            None => (!no_ui && is_loopback(listen)).then(|| page(listen)),
        };
        return http::serve_routes(listen, tls, direct, |path, query| match path {
            "/metrics" => Some(metrics().map(http::Reply::metrics)),
            _ => api.as_ref()?.route(path, query),
        });
    }
    if let Cmd::Fleet(args) = &cli.cmd {
        return fleet::run(args, &model, cli.rates.as_deref(), window_ms);
    }
    if let Cmd::Export {
        push,
        events:
            events @ EventArgs {
                events_checkpoint: Some(path),
                ..
            },
        ..
    } = &cli.cmd
    {
        let sub = matches
            .subcommand_matches("export")
            .expect("export matches");
        let cutoff = window_ms.map_or(0, |w| now_ms().saturating_sub(w));
        export_events_since_checkpoint(&cli.ledger, &model, cutoff, events, push, sub, path)?;
        if !cli.spans.is_empty() {
            // Token events have no checkpoint: all of them go each run, and
            // receivers deduplicate on source and id. Bound it with --since.
            let (usage, tcosts) = load_tokens(&cli.spans, &keys, cutoff, &[], &model)?;
            let target = events_target(events, push, sub)?;
            send_token_events(&usage, &tcosts, &model.currency, events, &target)?;
        }
        return Ok(());
    }
    // `tokens` only borrows tenant and task from the ledger, so it runs
    // without one.
    let (intervals, costs) = if matches!(cli.cmd, Cmd::Tokens { .. })
        && cli.ledger.as_os_str() != "-"
        && !cli.ledger.exists()
    {
        (vec![], vec![])
    } else {
        load()?
    };
    let tokens = if cli.spans.is_empty() {
        None
    } else {
        let cutoff = window_ms.map_or(0, |w| now_ms().saturating_sub(w));
        Some(load_tokens(&cli.spans, &keys, cutoff, &intervals, &model)?)
    };
    if let Cmd::Tokens { by } = &cli.cmd {
        let Some((usage, tcosts)) = &tokens else {
            bail!("tokens needs --spans");
        };
        print_tokens(*by, usage, tcosts);
        return Ok(());
    }
    if let (Cmd::Cost { by }, Some((usage, tcosts))) = (&cli.cmd, &tokens) {
        return print_cost_with_tokens(*by, &intervals, &costs, usage, tcosts);
    }

    match &cli.cmd {
        Cmd::Serve { .. }
        | Cmd::Import { .. }
        | Cmd::Prune { .. }
        | Cmd::Fleet(_)
        | Cmd::Tokens { .. } => {
            unreachable!()
        }
        Cmd::Export {
            format,
            dims,
            endpoint,
            push,
            service_name,
            events,
        } => {
            if events.events_endpoint.is_some() || matches!(format, Format::Cloudevents) {
                let sub = matches
                    .subcommand_matches("export")
                    .expect("export matches");
                export_events(&intervals, &costs, &model.currency, events, push, sub)?;
                if let Some((usage, tcosts)) = &tokens {
                    let target = events_target(events, push, sub)?;
                    send_token_events(usage, tcosts, &model.currency, events, &target)?;
                }
                return Ok(());
            }
            let mut snap = aggregate(&intervals, &costs, &dims.dims.0, &model.currency);
            if let Some((usage, tcosts)) = &tokens {
                snap.add_tokens(usage, tcosts, &dims.dims.0);
            }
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
                (Format::Cloudevents, None) => unreachable!(),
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
        &Cmd::Idle {
            by,
            what_if: Some(mut policy),
            idle_below,
        } => {
            if !(0.0..=100.0).contains(&idle_below) {
                bail!("--idle-below is a percentage, 0 to 100");
            }
            policy.idle_below = idle_below / 100.0;
            print_what_if(by, &intervals, &costs, &policy, &model);
        }
        &Cmd::Cost { by } | &Cmd::Idle { by, .. } => {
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

/// `idle --what-if`: today's idle cost next to what the policy would have
/// saved, low and high (see `mvmeter_core::whatif`).
fn print_what_if(
    by: By,
    intervals: &[UsageInterval],
    costs: &[CostRecord],
    policy: &Policy,
    model: &PriceModel,
) {
    #[derive(Default)]
    struct Row {
        rollup: Rollup,
        sandboxes: BTreeSet<String>,
        acted: (u64, u64),
        saved: (f64, f64),
    }
    let mut groups: BTreeMap<String, Row> = BTreeMap::new();
    for (i, c) in intervals.iter().zip(costs) {
        let g = groups.entry(by.key(i)).or_default();
        g.rollup.add(i, c);
        g.sandboxes.insert(i.sandbox_id.clone());
    }
    let (mut runs, mut measured) = (0usize, 0usize);
    for e in whatif::estimate_priced(intervals, costs, policy, model) {
        runs += 1;
        measured += e.exact as usize;
        let g = groups.entry(by.key(&intervals[e.first])).or_default();
        g.acted.0 += (e.saved_secs.0 > 0.0) as u64;
        g.acted.1 += (e.saved_secs.1 > 0.0) as u64;
        g.saved.0 += e.saved.0;
        g.saved.1 += e.saved.1;
    }
    let mut rows: Vec<(String, Row)> = groups.into_iter().collect();
    rows.sort_by(|a, b| b.1.saved.1.total_cmp(&a.1.saved.1));
    let verb = match policy.action {
        whatif::Action::Pause => "PAUSES",
        whatif::Action::Snapshot => "SNAPSHOTS",
    };
    println!(
        "{:<24} {:>9} {:>7} {:>12} {:>12} {:>14} {:>14} {:>12}",
        "GROUP", "SANDBOXES", "ACTIVE", "IDLE COST", verb, "SAVED LOW", "SAVED HIGH", "TOTAL"
    );
    let (mut idle, mut low, mut high, mut total) = (0.0, 0.0, 0.0, 0.0);
    for (k, r) in &rows {
        println!(
            "{:<24} {:>9} {:>6.0}% {:>12} {:>12} {:>14} {:>14} {:>12}",
            k,
            r.sandboxes.len(),
            r.rollup.active_ratio() * 100.0,
            usd(r.rollup.idle_compute),
            format!("{}-{}", r.acted.0, r.acted.1),
            usd(r.saved.0),
            usd(r.saved.1),
            usd(r.rollup.total)
        );
        idle += r.rollup.idle_compute;
        low += r.saved.0;
        high += r.saved.1;
        total += r.rollup.total;
    }
    println!(
        "{:<24} {:>9} {:>7} {:>12} {:>12} {:>14} {:>14} {:>12}",
        "TOTAL",
        "",
        "",
        usd(idle),
        "",
        usd(low),
        usd(high),
        usd(total)
    );
    let pct = |v: f64| if total > 0.0 { v / total * 100.0 } else { 0.0 };
    let doing = match policy.action {
        whatif::Action::Pause => "Pausing",
        whatif::Action::Snapshot => "Snapshotting",
    };
    println!();
    if runs > 0 && measured == runs {
        println!(
            "{doing} after {}s idle would have saved {} ({:.1}% of total).",
            policy.after_secs,
            usd(high),
            pct(high)
        );
        println!("Measured from the agent's idle samples ({runs} runs).");
        return;
    }
    println!(
        "{doing} after {}s idle would have saved {} to {} ({:.1}% to {:.1}% of total).",
        policy.after_secs,
        usd(low),
        usd(high),
        pct(low),
        pct(high)
    );
    if measured > 0 {
        println!(
            "{measured} of {runs} runs measured from the agent's idle samples; the rest are estimated:"
        );
    }
    println!(
        "Low: only runs under {}% CPU count as idle. High: each run's idle time came in one stretch.",
        policy.idle_below * 100.0
    );
}

/// Print CloudEvents as JSON lines, or push them in batches.
fn export_events(
    intervals: &[UsageInterval],
    costs: &[CostRecord],
    currency: &str,
    args: &EventArgs,
    push: &PushArgs,
    m: &ArgMatches,
) -> anyhow::Result<()> {
    let target = events_target(args, push, m)?;
    let subject = |i: &UsageInterval| args.subject.value(i);
    let opts = cloudevents::Options {
        source: &args.source,
        currency,
        subject: &subject,
    };
    let events = cloudevents::events(intervals, costs, &opts);
    let mut sent = 0;
    for chunk in events.chunks(args.batch_size as usize) {
        if !deliver(&target, chunk, sent, events.len())? {
            return Ok(());
        }
        sent += chunk.len();
    }
    if let Some(o) = &target {
        eprintln!("mvmeter: pushed {sent} events to {}", o.endpoint);
    }
    Ok(())
}

/// Print or push one CloudEvent per model call.
fn send_token_events(
    usage: &[TokenUsage],
    costs: &[TokenCost],
    currency: &str,
    args: &EventArgs,
    target: &Option<http::PushOptions>,
) -> anyhow::Result<()> {
    let events: Vec<serde_json::Value> = usage
        .iter()
        .zip(costs)
        .map(|(u, c)| {
            let subject = match args.subject {
                By::Tenant => u.identity.tenant.clone(),
                By::Session => u.identity.session.clone(),
                By::Task => u.identity.task.clone(),
                By::Sandbox | By::Node => None,
            };
            cloudevents::token_event(u, c, &args.source, currency, subject)
        })
        .collect();
    let mut sent = 0;
    for chunk in events.chunks(args.batch_size as usize) {
        if !deliver(target, chunk, sent, events.len())? {
            return Ok(());
        }
        sent += chunk.len();
    }
    if let Some(o) = target {
        eprintln!("mvmeter: pushed {sent} token events to {}", o.endpoint);
    }
    Ok(())
}

/// `--events-checkpoint`: send only intervals added to the SQLite ledger
/// since the last successful run, saving the cursor after every batch.
fn export_events_since_checkpoint(
    ledger: &Path,
    model: &PriceModel,
    cutoff_ms: u64,
    args: &EventArgs,
    push: &PushArgs,
    m: &ArgMatches,
    path: &Path,
) -> anyhow::Result<()> {
    if LedgerFormat::detect(ledger) != LedgerFormat::Sqlite {
        bail!("--events-checkpoint needs a SQLite ledger (*.db); see `mvmeter import`");
    }
    let target = events_target(args, push, m)?;
    let db = SqliteLedger::open_existing(ledger)
        .with_context(|| format!("opening ledger {}", ledger.display()))?;
    let ledger_id = db.ledger_id()?;
    let mut seq = match checkpoint::load(path)? {
        Some(c) if c.ledger_id == ledger_id => c.seq,
        Some(_) => {
            eprintln!(
                "mvmeter: {} belongs to another ledger; sending from the start",
                path.display()
            );
            0
        }
        None => 0,
    };
    let subject = |i: &UsageInterval| args.subject.value(i);
    let opts = cloudevents::Options {
        source: &args.source,
        currency: &model.currency,
        subject: &subject,
    };
    // Price as a full read would: minimum_secs goes to each sandbox's first
    // stretch in the whole ledger, which may have been sent long ago.
    let mut firsts: HashMap<String, Option<FirstRun>> = HashMap::new();
    let limit = u32::try_from(args.batch_size).unwrap_or(u32::MAX);
    let mut sent = 0;
    loop {
        let page = db.read_page(seq, limit)?;
        if page.intervals.is_empty() {
            break;
        }
        let mut events = Vec::with_capacity(page.intervals.len());
        for i in page.intervals.iter().filter(|i| i.end_ms >= cutoff_ms) {
            if !firsts.contains_key(&i.sandbox_id) {
                firsts.insert(i.sandbox_id.clone(), db.first_run(&i.sandbox_id)?);
            }
            let first = firsts[&i.sandbox_id].as_ref();
            let cost = model.price(i, first.is_some_and(|f| f.covers(i)));
            events.push(cloudevents::event(i, &cost, &opts));
        }
        if !events.is_empty() && !deliver(&target, &events, sent, sent + events.len())? {
            return Ok(());
        }
        sent += events.len();
        seq = page.next;
        checkpoint::save(
            path,
            &checkpoint::Checkpoint {
                ledger_id: ledger_id.clone(),
                seq,
            },
        )?;
        if page.next >= page.max {
            break;
        }
    }
    match &target {
        Some(o) => eprintln!("mvmeter: pushed {sent} new events to {}", o.endpoint),
        None => eprintln!("mvmeter: printed {sent} new events"),
    }
    Ok(())
}

/// Where events go: `Some` to push, `None` to print.
fn events_target(
    args: &EventArgs,
    push: &PushArgs,
    m: &ArgMatches,
) -> anyhow::Result<Option<http::PushOptions>> {
    if m.value_source("endpoint") == Some(ValueSource::CommandLine) {
        bail!("--endpoint pushes OTLP metrics; use --events-endpoint for CloudEvents");
    }
    let Some(url) = &args.events_endpoint else {
        return Ok(None);
    };
    // Credentials meant for the OTLP collector must not reach another
    // host, so the shared TLS options count only when given as flags.
    let flag = |id: &str| m.value_source(id) == Some(ValueSource::CommandLine);
    Ok(Some(http::PushOptions {
        endpoint: url.clone(),
        headers: match &args.events_headers {
            Some(h) => http::parse_headers(h)?,
            None => vec![],
        },
        ca_cert: push.ca_cert.clone().filter(|_| flag("ca_cert")),
        client_cert: push
            .client_cert
            .clone()
            .zip(push.client_key.clone())
            .filter(|_| flag("client_cert") && flag("client_key")),
        timeout: std::time::Duration::from_secs(push.timeout_secs),
        pq_only: push.require_post_quantum,
    }))
}

/// Push one batch, or print it as JSON lines. `Ok(false)` means stdout was
/// closed (e.g. piped into `head`): stop quietly, without moving on.
/// `sent` and `total` are only for the error message.
fn deliver(
    target: &Option<http::PushOptions>,
    batch: &[serde_json::Value],
    sent: usize,
    total: usize,
) -> anyhow::Result<bool> {
    let Some(opts) = target else {
        use std::io::Write;
        let mut out = std::io::BufWriter::new(std::io::stdout().lock());
        let written = batch
            .iter()
            .try_for_each(|e| writeln!(out, "{e}"))
            .and_then(|()| out.flush());
        return match written {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => Ok(false),
            Err(e) => Err(e.into()),
        };
    };
    let result = if batch.len() == 1 {
        http::post(opts, cloudevents::CONTENT_TYPE, &batch[0].to_string())
    } else {
        let body = serde_json::Value::Array(batch.to_vec()).to_string();
        http::post(opts, cloudevents::BATCH_CONTENT_TYPE, &body)
    };
    result.with_context(|| {
        format!(
            "pushed {sent} of {total} events before this failed; re-running is safe, \
             receivers deduplicate on source and id"
        )
    })?;
    Ok(true)
}

/// Read token usage from span files, fill in identity from the sandbox
/// intervals of the same session, and price it.
fn load_tokens(
    paths: &[PathBuf],
    keys: &genai::Keys,
    cutoff_ms: u64,
    intervals: &[UsageInterval],
    model: &PriceModel,
) -> anyhow::Result<(Vec<TokenUsage>, Vec<TokenCost>)> {
    let mut usage = vec![];
    let mut seen = BTreeSet::new();
    for p in paths {
        let text = if p.as_os_str() == "-" {
            std::io::read_to_string(std::io::stdin().lock())?
        } else {
            std::fs::read_to_string(p).with_context(|| format!("reading spans {}", p.display()))?
        };
        let (us, st) = genai::read(&text, keys, cutoff_ms)
            .map_err(|e| anyhow::anyhow!("parsing spans {}: {e}", p.display()))?;
        eprintln!(
            "mvmeter: {}: {} spans, {} model calls ({} without a session, {} parent totals skipped)",
            p.display(),
            st.spans,
            st.calls,
            st.no_session,
            st.rolled_up
        );
        usage.extend(us.into_iter().filter(|u| seen.insert(u.id.clone())));
    }
    let mut sessions = genai::SessionIndex::default();
    sessions.add(intervals);
    genai::join_identity(&mut usage, &sessions);
    let costs: Vec<TokenCost> = usage.iter().map(|u| model.price_tokens(u)).collect();
    let unpriced: BTreeSet<&str> = usage
        .iter()
        .zip(&costs)
        .filter(|(_, c)| !c.priced)
        .map(|(u, _)| u.model.as_deref().unwrap_or("(no model)"))
        .collect();
    if !unpriced.is_empty() {
        eprintln!(
            "mvmeter: no token price for {}; counted at $0 (add them to \"tokens\" in --rates)",
            unpriced.into_iter().collect::<Vec<_>>().join(", ")
        );
    }
    Ok((usage, costs))
}

fn token_key(by: TokensBy, u: &TokenUsage) -> String {
    match by {
        TokensBy::Model => u.model.clone(),
        TokensBy::Tenant => u.identity.tenant.clone(),
        TokensBy::Session => u.identity.session.clone(),
        TokensBy::Task => u.identity.task.clone(),
    }
    .unwrap_or_else(|| "(unattributed)".into())
}

#[derive(Default)]
struct TokenRow {
    calls: u64,
    input: u64,
    cached: u64,
    output: u64,
    cost: f64,
}

impl TokenRow {
    fn add(&mut self, u: &TokenUsage, c: &TokenCost) {
        self.calls += 1;
        self.input += u.input_tokens;
        self.cached += u.cache_read_tokens;
        self.output += u.output_tokens;
        self.cost += c.total();
    }
}

fn print_tokens(by: TokensBy, usage: &[TokenUsage], costs: &[TokenCost]) {
    let mut groups: BTreeMap<String, TokenRow> = BTreeMap::new();
    let mut all = TokenRow::default();
    for (u, c) in usage.iter().zip(costs) {
        groups.entry(token_key(by, u)).or_default().add(u, c);
        all.add(u, c);
    }
    let mut rows: Vec<_> = groups.into_iter().collect();
    rows.sort_by(|a, b| b.1.cost.total_cmp(&a.1.cost));
    println!(
        "{:<28} {:>7} {:>12} {:>12} {:>12} {:>12}",
        "GROUP", "CALLS", "INPUT", "CACHE READ", "OUTPUT", "COST"
    );
    for (k, r) in rows
        .iter()
        .chain(std::iter::once(&("TOTAL".to_string(), all)))
    {
        println!(
            "{:<28} {:>7} {:>12} {:>12} {:>12} {:>12}",
            k,
            r.calls,
            r.input,
            r.cached,
            r.output,
            usd(r.cost)
        );
    }
}

/// `cost --spans`: sandbox cost and model token cost side by side.
fn print_cost_with_tokens(
    by: By,
    intervals: &[UsageInterval],
    costs: &[CostRecord],
    usage: &[TokenUsage],
    tcosts: &[TokenCost],
) -> anyhow::Result<()> {
    let tby = match by {
        By::Tenant => TokensBy::Tenant,
        By::Session => TokensBy::Session,
        By::Task => TokensBy::Task,
        By::Sandbox | By::Node => {
            bail!("token cost joins by session, so --spans works with --by session, tenant or task")
        }
    };
    #[derive(Default)]
    struct Row {
        sandboxes: BTreeSet<String>,
        rollup: Rollup,
        tokens: TokenRow,
    }
    let mut groups: BTreeMap<String, Row> = BTreeMap::new();
    for (i, c) in intervals.iter().zip(costs) {
        let g = groups.entry(by.key(i)).or_default();
        g.rollup.add(i, c);
        g.sandboxes.insert(i.sandbox_id.clone());
    }
    for (u, c) in usage.iter().zip(tcosts) {
        groups
            .entry(token_key(tby, u))
            .or_default()
            .tokens
            .add(u, c);
    }
    let total = |r: &Row| r.rollup.total + r.tokens.cost;
    let mut rows: Vec<_> = groups.into_iter().collect();
    rows.sort_by(|a, b| total(&b.1).total_cmp(&total(&a.1)));
    println!(
        "{:<24} {:>9} {:>10} {:>12} {:>7} {:>11} {:>12} {:>12}",
        "GROUP", "SANDBOXES", "WALL SECS", "SANDBOX", "CALLS", "TOKENS", "TOKEN COST", "TOTAL"
    );
    let (mut sb, mut tk) = (0.0, 0.0);
    for (k, r) in &rows {
        println!(
            "{:<24} {:>9} {:>10.1} {:>12} {:>7} {:>11} {:>12} {:>12}",
            k,
            r.sandboxes.len(),
            r.rollup.wall_secs,
            usd(r.rollup.total),
            r.tokens.calls,
            r.tokens.input + r.tokens.output,
            usd(r.tokens.cost),
            usd(total(r))
        );
        sb += r.rollup.total;
        tk += r.tokens.cost;
    }
    println!(
        "{:<24} {:>9} {:>10} {:>12} {:>7} {:>11} {:>12} {:>12}",
        "TOTAL",
        "",
        "",
        usd(sb),
        "",
        "",
        usd(tk),
        usd(sb + tk)
    );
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

/// What `serve` keeps between scrapes.
struct Totals<'a> {
    follower: Follower,
    acc: Accumulator<'a>,
    file: Option<state::StateFile>,
}

impl Totals<'_> {
    /// Add every interval written since the last call.
    fn catch_up(&mut self) -> anyhow::Result<()> {
        loop {
            match self
                .follower
                .poll()
                .context("reading new ledger intervals")?
            {
                Some(batch) if batch.is_empty() => break,
                Some(batch) => self.acc.add(&batch),
                None => {
                    eprintln!("mvmeter: ledger was replaced; recounting from the top");
                    self.acc.reset();
                }
            }
        }
        if let Some(f) = &mut self.file {
            f.save_if_due(&self.follower, &self.acc);
        }
        Ok(())
    }
}

/// Whether every address `listen` stands for is only reachable locally.
fn is_loopback(listen: &str) -> bool {
    use std::net::ToSocketAddrs;
    listen
        .to_socket_addrs()
        .is_ok_and(|a| a.map(|a| a.ip()).all(|ip| ip.is_loopback()))
}

fn same_addr(a: &str, b: &str) -> bool {
    use std::net::ToSocketAddrs;
    let resolve = |s: &str| s.to_socket_addrs().map(|a| a.collect::<BTreeSet<_>>());
    a == b || matches!((resolve(a), resolve(b)), (Ok(a), Ok(b)) if a == b)
}

/// Whether the interval's vCPU or memory size is missing where it is priced.
fn alloc_unknown(i: &UsageInterval) -> bool {
    let r = &i.resources;
    match i.state {
        SandboxState::Running => r.vcpu_alloc == 0 || r.mem_alloc_bytes == 0,
        SandboxState::Paused => r.mem_alloc_bytes == 0,
        SandboxState::Snapshotted => false,
    }
}

/// An interval without an allocation costs $0, which looks like free usage.
fn warn_unknown_alloc(intervals: &[UsageInterval]) {
    let mut sandboxes = BTreeSet::new();
    let mut n = 0;
    for i in intervals {
        if alloc_unknown(i) {
            n += 1;
            sandboxes.insert(i.sandbox_id.as_str());
        }
    }
    if n > 0 {
        eprintln!(
            "mvmeter: {n} intervals of {} sandboxes have no vCPU or memory size, so that part \
             of their cost is $0; see \"alloc_unknown\" in docs/architecture.md",
            sandboxes.len()
        );
    }
}

fn prune(ledger: &Path, keep_ms: u64) -> anyhow::Result<()> {
    if LedgerFormat::detect(ledger) != LedgerFormat::Sqlite {
        bail!("prune needs a SQLite ledger (*.db)");
    }
    let mut db = SqliteLedger::open_existing(ledger)
        .with_context(|| format!("opening ledger {}", ledger.display()))?;
    let cutoff = now_ms().saturating_sub(keep_ms);
    let (mut sandboxes, mut rows) = (0, 0);
    loop {
        // Small transactions, so the agent can write in between.
        let (s, r) = db.prune(cutoff, 500)?;
        if s == 0 {
            break;
        }
        sandboxes += s;
        rows += r;
    }
    eprintln!("mvmeter: deleted {rows} intervals of {sandboxes} sandboxes");
    Ok(())
}

fn import(ledger: &Path, from: &Path) -> anyhow::Result<()> {
    if LedgerFormat::detect(ledger) != LedgerFormat::Sqlite {
        bail!(
            "--ledger {} is not SQLite; name it *.db to import into it",
            ledger.display()
        );
    }
    let (intervals, skipped) = if from.as_os_str() == "-" {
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
    if skipped > 0 {
        bail!("{skipped} lines of {} were not imported", from.display());
    }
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
    n.checked_mul(mult)
        .with_context(|| format!("window {s:?} is too long"))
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

fn hostname() -> String {
    std::fs::read_to_string("/proc/sys/kernel/hostname")
        .map(|s| s.trim().to_string())
        .unwrap_or_else(|_| "unknown".into())
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}
