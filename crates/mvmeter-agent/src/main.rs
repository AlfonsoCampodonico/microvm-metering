use std::path::PathBuf;

use anyhow::Context;
use clap::Parser;
use mvmeter_agent::{
    firecracker::{CgroupWatcher, DEFAULT_CGROUP_ROOT},
    ledger::Ledger,
    Collector, RuntimeAdapter,
};

/// Meter Firecracker microVMs on this host and append usage intervals to a ledger.
#[derive(Parser)]
#[command(version)]
struct Args {
    /// cgroup v2 directory holding one child cgroup per microVM.
    #[arg(long, default_value = DEFAULT_CGROUP_ROOT)]
    cgroup_root: PathBuf,

    /// Where to append intervals (JSON lines). `-` writes to stdout.
    #[arg(long, default_value = "/var/lib/mvmeter/intervals.jsonl")]
    ledger: PathBuf,

    /// Directory of `<sandbox_id>.json` identity sidecars.
    #[arg(long)]
    identity_dir: Option<PathBuf>,

    /// Node name recorded on each interval. Defaults to the hostname.
    #[arg(long)]
    node: Option<String>,
}

fn main() -> anyhow::Result<()> {
    let args = Args::parse();
    let node = args.node.unwrap_or_else(hostname);
    let mut ledger = if args.ledger.as_os_str() == "-" {
        Ledger::stdout()
    } else {
        Ledger::open(&args.ledger)
            .with_context(|| format!("opening ledger {}", args.ledger.display()))?
    };
    let mut adapter = CgroupWatcher::new(&args.cgroup_root)
        .with_context(|| format!("watching {}", args.cgroup_root.display()))?;
    let mut collector = Collector::new(node, adapter.name());
    if let Some(dir) = args.identity_dir {
        collector = collector.with_identity_dir(dir);
    }
    eprintln!("mvmeter-agent: watching {}", adapter.root().display());

    while let Some(ev) = adapter.next_event()? {
        if let Some(interval) = collector.handle(&ev) {
            ledger.append(&interval)?;
        }
    }
    for interval in collector.flush(mvmeter_agent::now_ms()) {
        ledger.append(&interval)?;
    }
    Ok(())
}

fn hostname() -> String {
    std::fs::read_to_string("/proc/sys/kernel/hostname")
        .map(|s| s.trim().to_string())
        .unwrap_or_else(|_| "unknown".into())
}
