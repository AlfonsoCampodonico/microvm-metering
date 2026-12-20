//! `mvmeter`: price and summarize a ledger of usage intervals.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs::File,
    io::{self, BufRead, BufReader},
    path::PathBuf,
};

use anyhow::{bail, Context};
use clap::{Parser, Subcommand, ValueEnum};
use mvmeter_core::{PriceModel, Rollup, UsageInterval};

#[derive(Parser)]
#[command(version, about)]
struct Cli {
    /// Ledger of usage intervals (JSON lines). `-` reads stdin.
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
    let cutoff = match &cli.since {
        Some(s) => now_ms().saturating_sub(parse_window_ms(s)?),
        None => 0,
    };
    let intervals = read_ledger(&cli.ledger)?
        .into_iter()
        .filter(|i| i.end_ms >= cutoff)
        .collect::<Vec<_>>();
    let costs = model.price_all(&intervals);

    match cli.cmd {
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
        Cmd::Cost { by } | Cmd::Idle { by } => {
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

fn read_ledger(path: &PathBuf) -> anyhow::Result<Vec<UsageInterval>> {
    let reader: Box<dyn BufRead> = if path.as_os_str() == "-" {
        Box::new(io::stdin().lock())
    } else {
        Box::new(BufReader::new(
            File::open(path).with_context(|| format!("opening ledger {}", path.display()))?,
        ))
    };
    let mut out = Vec::new();
    for (n, line) in reader.lines().enumerate() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        match serde_json::from_str(&line) {
            Ok(i) => out.push(i),
            Err(e) => eprintln!("mvmeter: skipping line {}: {e}", n + 1),
        }
    }
    Ok(out)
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
