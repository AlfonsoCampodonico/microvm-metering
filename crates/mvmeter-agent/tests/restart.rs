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
        counted: None,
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

/// Pretend the agent died: what it last wrote, through the file format.
fn crash(a: &Collector) -> Vec<mvmeter_agent::checkpoint::Carried> {
    serde_json::from_str(&serde_json::to_string(&a.carry()).unwrap()).unwrap()
}

#[test]
fn a_crash_loses_nothing_of_a_sandbox_still_running() {
    let root = tempfile::tempdir().unwrap();
    let ids = ids();
    let cg = root.path().join("vm-1");
    write(&cg, true, 1_000_000);
    let mut a = collector(ids.path());
    a.handle(&ev(LifecycleKind::Start, 1_000, &cg, false));
    let carried = crash(&a);

    write(&cg, true, 4_000_000);
    // The sidecar was cleaned up meanwhile.
    fs::remove_file(ids.path().join("vm-1.json")).unwrap();
    let mut b = collector(ids.path()).resume(carried, 0);
    let gap = b
        .handle(&ev(LifecycleKind::Start, 9_000, &cg, true))
        .unwrap();
    assert_eq!((gap.start_ms, gap.end_ms), (1_000, 9_000));
    assert_eq!(gap.resources.cpu_usage_usec, 3_000_000);
    assert_eq!(gap.run_start_ms, None, "the stretch began with it");
    let last = b
        .handle(&ev(LifecycleKind::Stop, 10_000, &cg, false))
        .unwrap();
    assert_eq!(last.run_start_ms, Some(1_000));
    assert_eq!(last.identity.tenant.as_deref(), Some("acme"));
    assert_eq!(last.resources.vcpu_alloc, 2);
    assert_eq!(last.resources.mem_alloc_bytes, 512 << 20);
}

#[test]
fn a_sandbox_gone_after_a_crash_is_metered_until_last_seen() {
    let root = tempfile::tempdir().unwrap();
    let ids = ids();
    let cg = root.path().join("vm-1");
    write(&cg, true, 1_000_000);
    let mut a = collector(ids.path());
    a.handle(&ev(LifecycleKind::Start, 1_000, &cg, false));
    write(&cg, true, 3_000_000);
    a.refresh(61_000);
    let carried = crash(&a);

    // Stopped, cgroup still there: counters are complete.
    write(&cg, false, 5_000_000);
    let out = collector(ids.path())
        .resume(carried.clone(), 0)
        .settle_carried();
    assert_eq!((out[0].start_ms, out[0].end_ms), (1_000, 61_000));
    assert_eq!(out[0].resources.cpu_usage_usec, 4_000_000);
    assert_eq!(out[0].flags, ["agent_restart", "missed_stop"]);

    // Cgroup removed: what was last read is what there is.
    fs::remove_dir_all(&cg).unwrap();
    let mut b = collector(ids.path()).resume(carried.clone(), 0);
    let out = b.settle_carried();
    assert_eq!(out[0].end_ms, 61_000);
    assert_eq!(out[0].resources.cpu_usage_usec, 2_000_000);
    assert!(out[0].flags.contains(&"stats_lost".to_string()));

    // The same when a new VM took the ID before the agent came back.
    write(&cg, true, 10);
    let mut b = collector(ids.path()).resume(carried, 0);
    let old = b
        .handle(&ev(LifecycleKind::Start, 90_000, &cg, true))
        .unwrap();
    assert_eq!((old.start_ms, old.end_ms), (1_000, 61_000));
    let new = b
        .handle(&ev(LifecycleKind::Stop, 91_000, &cg, false))
        .unwrap();
    assert_eq!(new.start_ms, 90_000);
    assert_eq!(new.run_start_ms, None);
}

#[test]
fn a_paused_sandbox_stays_paused_after_the_restart() {
    let root = tempfile::tempdir().unwrap();
    let ids = ids();
    let cg = root.path().join("vm-1");
    write(&cg, true, 0);
    let mut a = collector(ids.path());
    a.handle(&ev(LifecycleKind::Start, 0, &cg, false));
    a.handle(&ev(LifecycleKind::Pause, 1_000, &cg, false));
    let (_, carried) = a.shutdown(2_000);
    let mut b = collector(ids.path()).resume(carried, a.seq());
    b.handle(&ev(LifecycleKind::Start, 3_000, &cg, true));
    let after = b
        .handle(&ev(LifecycleKind::Resume, 8_000, &cg, false))
        .expect("it was still paused");
    assert_eq!(after.state, SandboxState::Paused);
    assert_eq!((after.start_ms, after.end_ms), (3_000, 8_000));
    assert_eq!(after.run_start_ms, Some(1_000));
}

#[test]
fn a_thawed_sandbox_runs_after_the_restart() {
    let root = tempfile::tempdir().unwrap();
    let ids = ids();
    let cg = root.path().join("vm-1");
    write(&cg, true, 0);
    let mut a = collector(ids.path());
    a.handle(&ev(LifecycleKind::Start, 0, &cg, false));
    fs::write(cg.join("cgroup.events"), "populated 1\nfrozen 1\n").unwrap();
    a.handle(&ev(LifecycleKind::Pause, 1_000, &cg, false));
    let (_, carried) = a.shutdown(2_000);
    write(&cg, true, 0);
    let mut b = collector(ids.path()).resume(carried, a.seq());
    b.handle(&ev(LifecycleKind::Start, 3_000, &cg, true));
    let i = b
        .handle(&ev(LifecycleKind::Stop, 8_000, &cg, false))
        .unwrap();
    assert_eq!(i.state, SandboxState::Running);
    assert_eq!(i.run_start_ms, None);
}

#[test]
fn long_intervals_roll_over_as_one_run() {
    let root = tempfile::tempdir().unwrap();
    let ids = ids();
    let cg = root.path().join("vm-1");
    write(&cg, true, 0);
    let mut a = collector(ids.path());
    a.handle(&ev(LifecycleKind::Start, 0, &cg, false));
    assert!(a.roll_over(3_599_999, 3_600_000).is_empty());
    write(&cg, true, 500);
    let one = a.roll_over(3_600_000, 3_600_000);
    assert_eq!((one[0].start_ms, one[0].end_ms), (0, 3_600_000));
    assert_eq!(one[0].run_start_ms, None);
    write(&cg, true, 900);
    let two = a.roll_over(7_200_000, 3_600_000);
    assert_eq!(two[0].run_start_ms, Some(0));
    assert_eq!(two[0].resources.cpu_usage_usec, 400);
    let end = a
        .handle(&ev(LifecycleKind::Pause, 7_300_000, &cg, false))
        .unwrap();
    assert_eq!(end.run_start_ms, Some(0));
    let paused = a
        .handle(&ev(LifecycleKind::Stop, 7_400_000, &cg, false))
        .unwrap();
    assert_eq!(paused.run_start_ms, None);
}

#[test]
fn events_dated_before_the_open_interval_do_not_overlap_it() {
    let root = tempfile::tempdir().unwrap();
    let ids = ids();
    let cg = root.path().join("vm-1");
    write(&cg, true, 0);
    let mut a = collector(ids.path());
    a.handle(&ev(LifecycleKind::Start, 10_000, &cg, false));
    let run = a
        .handle(&ev(LifecycleKind::Pause, 4_000, &cg, false))
        .unwrap();
    assert_eq!((run.start_ms, run.end_ms), (10_000, 10_000));
    let paused = a
        .handle(&ev(LifecycleKind::Resume, 12_000, &cg, false))
        .unwrap();
    assert_eq!((paused.start_ms, paused.end_ms), (10_000, 12_000));
}

#[test]
fn a_snapshot_outlives_a_vm_that_stopped_while_down() {
    let root = tempfile::tempdir().unwrap();
    let ids = ids();
    let cg = root.path().join("vm-1");
    let snap = root.path().join("snap.mem");
    fs::write(&snap, vec![1u8; 50_000]).unwrap();
    write(&cg, true, 0);
    let mut a = collector(ids.path());
    a.handle(&ev(LifecycleKind::Start, 0, &cg, false));
    let mut s = ev(LifecycleKind::Snapshot, 1_000, &cg, false);
    s.snapshot = Some(mvmeter_agent::snapshot::SnapshotRef {
        paths: vec![snap],
        bytes: None,
    });
    a.handle(&s);
    a.handle(&ev(LifecycleKind::Resume, 1_500, &cg, false));
    let (_, carried) = a.shutdown(2_000);
    write(&cg, false, 10);
    let mut b = collector(ids.path()).resume(carried, a.seq());
    assert_eq!(b.settle_carried().len(), 1);
    let held = b.shutdown(60_000).0;
    assert_eq!(held.len(), 1);
    assert_eq!((held[0].start_ms, held[0].end_ms), (2_000, 60_000));
    assert_eq!(held[0].state, SandboxState::Snapshotted);
    assert!(held[0].resources.snapshot_bytes >= 50_000);
    assert_eq!(held[0].identity.tenant.as_deref(), Some("acme"));
}

#[test]
fn missing_allocation_is_flagged() {
    let root = tempfile::tempdir().unwrap();
    let none = tempfile::tempdir().unwrap();
    let cg = root.path().join("vm-1");
    write(&cg, true, 0);
    let mut a = collector(none.path());
    a.handle(&ev(LifecycleKind::Start, 0, &cg, false));
    let i = a
        .handle(&ev(LifecycleKind::Stop, 1_000, &cg, false))
        .unwrap();
    assert_eq!(i.flags, ["alloc_unknown"]);
}

#[test]
fn a_resume_nobody_reported_is_seen_in_the_cpu() {
    let root = tempfile::tempdir().unwrap();
    let ids = ids();
    let cg = root.path().join("vm-1");
    let cpu = |user: u64, system: u64| {
        write(&cg, true, user + system);
        let t = format!(
            "usage_usec {}\nuser_usec {user}\nsystem_usec {system}\n",
            user + system
        );
        fs::write(cg.join("cpu.stat"), t).unwrap();
    };
    // 60 s down: the guest ran, or the VMM only wrote a snapshot.
    for (user, system, next) in [
        (50_000_000, 1_000_000, SandboxState::Running),
        (300_000, 9_000_000, SandboxState::Paused),
    ] {
        cpu(0, 0);
        let mut a = collector(ids.path());
        a.handle(&ev(LifecycleKind::Start, 0, &cg, false));
        a.handle(&ev(LifecycleKind::Pause, 1_000, &cg, false));
        let (_, carried) = a.shutdown(2_000);
        cpu(user, system);
        let mut b = collector(ids.path()).resume(carried, a.seq());
        let gap = b
            .handle(&ev(LifecycleKind::Start, 62_000, &cg, true))
            .unwrap();
        assert_eq!(gap.state, SandboxState::Paused, "resumed at some point");
        assert_eq!(
            gap.flags.contains(&"missed_resume".to_string()),
            next == SandboxState::Running
        );
        let (closed, _) = b.shutdown(70_000);
        assert_eq!(closed[0].state, next);
    }
}
