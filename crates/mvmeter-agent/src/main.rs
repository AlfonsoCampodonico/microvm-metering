use std::{
    collections::HashMap,
    path::PathBuf,
    sync::mpsc,
    time::{Duration, Instant},
};

const TAP_SEARCH_EVERY: Duration = Duration::from_secs(1);
/// How long after start to wait for the adapters' startup scans before
/// settling sandboxes carried from the last run that none of them reported.
const SETTLE_AFTER: Duration = Duration::from_secs(2);
/// How often to measure snapshots on disk and notice deleted ones.
const SNAPSHOT_CHECK_EVERY: Duration = Duration::from_secs(30);
/// The same while a big snapshot is being measured in the background.
const SNAPSHOT_RESULT_EVERY: Duration = Duration::from_secs(1);
/// How soon after a change the checkpoint is rewritten: what a crash can
/// lose of it.
const CHECKPOINT_AFTER: Duration = Duration::from_secs(2);
/// The same while many intervals wait for the ledger, since each write
/// then holds them all.
const CHECKPOINT_AFTER_BACKLOG: Duration = Duration::from_secs(30);
/// How often to read every open sandbox's counters for the checkpoint, and
/// to look for intervals to roll over.
const HEARTBEAT_EVERY: Duration = Duration::from_secs(60);
/// How often `--retain` deletes old intervals.
const PRUNE_EVERY: Duration = Duration::from_secs(3600);

use anyhow::{bail, Context};
use clap::{Parser, Subcommand, ValueEnum};
use mvmeter_agent::{
    adapter::{self, Feed},
    checkpoint::{self, Checkpoint},
    cloud_hypervisor, firecracker, kata, kube,
    ledger::{self, Ledger, Writer},
    notify::{self, Notification},
    pod, shutdown, Collector, IdleSampler,
};

use mvmeter_core::UsageInterval;

/// Meter microVMs on this host and append usage intervals to a ledger.
#[derive(Parser)]
#[command(version, args_conflicts_with_subcommands = true)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,

    #[command(flatten)]
    run: RunArgs,
}

#[derive(Subcommand)]
enum Command {
    /// Tell a running agent about a transition it cannot see, e.g. a
    /// Firecracker pause made over the API socket.
    Notify(NotifyArgs),
}

#[derive(Clone, Copy, PartialEq, Eq, ValueEnum)]
enum Runtime {
    Firecracker,
    CloudHypervisor,
    /// Kata Containers pods on Kubernetes.
    Kata,
}

#[derive(clap::Args)]
struct RunArgs {
    /// Runtimes to watch on this host.
    #[arg(long, value_enum, value_delimiter = ',', default_value = "firecracker")]
    runtimes: Vec<Runtime>,

    /// cgroup v2 directory holding one child cgroup per Firecracker microVM.
    #[arg(long, alias = "firecracker-cgroup-root", default_value = firecracker::DEFAULT_CGROUP_ROOT)]
    cgroup_root: PathBuf,

    /// Directory of Cloud Hypervisor `--event-monitor` files, one
    /// `<sandbox_id>.events` per VMM.
    #[arg(long, default_value = cloud_hypervisor::DEFAULT_EVENTS_DIR)]
    ch_events_dir: PathBuf,

    /// cgroup v2 directory holding one child cgroup per Cloud Hypervisor VMM.
    #[arg(long, default_value = cloud_hypervisor::DEFAULT_CGROUP_ROOT)]
    ch_cgroup_root: PathBuf,

    /// Unix socket for orchestrator-pushed events (pause, resume, snapshot,
    /// restore). `none` turns it off.
    #[arg(long, default_value = notify::DEFAULT_SOCKET)]
    event_socket: PathBuf,

    /// Where to append intervals: SQLite for `.db`, `.sqlite` or `.sqlite3`,
    /// JSON lines otherwise. `-` writes JSON lines to stdout.
    #[arg(long, default_value = "/var/lib/mvmeter/intervals.db")]
    ledger: PathBuf,

    /// Where to keep the sandboxes that are open, so the next run meters
    /// the time since, whether the agent was stopped or killed. Defaults to
    /// `<ledger>.open.json`; `none` turns it off.
    #[arg(long)]
    checkpoint: Option<PathBuf>,

    /// Directory of `<sandbox_id>.json` identity sidecars.
    #[arg(long)]
    identity_dir: Option<PathBuf>,

    /// Node name recorded on each interval, and the node whose pods the
    /// kata runtime lists. Defaults to the hostname.
    #[arg(long, env = "NODE_NAME")]
    node: Option<String>,

    /// Idle sampler tick: read each running sandbox's CPU this often and
    /// record its idle stretches on the interval, so `mvmeter idle
    /// --what-if` gives one figure instead of a range. `off` turns it off.
    #[arg(long, env = "MVMETER_IDLE_SAMPLE", default_value = "1s", value_parser = parse_tick)]
    idle_sample: Duration,

    /// A tick counts as idle when the sandbox used less than this
    /// percentage of its vCPUs.
    #[arg(long, env = "MVMETER_IDLE_BELOW", default_value_t = 5.0)]
    idle_below: f64,

    /// Close and reopen intervals that have been open this long, so the
    /// ledger shows what a long-lived sandbox costs before it stops. Billing
    /// rules still treat the parts as one. `off` turns it off.
    #[arg(long, env = "MVMETER_ROLLOVER", default_value = "1h", value_parser = parse_period)]
    rollover: Duration,

    /// Delete sandboxes from the SQLite ledger once all of their intervals
    /// are this old, e.g. 90d. Keep it well above the longest time your
    /// exporter or fleet aggregator can be down. `off` keeps everything.
    #[arg(long, env = "MVMETER_RETAIN", default_value = "off", value_parser = parse_period)]
    retain: Duration,

    #[command(flatten)]
    kube: KubeArgs,
}

/// `30s`, `15m`, `1h`, `90d`; `off` or `0` is zero.
fn parse_period(s: &str) -> Result<Duration, String> {
    let s = s.trim();
    if s == "off" || s == "0" {
        return Ok(Duration::ZERO);
    }
    let bad = || format!("bad duration {s:?}; e.g. 30m, 1h, 90d, off");
    let (num, unit) = s.split_at(s.trim_end_matches(char::is_alphabetic).len());
    let n: u64 = num.parse().map_err(|_| bad())?;
    let secs = match unit {
        "s" => 1,
        "m" => 60,
        "h" => 3_600,
        "d" => 86_400,
        _ => return Err(bad()),
    };
    match n.checked_mul(secs) {
        Some(0) | None => Err(bad()),
        Some(t) => Ok(Duration::from_secs(t)),
    }
}

/// `500ms`, `1s`, `2m`; `off` or `0` is zero (sampler off).
fn parse_tick(s: &str) -> Result<Duration, String> {
    let s = s.trim();
    if s == "off" || s == "0" {
        return Ok(Duration::ZERO);
    }
    let split = s.trim_end_matches(char::is_alphabetic).len();
    let (num, unit) = s.split_at(split);
    let n: u64 = num
        .parse()
        .map_err(|_| format!("bad duration {s:?}; e.g. 1s, 500ms, off"))?;
    let ms = match unit {
        "ms" => n,
        "s" | "" => n * 1000,
        "m" => n * 60_000,
        _ => return Err(format!("bad duration unit in {s:?}; use ms, s or m")),
    };
    if ms > 0 && ms < 100 {
        return Err("--idle-sample under 100ms is too fine to be useful".into());
    }
    Ok(Duration::from_millis(ms))
}

/// Options for `--runtimes kata`.
#[derive(clap::Args)]
struct KubeArgs {
    /// cgroup v2 directory holding kubelet's pod cgroups. Default: the
    /// first of /sys/fs/cgroup/kubepods.slice (systemd driver) and
    /// /sys/fs/cgroup/kubepods (cgroupfs driver) that exists.
    #[arg(long, env = "MVMETER_KUBE_CGROUP_ROOT")]
    kube_cgroup_root: Option<PathBuf>,

    /// Kubernetes API URL, e.g. `http://127.0.0.1:8001` for `kubectl
    /// proxy`. Default: the in-cluster service account.
    #[arg(long, env = "MVMETER_KUBE_API")]
    kube_api: Option<String>,

    /// RuntimeClass names to meter (`*` wildcards).
    #[arg(
        long,
        env = "MVMETER_KATA_RUNTIME_CLASSES",
        value_delimiter = ',',
        default_value = "kata*"
    )]
    kata_runtime_classes: Vec<pod::Pattern>,

    /// RuntimeClass handlers to meter, for classes named otherwise. Needs
    /// `get` on runtimeclasses. Empty turns the lookup off.
    #[arg(
        long,
        env = "MVMETER_KATA_HANDLERS",
        value_delimiter = ',',
        default_value = "kata*"
    )]
    kata_handlers: Vec<pod::Pattern>,

    /// Pod annotation or label keys for the tenant, first match wins.
    #[arg(
        long,
        env = "MVMETER_TENANT_KEYS",
        value_delimiter = ',',
        default_value = "mvmeter.io/tenant"
    )]
    tenant_keys: Vec<String>,

    /// Pod annotation or label keys for the session.
    #[arg(
        long,
        env = "MVMETER_SESSION_KEYS",
        value_delimiter = ',',
        default_value = "mvmeter.io/session"
    )]
    session_keys: Vec<String>,

    /// Pod annotation or label keys for the task.
    #[arg(
        long,
        env = "MVMETER_TASK_KEYS",
        value_delimiter = ',',
        default_value = "mvmeter.io/task"
    )]
    task_keys: Vec<String>,

    /// Pod annotation or label keys copied into interval labels.
    #[arg(long, env = "MVMETER_POD_LABELS", value_delimiter = ',')]
    pod_labels: Vec<String>,

    /// Use the pod's namespace as the tenant when no tenant key is set.
    #[arg(long, env = "MVMETER_TENANT_FROM_NAMESPACE")]
    tenant_from_namespace: bool,

    /// Always use the pod's namespace as the tenant, and ignore tenant keys.
    /// Anyone who can create a pod chooses its annotations, so use this
    /// where namespaces belong to customers.
    #[arg(long, env = "MVMETER_TENANT_NAMESPACE_ONLY")]
    tenant_namespace_only: bool,
}

impl KubeArgs {
    fn policy(&self) -> pod::PodPolicy {
        let nonempty = |v: &[String]| v.iter().filter(|s| !s.is_empty()).cloned().collect();
        pod::PodPolicy {
            runtime_classes: self.kata_runtime_classes.clone(),
            handlers: self
                .kata_handlers
                .iter()
                .filter(|p| !p.is_empty())
                .cloned()
                .collect(),
            tenant_keys: nonempty(&self.tenant_keys),
            session_keys: nonempty(&self.session_keys),
            task_keys: nonempty(&self.task_keys),
            copy_keys: nonempty(&self.pod_labels),
            tenant_from_namespace: self.tenant_from_namespace,
            tenant_namespace_only: self.tenant_namespace_only,
        }
    }
}

#[derive(clap::Args)]
struct NotifyArgs {
    /// Sandbox (jailer or VM) ID.
    sandbox_id: String,

    /// What happened.
    #[arg(value_parser = ["start", "pause", "resume", "snapshot", "restore", "stop", "discard"])]
    event: String,

    /// With `snapshot`: a file or directory the snapshot was written to, so
    /// its storage is metered until it is deleted. Repeat for several.
    #[arg(long = "snapshot-path")]
    snapshot_paths: Vec<PathBuf>,

    /// With `snapshot`: bytes the sandbox's snapshots now take in object
    /// storage such as S3 (0 once the uploaded copy is deleted). Held until
    /// `discard`, or a start or restore under the same ID.
    #[arg(long)]
    object_bytes: Option<u64>,

    /// Runtime the sandbox belongs to.
    #[arg(long, default_value = "firecracker")]
    runtime: String,

    /// When it happened, Unix epoch milliseconds. Defaults to now.
    #[arg(long)]
    at_ms: Option<u64>,

    /// The sandbox's cgroup, if not `<runtime cgroup root>/<sandbox_id>`.
    #[arg(long)]
    cgroup: Option<PathBuf>,

    /// The agent's event socket.
    #[arg(long, default_value = notify::DEFAULT_SOCKET)]
    socket: PathBuf,
}

fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    match cli.command {
        Some(Command::Notify(args)) => notify_agent(args),
        None => run(cli.run),
    }
}

fn notify_agent(a: NotifyArgs) -> anyhow::Result<()> {
    let n = Notification {
        sandbox_id: a.sandbox_id,
        event: a.event,
        runtime: Some(a.runtime),
        at_ms: Some(a.at_ms.unwrap_or_else(mvmeter_agent::now_ms)),
        cgroup: a.cgroup,
        snapshot_paths: a
            .snapshot_paths
            .into_iter()
            .map(|p| std::path::absolute(&p))
            .collect::<Result<_, _>>()?,
        snapshot_object_bytes: a.object_bytes,
    };
    notify::send(&a.socket, &n).with_context(|| format!("notifying {}", a.socket.display()))
}

fn run(args: RunArgs) -> anyhow::Result<()> {
    if args.runtimes.is_empty() {
        bail!("--runtimes needs at least one runtime");
    }
    if !(0.0..=100.0).contains(&args.idle_below) {
        bail!("--idle-below is a percentage, 0 to 100");
    }
    let idle_every = args.idle_sample;
    let idle_sampler = (!idle_every.is_zero()).then(|| IdleSampler {
        every_ms: idle_every.as_millis() as u64,
        below_permille: (args.idle_below * 10.0).round() as u32,
        min_ms: idle_every.as_millis() as u64,
    });
    // Before any thread exists, so every thread inherits the mask and only
    // the waiter sees SIGTERM and SIGINT.
    let signals = shutdown::block().context("blocking SIGTERM and SIGINT")?;
    let node = args.node.unwrap_or_else(hostname);
    let checkpoint_path = match &args.checkpoint {
        Some(p) if p.as_os_str() == "none" => None,
        Some(p) => Some(p.clone()),
        None if args.ledger.as_os_str() == "-" => None,
        None => Some(checkpoint::default_path(&args.ledger)),
    };
    let stdout = args.ledger.as_os_str() == "-";
    if !args.retain.is_zero()
        && (stdout || mvmeter_store::Format::detect(&args.ledger) != mvmeter_store::Format::Sqlite)
    {
        bail!("--retain needs a SQLite ledger (*.db)");
    }
    // Read, not taken: it stays until this run has something newer.
    let mut resumed = checkpoint_path
        .as_deref()
        .map(checkpoint::load)
        .unwrap_or_default();
    if !stdout {
        ledger::drop_covered(&args.ledger, &mut resumed)
            .with_context(|| format!("reading ledger {}", args.ledger.display()))?;
    }
    if !resumed.open.is_empty() {
        eprintln!(
            "mvmeter-agent: carrying {} open sandboxes over from the last run",
            resumed.open.len()
        );
    }
    let ledger = if stdout {
        Ledger::stdout()
    } else {
        Ledger::open(&args.ledger)
            .with_context(|| format!("opening ledger {}", args.ledger.display()))?
    };
    let mut ledger = Writer::new(ledger, stdout);

    let (tx, rx) = mpsc::channel();
    let mut runtimes: Vec<(&'static str, PathBuf)> = Vec::new();
    for rt in &args.runtimes {
        match rt {
            Runtime::Firecracker => {
                let w = firecracker::CgroupWatcher::new(&args.cgroup_root)
                    .with_context(|| format!("watching {}", args.cgroup_root.display()))?;
                eprintln!(
                    "mvmeter-agent: firecracker: watching {}",
                    w.root().display()
                );
                runtimes.push(("firecracker", args.cgroup_root.clone()));
                adapter::spawn(w, tx.clone());
            }
            Runtime::CloudHypervisor => {
                let w = cloud_hypervisor::EventMonitorWatcher::new(
                    &args.ch_events_dir,
                    &args.ch_cgroup_root,
                )
                .with_context(|| format!("watching {}", args.ch_events_dir.display()))?;
                eprintln!(
                    "mvmeter-agent: cloud-hypervisor: watching {}",
                    w.dir().display()
                );
                runtimes.push(("cloud-hypervisor", args.ch_cgroup_root.clone()));
                adapter::spawn(w, tx.clone());
            }
            Runtime::Kata => {
                let k = &args.kube;
                let root = match &k.kube_cgroup_root {
                    Some(r) => r.clone(),
                    None => kata::detect_cgroup_root()
                        .context("no kubepods cgroup found; pass --kube-cgroup-root")?,
                };
                let cfg = match &k.kube_api {
                    Some(url) => kube::KubeConfig::url(url),
                    None => kube::KubeConfig::in_cluster()?,
                };
                let client = kube::Client::new(cfg)?;
                let policy = k.policy();
                // List before watching cgroups, so pods running now are
                // classified at once.
                let (pods, version) =
                    kata::list_pods(&client, &node, &policy).context("listing this node's pods")?;
                let w = kata::KataWatcher::new(&root, pods)
                    .with_context(|| format!("watching {}", root.display()))?;
                eprintln!(
                    "mvmeter-agent: kata: watching {} for pods on {node}",
                    w.root().display()
                );
                kata::spawn_pod_watch(client, node.clone(), policy, version, w.pod_sender());
                runtimes.push(("kata", root));
                adapter::spawn(w, tx.clone());
            }
        }
    }

    if args.event_socket.as_os_str() != "none" {
        let (first, root) = runtimes[0].clone();
        let router = runtimes
            .iter()
            .skip(1)
            .fold(notify::Router::new(first, root), |r, (rt, root)| {
                r.with_runtime(rt, root.clone())
            });
        notify::serve(&args.event_socket, router, tx.clone())
            .with_context(|| format!("binding {}", args.event_socket.display()))?;
        eprintln!(
            "mvmeter-agent: event socket {}",
            args.event_socket.display()
        );
    }
    shutdown::spawn_waiter(signals, tx.clone());
    drop(tx);

    let mut collectors: HashMap<&'static str, Collector> = runtimes
        .iter()
        .map(|(rt, _)| {
            let mut c = Collector::new(node.clone(), rt);
            if let Some(dir) = &args.identity_dir {
                c = c.with_identity_dir(dir);
            }
            if let Some(s) = idle_sampler {
                c = c.with_idle_sampler(s);
            }
            let (mine, rest) = std::mem::take(&mut resumed.open)
                .into_iter()
                .partition(|o| o.runtime == *rt);
            resumed.open = rest;
            let seq = resumed.seq.get(*rt).copied().unwrap_or(0);
            (*rt, c.resume(mine, seq))
        })
        .collect();

    for i in std::mem::take(&mut resumed.unwritten) {
        ledger.append(i)?;
    }
    if !args.retain.is_zero() {
        spawn_pruner(args.ledger.clone(), args.retain);
    }
    let mut store = CheckpointFile {
        path: checkpoint_path,
        others: resumed,
        last: Instant::now(),
        failing: false,
    };
    // Replaces the last run's checkpoint before anything new is metered.
    store.write(&collectors, &ledger, &[]);

    // Runs until an adapter stops: without it, intervals would go missing,
    // so exit and let the supervisor restart the agent.
    let mut stopped = None;
    let started = Instant::now();
    let mut settled = collectors.values().all(|c| c.carried_count() == 0);
    let mut last_search = Instant::now();
    let mut last_idle = Instant::now();
    let mut last_snapshot_check = Instant::now();
    let mut last_beat = Instant::now();
    let beat_every = match args.rollover {
        Duration::ZERO => HEARTBEAT_EVERY,
        r => r.min(HEARTBEAT_EVERY),
    };
    // Something changed since the checkpoint was written.
    let mut dirty = false;
    loop {
        // While some sandbox's taps are still unknown, wake at least once a
        // second to look for them; while carried sandboxes are unsettled,
        // wake when they are due; and so on. With nothing to do, just wait
        // for the next event.
        let mut wait: Option<Duration> = None;
        let mut wake_in = |every: Duration, last: Instant| {
            let due = every.saturating_sub(last.elapsed());
            wait = Some(wait.map_or(due, |w| w.min(due)));
        };
        if collectors.values().any(|c| c.searching_taps() > 0) {
            wake_in(TAP_SEARCH_EVERY, last_search);
        }
        if !settled {
            wake_in(SETTLE_AFTER, started);
        }
        if collectors.values().any(|c| c.sampling_idle()) {
            wake_in(idle_every, last_idle);
        }
        let snapshots = collectors.values().any(|c| c.watching_snapshots());
        let check_every = match collectors.values().any(|c| c.measuring_snapshots()) {
            true => SNAPSHOT_RESULT_EVERY,
            false => SNAPSHOT_CHECK_EVERY,
        };
        if snapshots {
            wake_in(check_every, last_snapshot_check);
        }
        let metering = collectors
            .values()
            .any(|c| c.open_count() + c.carried_count() > 0);
        if metering {
            wake_in(beat_every, last_beat);
        }
        if let Some(due) = ledger.retry_in() {
            wake_in(due, Instant::now());
        }
        let checkpoint_after = match ledger.waiting().len() {
            0..1000 => CHECKPOINT_AFTER,
            _ => CHECKPOINT_AFTER_BACKLOG,
        };
        if dirty {
            wake_in(checkpoint_after, store.last);
        }
        let feed = if let Some(wait) = wait {
            match rx.recv_timeout(wait) {
                Ok(feed) => Some(feed),
                Err(mpsc::RecvTimeoutError::Timeout) => None,
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        } else {
            match rx.recv() {
                Ok(feed) => Some(feed),
                Err(_) => break,
            }
        };
        let mut closed = Vec::new();
        // The checkpoint has to know what comes next before the ledger has
        // what just ended, or a crash in between forgets the state.
        let mut ahead = false;
        match feed {
            Some(Feed::Event(rt, ev)) => {
                if let Some(collector) = collectors.get_mut(rt) {
                    closed.extend(collector.handle(&ev));
                    closed.extend(collector.take_extra());
                    ahead = collector.open_not_running(&ev.sandbox_id);
                    dirty = true;
                }
            }
            Some(Feed::Ended(rt)) => {
                stopped = Some(rt);
                break;
            }
            Some(Feed::Shutdown(sig)) => {
                eprintln!(
                    "mvmeter-agent: {}: flushing and stopping",
                    shutdown::name(sig)
                );
                break;
            }
            None => {}
        }
        ahead &= ledger.waiting().len() < 1000
            && collectors
                .values()
                .map(Collector::open_count)
                .sum::<usize>()
                <= CHECKPOINT_AHEAD_MAX;
        let from_event = closed.len();
        let now = mvmeter_agent::now_ms();
        if !settled && started.elapsed() >= SETTLE_AFTER {
            for c in collectors.values_mut() {
                closed.extend(c.settle_carried());
            }
            settled = true;
            dirty = true;
        }
        if last_search.elapsed() >= TAP_SEARCH_EVERY {
            for c in collectors.values_mut() {
                c.discover_taps(now);
            }
            last_search = Instant::now();
        }
        if !idle_every.is_zero() && last_idle.elapsed() >= idle_every {
            for c in collectors.values_mut() {
                c.sample_idle(now);
            }
            last_idle = Instant::now();
        }
        if snapshots && last_snapshot_check.elapsed() >= check_every {
            for c in collectors.values_mut() {
                closed.extend(c.check_snapshots(now));
            }
            last_snapshot_check = Instant::now();
        } else if !snapshots {
            last_snapshot_check = Instant::now();
        }
        if last_beat.elapsed() >= beat_every {
            for c in collectors.values_mut() {
                if !args.rollover.is_zero() {
                    closed.extend(c.roll_over(now, args.rollover.as_millis() as u64));
                }
                c.refresh(now);
                // One that stopped without any adapter knowing it.
                if settled && c.carried_count() > 0 {
                    closed.extend(c.settle_carried());
                }
            }
            last_beat = Instant::now();
            dirty |= metering;
        }
        dirty |= !closed.is_empty();
        // Rollovers and the like come in batches: one write for all.
        if closed.len() > from_event || (ahead && !closed.is_empty()) {
            store.write(&collectors, &ledger, &closed);
        }
        for interval in closed {
            ledger.append(interval)?;
        }
        if ledger.retry_in().is_some_and(|d| d.is_zero()) {
            ledger.flush();
        }
        if dirty && store.last.elapsed() >= checkpoint_after {
            store.write(&collectors, &ledger, &[]);
            dirty = false;
        }
    }
    // Close what is open at one instant and leave the next run what it
    // needs to meter the time until it starts (see `checkpoint`). The
    // checkpoint is written only after every interval is in the ledger.
    let now = mvmeter_agent::now_ms();
    let mut carry = Vec::new();
    for collector in collectors.values_mut() {
        let (closed, open) = collector.shutdown(now);
        for interval in closed {
            ledger.append(interval)?;
        }
        carry.extend(open);
    }
    ledger.flush();
    let lost = store.finish(carry, &collectors, &ledger);
    match stopped {
        Some(rt) => bail!("the {rt} adapter stopped"),
        None if lost > 0 => {
            bail!("{lost} intervals are only in this log; `mvmeter import` reads those lines")
        }
        None => Ok(()),
    }
}

/// The checkpoint on disk, if there is to be one.
struct CheckpointFile {
    path: Option<PathBuf>,
    /// What the last run left for runtimes not enabled in this one.
    others: Checkpoint,
    last: Instant,
    failing: bool,
}

impl CheckpointFile {
    fn build(
        &self,
        open: impl Iterator<Item = checkpoint::Carried>,
        collectors: &HashMap<&'static str, Collector>,
        ledger: &Writer,
    ) -> Checkpoint {
        let mut seq = self.others.seq.clone();
        seq.extend(collectors.iter().map(|(rt, c)| (rt.to_string(), c.seq())));
        Checkpoint {
            written_ms: mvmeter_agent::now_ms(),
            seq,
            open: self.others.open.iter().cloned().chain(open).collect(),
            unwritten: ledger.waiting().cloned().collect(),
        }
    }

    /// Save what is open now, for a next run after a crash. `closing` are
    /// intervals about to go into the ledger: the next run adds the ones
    /// that did not make it.
    fn write(
        &mut self,
        collectors: &HashMap<&'static str, Collector>,
        ledger: &Writer,
        closing: &[UsageInterval],
    ) {
        self.last = Instant::now();
        let Some(path) = &self.path else { return };
        let mut cp = self.build(
            collectors.values().flat_map(Collector::carry),
            collectors,
            ledger,
        );
        cp.unwritten.extend_from_slice(closing);
        match checkpoint::write(path, &cp) {
            Ok(()) => self.failing = false,
            Err(e) if !self.failing => {
                eprintln!(
                    "mvmeter-agent: cannot write checkpoint {}: {e}; a crash now would lose \
                     the open intervals",
                    path.display()
                );
                self.failing = true;
            }
            Err(_) => {}
        }
    }

    /// Save the result of a graceful stop. Returns how many intervals ended
    /// up in neither the ledger nor the checkpoint, only in the log.
    fn finish(
        &self,
        carry: Vec<checkpoint::Carried>,
        collectors: &HashMap<&'static str, Collector>,
        ledger: &Writer,
    ) -> usize {
        let cp = self.build(carry.into_iter(), collectors, ledger);
        if let Some(path) = &self.path {
            match checkpoint::write(path, &cp) {
                Ok(()) => {
                    if !cp.open.is_empty() {
                        eprintln!(
                            "mvmeter-agent: {} open sandboxes saved to {}",
                            cp.open.len(),
                            path.display()
                        );
                    }
                    return 0;
                }
                Err(e) => eprintln!(
                    "mvmeter-agent: cannot write checkpoint {}: {e}; the next run will start \
                     them as partial",
                    path.display()
                ),
            }
        }
        cp.unwritten.iter().for_each(ledger::spill);
        cp.unwritten.len()
    }
}

/// `--retain`: delete old sandboxes from the ledger now and then, over a
/// connection of its own and in small steps, so metering never waits long.
fn spawn_pruner(ledger: PathBuf, keep: Duration) {
    std::thread::spawn(move || loop {
        let cutoff = mvmeter_agent::now_ms().saturating_sub(keep.as_millis() as u64);
        let prune = || -> mvmeter_store::Result<usize> {
            let mut db = mvmeter_store::SqliteLedger::open_existing(&ledger)?;
            let mut total = 0;
            loop {
                let (sandboxes, rows) = db.prune(cutoff, 200)?;
                total += rows;
                if sandboxes == 0 {
                    return Ok(total);
                }
                std::thread::sleep(Duration::from_millis(100));
            }
        };
        match prune() {
            Ok(0) => {}
            Ok(n) => eprintln!("mvmeter-agent: --retain: deleted {n} old intervals"),
            Err(e) => eprintln!("mvmeter-agent: --retain: {e}"),
        }
        std::thread::sleep(PRUNE_EVERY);
    });
}

/// Up to how many open sandboxes a pause or snapshot goes into the checkpoint
/// before the interval it closed goes into the ledger. Each time rewrites the
/// whole file; past this, it waits for the next regular write.
const CHECKPOINT_AHEAD_MAX: usize = 256;

fn hostname() -> String {
    std::fs::read_to_string("/proc/sys/kernel/hostname")
        .map(|s| s.trim().to_string())
        .unwrap_or_else(|_| "unknown".into())
}
