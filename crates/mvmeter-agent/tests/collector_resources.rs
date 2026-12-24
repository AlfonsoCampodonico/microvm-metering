//! Collector: every cgroup v2 and tap counter becomes a per-interval delta.

use std::{fs, path::Path};

use mvmeter_agent::{Collector, LifecycleEvent, LifecycleKind};
use mvmeter_core::SandboxState;

struct Counters {
    usage: u64,
    user: u64,
    system: u64,
    throttled: u64,
    rbytes: u64,
    wbytes: u64,
    oom: u64,
    peak: u64,
    tap_rx: u64,
    tap_tx: u64,
}

fn write(cg: &Path, sys: &Path, c: &Counters) {
    fs::write(
        cg.join("cpu.stat"),
        format!(
            "usage_usec {}\nuser_usec {}\nsystem_usec {}\nnr_periods 9\nnr_throttled 2\nthrottled_usec {}\n",
            c.usage, c.user, c.system, c.throttled
        ),
    )
    .unwrap();
    fs::write(
        cg.join("io.stat"),
        format!(
            "253:0 rbytes={} wbytes={} rios=1 wios=1 dbytes=0 dios=0\n",
            c.rbytes, c.wbytes
        ),
    )
    .unwrap();
    fs::write(
        cg.join("memory.events"),
        format!("low 0\nhigh 0\nmax 0\noom 0\noom_kill {}\n", c.oom),
    )
    .unwrap();
    fs::write(cg.join("memory.peak"), format!("{}\n", c.peak)).unwrap();
    let stats = sys.join("tap-1/statistics");
    fs::create_dir_all(&stats).unwrap();
    fs::write(stats.join("rx_bytes"), format!("{}\n", c.tap_rx)).unwrap();
    fs::write(stats.join("tx_bytes"), format!("{}\n", c.tap_tx)).unwrap();
}

fn ev(kind: LifecycleKind, at_ms: u64, cg: &Path) -> LifecycleEvent {
    LifecycleEvent {
        sandbox_id: "vm-1".into(),
        kind,
        at_ms,
        cgroup_path: cg.to_path_buf(),
        partial_start: false,
        missed_start: false,
        meta: None,
        snapshot: None,
        counted: None,
    }
}

#[test]
fn intervals_carry_cpu_io_memory_and_network_deltas() {
    let cg = tempfile::tempdir().unwrap();
    let sys = tempfile::tempdir().unwrap();
    let ids = tempfile::tempdir().unwrap();
    fs::write(
        ids.path().join("vm-1.json"),
        r#"{"vcpus":1,"mem_mib":64,"tap":"tap-1"}"#,
    )
    .unwrap();
    let mut c = Collector::new("node-a", "firecracker")
        .with_identity_dir(ids.path())
        .with_sys_class_net(sys.path())
        .with_proc_root("/nonexistent");

    let mut n = Counters {
        usage: 1_000,
        user: 600,
        system: 400,
        throttled: 0,
        rbytes: 4096,
        wbytes: 0,
        oom: 0,
        peak: 1 << 20,
        tap_rx: 100,
        tap_tx: 1_000,
    };
    write(cg.path(), sys.path(), &n);
    assert!(c.handle(&ev(LifecycleKind::Start, 0, cg.path())).is_none());

    n.usage = 3_000;
    n.user = 2_000;
    n.system = 1_000;
    n.throttled = 50;
    n.rbytes = 8192;
    n.wbytes = 512;
    n.oom = 1;
    n.peak = 2 << 20;
    n.tap_rx = 400; // guest sent 300
    n.tap_tx = 6_000; // guest received 5000
    write(cg.path(), sys.path(), &n);
    let run = c
        .handle(&ev(LifecycleKind::Pause, 1_000, cg.path()))
        .unwrap();
    let r = &run.resources;
    assert_eq!(run.state, SandboxState::Running);
    assert_eq!(
        (r.cpu_usage_usec, r.cpu_user_usec, r.cpu_system_usec),
        (2_000, 1_400, 600)
    );
    assert_eq!(r.cpu_throttled_usec, 50);
    assert_eq!((r.io_read_bytes, r.io_write_bytes), (4096, 512));
    assert_eq!((r.io_read_ops, r.io_write_ops), (0, 0));
    assert_eq!(r.oom_kills, 1);
    assert_eq!(r.mem_peak_bytes, 2 << 20);
    assert_eq!((r.net_tx_bytes, r.net_rx_bytes), (300, 5_000));
    // First interval of a fresh cgroup: lifetime peak is the interval's peak.
    assert!(run.flags.is_empty(), "{:?}", run.flags);

    // Paused: nothing moves but the counters are still read.
    let paused = c
        .handle(&ev(LifecycleKind::Resume, 2_000, cg.path()))
        .unwrap();
    assert_eq!(paused.state, SandboxState::Paused);
    assert_eq!(paused.resources.cpu_usage_usec, 0);
    assert_eq!(paused.resources.net_tx_bytes, 0);
    // Off cgroupfs the peak cannot be reset per interval, and says so.
    assert_eq!(paused.flags, vec!["mem_peak_lifetime".to_string()]);

    // The tap is torn down before the stop is seen: keep the last counters
    // instead of reporting a negative delta as zero traffic.
    fs::remove_dir_all(sys.path().join("tap-1")).unwrap();
    n.usage = 3_500;
    write_cpu_only(cg.path(), n.usage);
    let last = c
        .handle(&ev(LifecycleKind::Stop, 3_000, cg.path()))
        .unwrap();
    assert_eq!(last.resources.cpu_usage_usec, 500);
    assert_eq!(last.resources.net_tx_bytes, 0);
    assert_eq!(c.open_count(), 0);
}

fn write_cpu_only(cg: &Path, usage: u64) {
    fs::write(cg.join("cpu.stat"), format!("usage_usec {usage}\n")).unwrap();
}

#[test]
fn missing_controllers_read_as_zero() {
    let cg = tempfile::tempdir().unwrap();
    write_cpu_only(cg.path(), 10);
    let mut c = Collector::new("node-a", "firecracker").with_proc_root("/nonexistent");
    c.handle(&ev(LifecycleKind::Start, 0, cg.path()));
    write_cpu_only(cg.path(), 30);
    let i = c.handle(&ev(LifecycleKind::Stop, 5, cg.path())).unwrap();
    assert_eq!(i.resources.cpu_usage_usec, 20);
    assert_eq!(i.resources.io_write_bytes, 0);
    assert_eq!(i.resources.mem_peak_bytes, 0);
    assert_eq!(i.resources.net_rx_bytes, 0);
    assert_eq!(i.flags, ["alloc_unknown"]);
}

#[test]
fn taps_opened_after_start_are_found_before_stop() {
    let cg = tempfile::tempdir().unwrap();
    let proc_root = tempfile::tempdir().unwrap();
    write_cpu_only(cg.path(), 0);
    fs::write(cg.path().join("cgroup.procs"), "4242\n").unwrap();
    let pid = proc_root.path().join("4242");
    fs::create_dir_all(pid.join("fd")).unwrap();
    fs::create_dir_all(pid.join("fdinfo")).unwrap();
    fs::create_dir_all(pid.join("net")).unwrap();
    let net_dev = |rx: u64, tx: u64| {
        format!(
            "Inter-|   Receive                                                |  Transmit\n \
             face |bytes    packets errs drop fifo frame compressed multicast|bytes    packets errs drop fifo colls carrier compressed\n\
             tap-1: {rx} 1 0 0 0 0 0 0 {tx} 1 0 0 0 0 0 0\n"
        )
    };
    fs::write(pid.join("net/dev"), net_dev(0, 0)).unwrap();

    let mut c = Collector::new("node-a", "firecracker").with_proc_root(proc_root.path());
    c.handle(&ev(LifecycleKind::Start, 1_000, cg.path()));
    // The VMM has not opened its tap yet.
    assert_eq!(c.discover_taps(1_500), 1);

    // Guest NIC configured: Firecracker now holds the tap.
    std::os::unix::fs::symlink("/dev/net/tun", pid.join("fd/7")).unwrap();
    fs::write(pid.join("fdinfo/7"), "pos:\t0\nflags:\t02\niff:\ttap-1\n").unwrap();
    assert_eq!(c.discover_taps(2_000), 0);

    // Traffic, then the VMM exits and its descriptors are gone.
    fs::write(pid.join("net/dev"), net_dev(7_000, 900)).unwrap();
    fs::remove_file(pid.join("fd/7")).unwrap();
    write_cpu_only(cg.path(), 10);
    let i = c
        .handle(&ev(LifecycleKind::Stop, 3_000, cg.path()))
        .unwrap();
    assert_eq!(i.state, SandboxState::Running);
    assert_eq!(i.resources.net_tx_bytes, 7_000);
    assert_eq!(i.resources.net_rx_bytes, 900);
}

#[test]
fn tap_search_gives_up_after_the_deadline() {
    let cg = tempfile::tempdir().unwrap();
    write_cpu_only(cg.path(), 0);
    let mut c = Collector::new("node-a", "firecracker").with_proc_root("/nonexistent");
    c.handle(&ev(LifecycleKind::Start, 1_000, cg.path()));
    assert_eq!(c.searching_taps(), 1);
    assert_eq!(
        c.discover_taps(1_000 + mvmeter_agent::collector::TAP_SEARCH_MS + 1),
        0
    );
}
