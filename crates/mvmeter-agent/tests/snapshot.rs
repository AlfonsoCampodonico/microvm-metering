//! Snapshot storage: metered from the snapshot until it is restored,
//! discarded or deleted, across the VMM exiting and the agent restarting.

use std::{fs, path::Path};

use mvmeter_agent::{snapshot::SnapshotRef, Collector, LifecycleEvent, LifecycleKind};
use mvmeter_core::{PriceModel, RateCard, SandboxState, UsageInterval};

fn write(cg: &Path, populated: bool, usage_usec: u64) {
    fs::create_dir_all(cg).unwrap();
    fs::write(cg.join("cpu.stat"), format!("usage_usec {usage_usec}\n")).unwrap();
    fs::write(
        cg.join("cgroup.events"),
        format!("populated {}\nfrozen 0\n", populated as u8),
    )
    .unwrap();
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

fn snap(at_ms: u64, cg: &Path, r: SnapshotRef) -> LifecycleEvent {
    LifecycleEvent {
        snapshot: Some(r),
        ..ev(LifecycleKind::Snapshot, at_ms, cg)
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

fn assert_continuous(is: &[UsageInterval]) {
    for w in is.windows(2) {
        assert_eq!(w[0].end_ms, w[1].start_ms, "{:?} then {:?}", w[0], w[1]);
    }
}

/// $1 per GB-second of snapshot, nothing else, to read costs off directly.
fn model() -> PriceModel {
    PriceModel::from(RateCard {
        node_type: "t".into(),
        vcpu_second: 0.0,
        gib_second: 0.0,
        gb_month_stored: 0.0,
        gb_egress: 0.0,
        snapshot_gb_month: Some(30.0 * 86_400.0),
        object_gb_month: None,
    })
}

#[test]
fn snapshot_outlives_its_vmm_and_ends_when_deleted() {
    let root = tempfile::tempdir().unwrap();
    let ids = ids();
    let cg = root.path().join("vm-1");
    let store = root.path().join("snap/vm-1");
    fs::create_dir_all(&store).unwrap();
    fs::write(store.join("mem"), vec![7u8; 2_000_000]).unwrap();
    fs::write(store.join("vmstate"), vec![7u8; 10_000]).unwrap();

    let mut c = collector(ids.path());
    let mut out = Vec::new();
    write(&cg, true, 0);
    out.extend(c.handle(&ev(LifecycleKind::Start, 1_000, &cg)));
    out.extend(c.handle(&ev(LifecycleKind::Pause, 2_000, &cg)));
    out.extend(c.handle(&snap(
        3_000,
        &cg,
        SnapshotRef {
            paths: vec![store.clone()],
            bytes: None,
        },
    )));
    assert!(c.watching_snapshots());
    // The orchestrator kills the VMM; the snapshot stays on disk.
    write(&cg, false, 400_000);
    out.extend(c.handle(&ev(LifecycleKind::Stop, 3_500, &cg)));
    fs::remove_dir_all(&cg).unwrap();
    assert_eq!(c.open_count(), 1, "the snapshot is still metered");
    assert!(c.check_snapshots(10_000).is_empty(), "still on disk");

    // Restored into a new VMM under the same ID, much later.
    write(&cg, true, 0);
    out.extend(c.handle(&ev(LifecycleKind::Start, 20_000, &cg)));
    // The orchestrator deletes the snapshot once the restore is done.
    fs::remove_dir_all(&store).unwrap();
    write(&cg, true, 1_000_000);
    out.extend(c.check_snapshots(30_000));
    assert!(!c.watching_snapshots());
    write(&cg, false, 1_500_000);
    out.extend(c.handle(&ev(LifecycleKind::Stop, 40_000, &cg)));
    assert_eq!(c.open_count(), 0);

    let span: Vec<_> = out
        .iter()
        .map(|i| (i.state, i.start_ms, i.end_ms))
        .collect();
    use SandboxState::*;
    assert_eq!(
        span,
        vec![
            (Running, 1_000, 2_000),
            (Paused, 2_000, 3_000),
            (Snapshotted, 3_000, 3_500),
            (Snapshotted, 3_500, 20_000),
            (Running, 20_000, 30_000),
            (Running, 30_000, 40_000),
        ]
    );
    assert_continuous(&out);
    let held: Vec<u64> = out.iter().map(|i| i.resources.snapshot_bytes).collect();
    assert_eq!(held[..2], [0, 0]);
    assert!(
        held[2] >= 2_010_000,
        "allocated size of mem + vmstate: {held:?}"
    );
    assert_eq!(held[2..5], [held[2]; 3]);
    assert_eq!(held[5], 0, "deleted: no longer paid for");

    // The interval after the VMM exited meters only the snapshot.
    let gone = &out[3];
    assert!(gone.flags.contains(&"vmm_exited".to_string()));
    assert_eq!(gone.resources.vcpu_alloc, 0);
    assert_eq!(gone.resources.cpu_usage_usec, 0);
    assert!(!gone.flags.contains(&"stats_lost".to_string()));
    assert_eq!(gone.identity.session.as_deref(), Some("s-1"));
    // CPU of both VMMs, each counted once.
    let cpu: u64 = out.iter().map(|i| i.resources.cpu_usage_usec).sum();
    assert_eq!(cpu, 400_000 + 1_500_000);

    // One session, one line: snapshot cost from 3 s to 30 s.
    let cost: f64 = model().price_all(&out).iter().map(|c| c.snapshot).sum();
    let gb = held[2] as f64 / 1e9;
    assert!((cost - gb * 27.0).abs() < 1e-9, "{cost}");
}

#[test]
fn reported_size_is_held_until_discard() {
    let root = tempfile::tempdir().unwrap();
    let ids = ids();
    let cg = root.path().join("vm-1");
    let mut c = collector(ids.path());
    write(&cg, true, 0);
    assert!(c.handle(&ev(LifecycleKind::Start, 0, &cg)).is_none());
    c.handle(&ev(LifecycleKind::Pause, 1_000, &cg)).unwrap();
    // Uploaded to object storage: the agent only gets a size.
    c.handle(&snap(
        2_000,
        &cg,
        SnapshotRef {
            paths: vec![],
            bytes: Some(5_000_000_000),
        },
    ))
    .unwrap();
    assert!(!c.watching_snapshots(), "nothing to watch on disk");
    write(&cg, false, 0);
    let vmm = c.handle(&ev(LifecycleKind::Stop, 2_100, &cg)).unwrap();
    assert_eq!(vmm.resources.snapshot_object_bytes, 5_000_000_000);
    fs::remove_dir_all(&cg).unwrap();

    let held = c.handle(&ev(LifecycleKind::Discard, 9_000, &cg)).unwrap();
    assert_eq!((held.start_ms, held.end_ms), (2_100, 9_000));
    assert_eq!(held.state, SandboxState::Snapshotted);
    assert_eq!(held.resources.snapshot_object_bytes, 5_000_000_000);
    assert_eq!(c.open_count(), 0);
    let cost = model().price(&held, false);
    assert!((cost.snapshot - 5.0 * 6.9).abs() < 1e-9);
}

#[test]
fn restore_releases_a_reported_snapshot() {
    let root = tempfile::tempdir().unwrap();
    let ids = ids();
    let cg = root.path().join("vm-1");
    let mut c = collector(ids.path());
    write(&cg, true, 0);
    c.handle(&ev(LifecycleKind::Start, 0, &cg));
    c.handle(&snap(
        1_000,
        &cg,
        SnapshotRef {
            paths: vec![],
            bytes: Some(1_000),
        },
    ));
    write(&cg, false, 0);
    c.handle(&ev(LifecycleKind::Stop, 1_500, &cg)).unwrap();
    fs::remove_dir_all(&cg).unwrap();
    write(&cg, true, 0);
    let held = c.handle(&ev(LifecycleKind::Start, 4_000, &cg)).unwrap();
    assert_eq!((held.start_ms, held.end_ms), (1_500, 4_000));
    assert_eq!(held.resources.snapshot_object_bytes, 1_000);
    write(&cg, false, 0);
    let run = c.handle(&ev(LifecycleKind::Stop, 5_000, &cg)).unwrap();
    assert_eq!(run.resources.snapshot_bytes, 0);
    assert_eq!(c.open_count(), 0, "nothing left held");
}

#[test]
fn snapshot_without_a_location_is_flagged_and_ends_with_the_vmm() {
    let root = tempfile::tempdir().unwrap();
    let ids = ids();
    let cg = root.path().join("vm-1");
    let mut c = collector(ids.path());
    write(&cg, true, 0);
    c.handle(&ev(LifecycleKind::Start, 0, &cg));
    c.handle(&ev(LifecycleKind::Snapshot, 1_000, &cg));
    write(&cg, false, 0);
    let i = c.handle(&ev(LifecycleKind::Stop, 2_000, &cg)).unwrap();
    assert_eq!(i.state, SandboxState::Snapshotted);
    assert!(i.flags.contains(&"snapshot_size_unknown".to_string()));
    assert_eq!(c.open_count(), 0);
}

#[test]
fn sidecar_snapshot_paths_are_used() {
    let root = tempfile::tempdir().unwrap();
    let ids = tempfile::tempdir().unwrap();
    let store = root.path().join("snap");
    fs::create_dir_all(&store).unwrap();
    fs::write(store.join("mem"), vec![1u8; 100_000]).unwrap();
    fs::write(
        ids.path().join("vm-1.json"),
        format!(r#"{{"snapshot_paths":["{}"]}}"#, store.display()),
    )
    .unwrap();
    let cg = root.path().join("vm-1");
    let mut c = collector(ids.path());
    write(&cg, true, 0);
    c.handle(&ev(LifecycleKind::Start, 0, &cg));
    c.handle(&ev(LifecycleKind::Snapshot, 1_000, &cg));
    assert!(c.watching_snapshots());
    write(&cg, false, 0);
    let i = c.handle(&ev(LifecycleKind::Stop, 2_000, &cg)).unwrap();
    assert!(i.resources.snapshot_bytes >= 100_000);
    assert_eq!(c.open_count(), 1);
}

#[test]
fn snapshot_is_metered_across_an_agent_restart() {
    let root = tempfile::tempdir().unwrap();
    let ids = ids();
    let cg = root.path().join("vm-1");
    let mut a = collector(ids.path());
    write(&cg, true, 0);
    a.handle(&ev(LifecycleKind::Start, 0, &cg));
    a.handle(&snap(
        1_000,
        &cg,
        SnapshotRef {
            paths: vec![],
            bytes: Some(3_000),
        },
    ));
    write(&cg, false, 0);
    a.handle(&ev(LifecycleKind::Stop, 1_500, &cg)).unwrap();
    fs::remove_dir_all(&cg).unwrap();

    let (closed, carried) = a.shutdown(5_000);
    assert_eq!(closed.len(), 1);
    assert_eq!((closed[0].start_ms, closed[0].end_ms), (1_500, 5_000));
    assert_eq!(closed[0].resources.snapshot_object_bytes, 3_000);
    assert_eq!(carried.len(), 1);
    assert!(carried[0].vmm_exited);
    // Through the checkpoint file format.
    let carried: Vec<mvmeter_agent::checkpoint::Carried> =
        serde_json::from_str(&serde_json::to_string(&carried).unwrap()).unwrap();

    let mut b = collector(ids.path()).resume(carried, a.seq());
    let gap = b.settle_carried();
    assert_eq!(gap.len(), 1);
    assert_eq!(gap[0].start_ms, 5_000);
    assert_eq!(gap[0].state, SandboxState::Snapshotted);
    assert_eq!(gap[0].resources.snapshot_object_bytes, 3_000);
    assert!(gap[0].flags.contains(&"agent_restart".to_string()));
    assert_eq!(b.open_count(), 1, "still held: metering goes on");
    let end = b
        .handle(&ev(LifecycleKind::Discard, u64::MAX / 2, &cg))
        .unwrap();
    assert_eq!(end.start_ms, gap[0].end_ms);
    assert_eq!(end.resources.snapshot_object_bytes, 3_000);
}

#[test]
fn restore_while_the_agent_was_down_closes_the_carried_snapshot() {
    let root = tempfile::tempdir().unwrap();
    let ids = ids();
    let cg = root.path().join("vm-1");
    let mut a = collector(ids.path());
    write(&cg, true, 0);
    a.handle(&ev(LifecycleKind::Start, 0, &cg));
    a.handle(&snap(
        1_000,
        &cg,
        SnapshotRef {
            paths: vec![],
            bytes: Some(3_000),
        },
    ));
    write(&cg, false, 0);
    a.handle(&ev(LifecycleKind::Stop, 1_500, &cg)).unwrap();
    fs::remove_dir_all(&cg).unwrap();
    let (_, carried) = a.shutdown(5_000);

    // Restored before the agent came back: the new VMM shows up running.
    write(&cg, true, 200_000);
    let mut b = collector(ids.path()).resume(carried, a.seq());
    let gap = b
        .handle(&LifecycleEvent {
            partial_start: true,
            ..ev(LifecycleKind::Start, 8_000, &cg)
        })
        .unwrap();
    assert_eq!((gap.start_ms, gap.end_ms), (5_000, 8_000));
    assert_eq!(gap.resources.snapshot_object_bytes, 3_000);
    assert!(b.settle_carried().is_empty());
    write(&cg, false, 300_000);
    let run = b.handle(&ev(LifecycleKind::Stop, 9_000, &cg)).unwrap();
    assert_eq!(run.start_ms, 8_000);
    assert_eq!(run.state, SandboxState::Running);
    assert_eq!(
        run.resources.snapshot_object_bytes, 0,
        "the restore consumed it"
    );
}

/// The orchestrator in mind: hibernate writes `snap.mem` and `snap.state`
/// beside the sandbox and kills Firecracker; ten minutes later the snapshot
/// is uploaded to object storage too; a wake under the same ID deletes the
/// files and the uploaded copy.
#[test]
fn hibernation_on_the_node_then_uploaded_then_woken() {
    let root = tempfile::tempdir().unwrap();
    let ids = ids();
    let cg = root.path().join("vm-1");
    let run = root.path().join("runs/vm-1/snap");
    fs::create_dir_all(&run).unwrap();
    let files = vec![run.join("snap.mem"), run.join("snap.state")];
    fs::write(&files[0], vec![3u8; 1_000_000]).unwrap();
    fs::write(&files[1], vec![3u8; 20_000]).unwrap();

    let mut c = collector(ids.path());
    let mut out = Vec::new();
    write(&cg, true, 0);
    out.extend(c.handle(&ev(LifecycleKind::Start, 0, &cg)));
    out.extend(c.handle(&ev(LifecycleKind::Pause, 1_000, &cg)));
    out.extend(c.handle(&snap(
        2_000,
        &cg,
        SnapshotRef {
            paths: files.clone(),
            bytes: None,
        },
    )));
    write(&cg, false, 0);
    out.extend(c.handle(&ev(LifecycleKind::Stop, 2_100, &cg)));
    fs::remove_dir_all(&cg).unwrap();
    // Uploaded after 600 s: 400 kB of new compressed chunks.
    out.extend(c.handle(&snap(
        602_100,
        &cg,
        SnapshotRef {
            paths: vec![],
            bytes: Some(400_000),
        },
    )));
    // Woken under the same ID: the new VMM's start ends the uploaded copy,
    // and the files go when the wake has loaded them.
    write(&cg, true, 0);
    out.extend(c.handle(&ev(LifecycleKind::Start, 900_000, &cg)));
    for f in &files {
        fs::remove_file(f).unwrap();
    }
    out.extend(c.check_snapshots(900_030));
    assert!(!c.watching_snapshots());
    write(&cg, false, 0);
    out.extend(c.handle(&ev(LifecycleKind::Stop, 1_000_000, &cg)));
    assert_eq!(c.open_count(), 0);

    assert_continuous(&out);
    let rows: Vec<_> = out
        .iter()
        .map(|i| {
            (
                i.state,
                i.start_ms,
                i.end_ms,
                i.resources.snapshot_bytes > 0,
                i.resources.snapshot_object_bytes,
            )
        })
        .collect();
    use SandboxState::*;
    assert_eq!(
        rows,
        vec![
            (Running, 0, 1_000, false, 0),
            (Paused, 1_000, 2_000, false, 0),
            (Snapshotted, 2_000, 2_100, true, 0),
            (Snapshotted, 2_100, 602_100, true, 0),
            (Snapshotted, 602_100, 900_000, true, 400_000),
            (Running, 900_000, 900_030, true, 0),
            (Running, 900_030, 1_000_000, false, 0),
        ]
    );
}

#[test]
fn a_checkpoint_with_no_vm_is_metered_on_its_own() {
    let root = tempfile::tempdir().unwrap();
    let ids = tempfile::tempdir().unwrap();
    fs::write(ids.path().join("ckpt-7.json"), r#"{"tenant":"acme"}"#).unwrap();
    let dir = root.path().join("checkpoints/ckpt-7");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("snap.mem"), vec![1u8; 50_000]).unwrap();
    let mut c = collector(ids.path());
    let at = |kind, at_ms, r: Option<SnapshotRef>| LifecycleEvent {
        sandbox_id: "ckpt-7".into(),
        snapshot: r,
        ..ev(kind, at_ms, &root.path().join("none"))
    };
    assert!(c
        .handle(&at(
            LifecycleKind::Snapshot,
            1_000,
            Some(SnapshotRef {
                paths: vec![dir.clone()],
                bytes: None
            })
        ))
        .is_none());
    assert_eq!(c.open_count(), 1);
    // Uploaded; later deleted everywhere when its retention runs out.
    let local = c
        .handle(&at(
            LifecycleKind::Snapshot,
            5_000,
            Some(SnapshotRef {
                paths: vec![],
                bytes: Some(20_000),
            }),
        ))
        .unwrap();
    assert_eq!((local.start_ms, local.end_ms), (1_000, 5_000));
    assert_eq!(local.identity.tenant.as_deref(), Some("acme"));
    assert_eq!(local.resources.snapshot_object_bytes, 0);
    let both = c.handle(&at(LifecycleKind::Discard, 9_000, None)).unwrap();
    assert_eq!((both.start_ms, both.end_ms), (5_000, 9_000));
    assert_eq!(both.resources.snapshot_object_bytes, 20_000);
    assert!(both.resources.snapshot_bytes >= 50_000);
    assert_eq!(c.open_count(), 0);
}

#[test]
fn object_storage_is_priced_at_its_own_rate() {
    let root = tempfile::tempdir().unwrap();
    let ids = ids();
    let cg = root.path().join("vm-1");
    let mut c = collector(ids.path());
    write(&cg, true, 0);
    c.handle(&ev(LifecycleKind::Start, 0, &cg));
    c.handle(&snap(
        0,
        &cg,
        SnapshotRef {
            paths: vec![],
            bytes: Some(1_000_000_000),
        },
    ));
    write(&cg, false, 0);
    c.handle(&ev(LifecycleKind::Stop, 0, &cg));
    let held = c.handle(&ev(LifecycleKind::Discard, 10_000, &cg)).unwrap();
    let mut m = model();
    m.default.object_gb_month = Some(0.5 * 30.0 * 86_400.0); // $0.5 per GB-second
    assert!((m.price(&held, false).snapshot - 5.0).abs() < 1e-9);
}

fn report(at_ms: u64, cg: &Path, bytes: u64) -> LifecycleEvent {
    snap(
        at_ms,
        cg,
        SnapshotRef {
            paths: vec![],
            bytes: Some(bytes),
        },
    )
}

#[test]
fn a_size_report_leaves_a_running_vm_running() {
    let root = tempfile::tempdir().unwrap();
    let ids = ids();
    let cg = root.path().join("vm-1");
    let mem = root.path().join("mem");
    fs::write(&mem, vec![1u8; 100_000]).unwrap();
    let mut c = collector(ids.path());
    write(&cg, true, 0);
    c.handle(&ev(LifecycleKind::Start, 0, &cg));
    c.handle(&ev(LifecycleKind::Pause, 1_000, &cg));
    c.handle(&snap(
        2_000,
        &cg,
        SnapshotRef {
            paths: vec![mem],
            bytes: None,
        },
    ));
    c.handle(&ev(LifecycleKind::Resume, 3_000, &cg));
    // The upload finishes after the VM went on, then that copy is deleted.
    let before = c.handle(&report(4_000, &cg, 5_000)).unwrap();
    assert_eq!(before.resources.snapshot_object_bytes, 0);
    assert!(c.handle(&report(4_500, &cg, 5_000)).is_none(), "no news");
    let during = c.handle(&report(5_000, &cg, 0)).unwrap();
    assert_eq!(during.resources.snapshot_object_bytes, 5_000);
    // Deleting a copy does not make a paused VM a snapshotted one either.
    c.handle(&ev(LifecycleKind::Pause, 6_000, &cg)).unwrap();
    assert!(c.handle(&report(6_500, &cg, 0)).is_none());
    write(&cg, false, 0);
    let paused = c.handle(&ev(LifecycleKind::Stop, 7_000, &cg)).unwrap();
    assert_eq!(before.state, SandboxState::Running);
    assert_eq!(during.state, SandboxState::Running);
    assert_eq!(during.run_start_ms, Some(3_000), "one stretch");
    assert_eq!(paused.state, SandboxState::Paused);
    assert_eq!((paused.start_ms, paused.end_ms), (6_000, 7_000));
}

#[test]
fn a_new_vmm_seen_after_a_restart_releases_the_uploaded_copy() {
    let root = tempfile::tempdir().unwrap();
    let ids = ids();
    let cg = root.path().join("vm-1");
    write(&cg, true, 0);
    let mut a = collector(ids.path());
    a.handle(&ev(LifecycleKind::Start, 0, &cg));
    a.handle(&ev(LifecycleKind::Pause, 500, &cg));
    a.handle(&report(1_000, &cg, 5_000)).unwrap();
    let (_, carried) = a.shutdown(2_000);
    let partial = |at_ms| LifecycleEvent {
        partial_start: true,
        ..ev(LifecycleKind::Start, at_ms, &cg)
    };

    // The same VMM still holds it.
    let mut b = collector(ids.path()).resume(carried.clone(), a.seq());
    b.handle(&partial(3_000)).unwrap();
    let (closed, _) = b.shutdown(4_000);
    assert_eq!(closed[0].resources.snapshot_object_bytes, 5_000);

    // Killed and restored under the same ID while the agent was down.
    fs::rename(&cg, root.path().join("old")).unwrap();
    write(&cg, true, 0);
    let mut b = collector(ids.path()).resume(carried, a.seq());
    b.handle(&partial(3_000));
    write(&cg, false, 0);
    let run = b.handle(&ev(LifecycleKind::Stop, 4_000, &cg)).unwrap();
    assert_eq!(run.state, SandboxState::Running);
    assert_eq!(run.resources.snapshot_object_bytes, 0);
    assert_eq!(b.open_count(), 0, "nothing left held");
}

#[test]
fn a_resized_snapshot_gets_a_new_interval() {
    let root = tempfile::tempdir().unwrap();
    let ids = ids();
    let cg = root.path().join("vm-1");
    let (full, diff) = (root.path().join("full"), root.path().join("diff"));
    fs::write(&full, vec![1u8; 4_000_000]).unwrap();
    fs::write(&diff, vec![1u8; 100_000]).unwrap();
    let mut c = collector(ids.path());
    c.handle(&snap(
        0,
        &cg,
        SnapshotRef {
            paths: vec![full.clone(), diff.clone()],
            bytes: None,
        },
    ));
    assert!(c.check_snapshots(30_000).is_empty(), "same size");
    fs::remove_file(&full).unwrap();
    let big = c.check_snapshots(60_000);
    assert_eq!(big.len(), 1);
    assert!(big[0].resources.snapshot_bytes >= 4_100_000);
    fs::remove_file(&diff).unwrap();
    let small = c.check_snapshots(90_000);
    assert_eq!((small[0].start_ms, small[0].end_ms), (60_000, 90_000));
    let left = small[0].resources.snapshot_bytes;
    assert!((100_000..1_000_000).contains(&left), "{left}");
    assert_eq!(small[0].run_start_ms, Some(0));
    assert_eq!(c.open_count(), 0);
}

#[test]
fn a_snapshot_reported_before_it_is_written_is_priced() {
    let root = tempfile::tempdir().unwrap();
    let ids = ids();
    let cg = root.path().join("vm-1");
    let late = root.path().join("late");
    let mut c = collector(ids.path());
    write(&cg, true, 0);
    c.handle(&ev(LifecycleKind::Start, 0, &cg));
    let r = SnapshotRef {
        paths: vec![late.clone()],
        bytes: None,
    };
    c.handle(&snap(1_000, &cg, r.clone())).unwrap();
    assert!(c.check_snapshots(30_000).is_empty());
    fs::write(&late, vec![1u8; 1_000_000]).unwrap();
    assert!(c.check_snapshots(60_000).is_empty());
    write(&cg, false, 0);
    let i = c.handle(&ev(LifecycleKind::Stop, 70_000, &cg)).unwrap();
    assert!(i.resources.snapshot_bytes >= 1_000_000);
    assert!(i.flags.is_empty(), "{:?}", i.flags);
    assert_eq!(c.open_count(), 1, "outlives the VMM");

    // Never written: given up after a few minutes.
    fs::remove_file(&late).unwrap();
    let mut c = collector(ids.path());
    c.handle(&snap(0, &cg, r));
    assert_eq!(c.open_count(), 1);
    let ended: Vec<_> = (1..=20)
        .flat_map(|n| c.check_snapshots(n * 30_000))
        .collect();
    assert_eq!(ended.len(), 1);
    assert!(ended[0].end_ms <= 300_000);
    assert!(ended[0]
        .flags
        .contains(&"snapshot_size_unknown".to_string()));
    assert_eq!(c.open_count(), 0);
}
