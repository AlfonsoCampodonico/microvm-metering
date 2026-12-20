//! Agent stop and restart: open intervals are closed at the stop, and the
//! next run meters the time it was down without double counting.

use std::{fs, path::Path};

use mvmeter_agent::{adapter::SandboxMeta, Collector, LifecycleEvent, LifecycleKind};
use mvmeter_core::{Identity, SandboxState};

fn write(cg: &Path, populated: bool, usage_usec: u64) {
    fs::create_dir_all(cg).unwrap();
    fs::write(cg.join("cpu.stat"), format!("usage_usec {usage_usec}\n")).unwrap();
    fs::write(
        cg.join("cgroup.events"),
        format!("populated {}\nfrozen 0\n", populated as u8),
    )
    .unwrap();
}

fn ev(kind: LifecycleKind, at_ms: u64, cg: &Path, partial: bool) -> LifecycleEvent {
    LifecycleEvent {
        sandbox_id: "vm-1".into(),
        kind,
        at_ms,
        cgroup_path: cg.to_path_buf(),
        partial_start: partial,
        missed_start: false,
        meta: None,
        snapshot: None,
    }
}

fn collector(ids: &Path) -> Collector {
    Collector::new("node-a", "firecracker")
        .with_identity_dir(ids)
        .with_proc_root("/nonexistent")
}

fn ids() -> tempfile::TempDir {
    let d = tempfile::tempdir().unwrap();
    fs::write(
        d.path().join("vm-1.json"),
        r#"{"tenant":"acme","session":"s-1","vcpus":2,"mem_mib":512}"#,
    )
    .unwrap();
    d
}

#[test]
fn running_sandbox_gap_is_metered_once() {
    let root = tempfile::tempdir().unwrap();
    let ids = ids();
    let cg = root.path().join("vm-1");
    write(&cg, true, 1_000_000);

    let mut a = collector(ids.path());
    assert!(a
        .handle(&ev(LifecycleKind::Start, 1_000, &cg, false))
        .is_none());
    write(&cg, true, 3_000_000);
    let (closed, carried) = a.shutdown(5_000);
    assert_eq!(closed.len(), 1);
    assert_eq!(closed[0].end_ms, 5_000);
    assert_eq!(closed[0].resources.cpu_usage_usec, 2_000_000);
    assert!(closed[0].flags.contains(&"agent_shutdown".to_string()));
    assert_eq!(carried.len(), 1);

    // Down for 4 s, during which the VM used 0.5 CPU-seconds.
    write(&cg, true, 3_500_000);
    let mut b = collector(ids.path()).resume(carried, a.seq());
    let gap = b
        .handle(&ev(LifecycleKind::Start, 9_000, &cg, true))
        .expect("partial start of a carried sandbox emits the gap");
    assert_eq!((gap.start_ms, gap.end_ms), (5_000, 9_000));
    assert_eq!(gap.state, SandboxState::Running);
    assert_eq!(gap.resources.cpu_usage_usec, 500_000);
    assert_eq!(gap.resources.vcpu_alloc, 2);
    assert_eq!(gap.identity.tenant.as_deref(), Some("acme"));
    assert_eq!(gap.flags, vec!["agent_restart"]);
    assert_ne!(gap.interval_id, closed[0].interval_id);

    write(&cg, false, 4_000_000);
    let last = b
        .handle(&ev(LifecycleKind::Stop, 10_000, &cg, false))
        .unwrap();
    assert_eq!(last.start_ms, 9_000);
    assert_eq!(last.resources.cpu_usage_usec, 500_000);
    assert!(
        last.flags.is_empty(),
        "continuous, so not partial: {:?}",
        last.flags
    );

    // Every CPU microsecond from start to stop, exactly once.
    let total: u64 = [&closed[0], &gap, &last]
        .iter()
        .map(|i| i.resources.cpu_usage_usec)
        .sum();
    assert_eq!(total, 3_000_000);
}

#[test]
fn paused_state_is_kept_over_the_gap() {
    let root = tempfile::tempdir().unwrap();
    let ids = ids();
    let cg = root.path().join("vm-1");
    write(&cg, true, 0);
    let mut a = collector(ids.path());
    a.handle(&ev(LifecycleKind::Start, 0, &cg, false));
    a.handle(&ev(LifecycleKind::Pause, 1_000, &cg, false))
        .unwrap();
    let (_, carried) = a.shutdown(2_000);
    assert_eq!(carried[0].state, SandboxState::Paused);

    let mut b = collector(ids.path()).resume(carried, a.seq());
    let gap = b
        .handle(&ev(LifecycleKind::Start, 3_000, &cg, true))
        .unwrap();
    assert_eq!(gap.state, SandboxState::Paused);
}

#[test]
fn sandbox_that_stopped_while_down_gets_its_cpu() {
    let root = tempfile::tempdir().unwrap();
    let ids = ids();
    let cg = root.path().join("vm-1");
    write(&cg, true, 1_000);
    let mut a = collector(ids.path());
    a.handle(&ev(LifecycleKind::Start, 0, &cg, false));
    let (_, carried) = a.shutdown(2_000);

    // It ran on for 7 ms of CPU, then exited before the agent came back.
    write(&cg, false, 8_000);
    let mut b = collector(ids.path()).resume(carried, a.seq());
    let out = b.settle_carried();
    assert_eq!(out.len(), 1);
    let i = &out[0];
    assert_eq!((i.start_ms, i.end_ms), (2_000, 2_000));
    assert_eq!(i.resources.cpu_usage_usec, 7_000);
    assert_eq!(i.flags, vec!["agent_restart", "missed_stop"]);
    assert_eq!(b.carried_count(), 0);
}

#[test]
fn still_running_sandbox_waits_for_a_late_partial_start() {
    let root = tempfile::tempdir().unwrap();
    let ids = ids();
    let cg = root.path().join("vm-1");
    write(&cg, true, 1_000);
    let mut a = collector(ids.path());
    a.handle(&ev(LifecycleKind::Start, 0, &cg, false));
    let (_, carried) = a.shutdown(2_000);

    let mut b = collector(ids.path()).resume(carried, a.seq());
    assert!(b.settle_carried().is_empty());
    assert_eq!(b.carried_count(), 1);
    assert!(b
        .handle(&ev(LifecycleKind::Start, 6_000, &cg, true))
        .is_some());
    // And if it never comes, it is carried to the next run.
    let mut c = collector(ids.path()).resume(b.shutdown(7_000).1, b.seq());
    assert_eq!(c.carried_count(), 1);
    assert_eq!(c.shutdown(8_000).1.len(), 1);
}

#[test]
fn replaced_cgroup_is_not_bridged() {
    let root = tempfile::tempdir().unwrap();
    let ids = ids();
    let cg = root.path().join("vm-1");
    write(&cg, true, 5_000_000);
    let mut a = collector(ids.path());
    a.handle(&ev(LifecycleKind::Start, 0, &cg, false));
    let (_, carried) = a.shutdown(2_000);

    // Same ID, new run: the jailer removed and recreated the cgroup.
    fs::remove_dir_all(&cg).unwrap();
    write(&cg, true, 10_000_000);
    let mut b = collector(ids.path()).resume(carried, a.seq());
    // On a real cgroupfs the new directory has a new inode; on tmpfs the
    // inode may be reused, so also drop the counter below the carried one.
    write(&cg, true, 100);
    assert!(b
        .handle(&ev(LifecycleKind::Start, 3_000, &cg, true))
        .is_none());
    let i = b
        .handle(&ev(LifecycleKind::Stop, 4_000, &cg, false))
        .unwrap();
    assert!(i.flags.contains(&"partial_start".to_string()));
}

#[test]
fn fresh_start_drops_the_carried_entry() {
    let root = tempfile::tempdir().unwrap();
    let ids = ids();
    let cg = root.path().join("vm-1");
    write(&cg, true, 1_000);
    let mut a = collector(ids.path());
    a.handle(&ev(LifecycleKind::Start, 0, &cg, false));
    let (_, carried) = a.shutdown(2_000);
    let mut b = collector(ids.path()).resume(carried, a.seq());
    assert!(b
        .handle(&ev(LifecycleKind::Start, 3_000, &cg, false))
        .is_none());
    assert_eq!(b.carried_count(), 0);
}

#[test]
fn adapter_metadata_survives_the_restart() {
    let root = tempfile::tempdir().unwrap();
    let ids = tempfile::tempdir().unwrap();
    let cg = root.path().join("vm-1");
    write(&cg, true, 0);
    let meta = SandboxMeta {
        identity: Identity {
            tenant: Some("pod-tenant".into()),
            ..Default::default()
        },
        vcpus: Some(4),
        overhead_cpu_millis: 250,
        ..Default::default()
    };
    let mut a = collector(ids.path());
    let mut start = ev(LifecycleKind::Start, 0, &cg, false);
    start.meta = Some(Box::new(meta));
    a.handle(&start);
    let (_, carried) = a.shutdown(1_000);
    // Round-trip through the checkpoint format.
    let json = serde_json::to_string(&carried).unwrap();
    let carried = serde_json::from_str(&json).unwrap();

    let mut b = collector(ids.path()).resume(carried, a.seq());
    let gap = b
        .handle(&ev(LifecycleKind::Start, 2_000, &cg, true))
        .unwrap();
    assert_eq!(gap.identity.tenant.as_deref(), Some("pod-tenant"));
    assert_eq!(gap.resources.overhead_cpu_millis, 250);
    let next = b
        .handle(&ev(LifecycleKind::Stop, 3_000, &cg, false))
        .unwrap();
    assert_eq!(next.identity.tenant.as_deref(), Some("pod-tenant"));
    assert_eq!(next.resources.vcpu_alloc, 4);
}
