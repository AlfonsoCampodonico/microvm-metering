//! End-to-end: a fake jailer cgroup tree on a temp dir, driven the same way
//! the kernel would (directory create, `populated` flips, directory delete).

use std::{fs, path::Path, sync::mpsc, thread, time::Duration};

use mvmeter_agent::{
    firecracker::CgroupWatcher, Collector, LifecycleEvent, LifecycleKind, RuntimeAdapter,
};
use mvmeter_core::SandboxState;

fn write_cgroup(dir: &Path, populated: bool, usage_usec: u64) {
    fs::write(dir.join("cpu.stat"), format!("usage_usec {usage_usec}\n")).unwrap();
    fs::write(dir.join("memory.peak"), "1048576\n").unwrap();
    fs::write(
        dir.join("cgroup.events"),
        format!("populated {}\nfrozen 0\n", populated as u8),
    )
    .unwrap();
}

#[test]
fn start_and_stop_produce_one_exact_interval() {
    let root = tempfile::tempdir().unwrap();
    let ids = tempfile::tempdir().unwrap();
    fs::write(
        ids.path().join("vm-1.json"),
        r#"{"tenant":"acme","session":"sess-1","task":"t-1","vcpus":2,"mem_mib":512}"#,
    )
    .unwrap();

    let mut watcher = CgroupWatcher::new(root.path()).unwrap();
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        while let Ok(Some(ev)) = watcher.next_event() {
            if tx.send(ev).is_err() {
                break;
            }
        }
    });

    // Jailer creates the cgroup, then the VMM process enters it.
    let vm = root.path().join("vm-1");
    fs::create_dir(&vm).unwrap();
    write_cgroup(&vm, true, 1_000_000);
    let start = rx.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(start.kind, LifecycleKind::Start);
    assert!(!start.partial_start);

    let mut collector = Collector::new("node-a", "firecracker").with_identity_dir(ids.path());
    assert!(collector.handle(&start).is_none());

    thread::sleep(Duration::from_millis(50));
    // The VM burns 3 CPU-seconds, then the last process exits.
    write_cgroup(&vm, false, 4_000_000);
    let stop = rx.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(stop.kind, LifecycleKind::Stop);

    let interval = collector.handle(&stop).expect("stop closes the interval");
    assert_eq!(interval.sandbox_id, "vm-1");
    assert_eq!(interval.state, SandboxState::Running);
    assert_eq!(interval.resources.cpu_usage_usec, 3_000_000);
    assert_eq!(interval.resources.vcpu_alloc, 2);
    assert_eq!(interval.resources.mem_alloc_bytes, 512 * 1024 * 1024);
    assert_eq!(interval.resources.mem_peak_bytes, 1_048_576);
    assert_eq!(interval.identity.session.as_deref(), Some("sess-1"));
    assert!(interval.end_ms >= interval.start_ms + 50);
    assert!(interval.flags.is_empty());
    assert_eq!(collector.open_count(), 0);
}

#[test]
fn already_running_sandboxes_are_flagged_partial() {
    let root = tempfile::tempdir().unwrap();
    let vm = root.path().join("vm-early");
    fs::create_dir(&vm).unwrap();
    write_cgroup(&vm, true, 500);

    let mut watcher = CgroupWatcher::new(root.path()).unwrap();
    let ev = watcher.next_event().unwrap().unwrap();
    assert_eq!(ev.kind, LifecycleKind::Start);
    assert!(ev.partial_start);
}

#[test]
fn cgroup_removed_while_running_still_closes_interval() {
    let root = tempfile::tempdir().unwrap();
    let mut watcher = CgroupWatcher::new(root.path()).unwrap();
    let vm = root.path().join("vm-gone");
    fs::create_dir(&vm).unwrap();
    write_cgroup(&vm, true, 100);

    let mut collector = Collector::new("n", "firecracker");
    let start = watcher.next_event().unwrap().unwrap();
    collector.handle(&start);

    fs::remove_dir_all(&vm).unwrap();
    let stop = watcher.next_event().unwrap().unwrap();
    assert_eq!(stop.kind, LifecycleKind::Stop);
    let interval = collector.handle(&stop).unwrap();
    assert_eq!(interval.flags, ["alloc_unknown", "stats_lost"]);
}

#[test]
fn many_short_sandboxes_are_all_metered() {
    let root = tempfile::tempdir().unwrap();
    let mut watcher = CgroupWatcher::new(root.path()).unwrap();
    let mut collector = Collector::new("n", "firecracker");
    let n = 200;
    for i in 0..n {
        let vm = root.path().join(format!("vm-{i}"));
        fs::create_dir(&vm).unwrap();
        write_cgroup(&vm, true, 0);
        write_cgroup(&vm, false, 1_000 * (i + 1));
    }
    let mut closed = 0;
    while closed < n {
        let ev = watcher.next_event().unwrap().unwrap();
        if let Some(i) = collector.handle(&ev) {
            let idx: u64 = i.sandbox_id.trim_start_matches("vm-").parse().unwrap();
            assert_eq!(i.resources.cpu_usage_usec, 1_000 * (idx + 1));
            closed += 1;
        }
    }
    assert_eq!(collector.open_count(), 0);
}

#[test]
fn cgroup_freeze_is_reported_as_pause_and_resume() {
    let root = tempfile::tempdir().unwrap();
    let mut watcher = CgroupWatcher::new(root.path()).unwrap();
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        while let Ok(Some(ev)) = watcher.next_event() {
            if tx.send(ev).is_err() {
                break;
            }
        }
    });
    let next = || rx.recv_timeout(Duration::from_secs(5)).unwrap();
    let set = |vm: &Path, frozen: u8, populated: u8| {
        fs::write(
            vm.join("cgroup.events"),
            format!("populated {populated}\nfrozen {frozen}\n"),
        )
        .unwrap();
    };

    let vm = root.path().join("vm-f");
    fs::create_dir(&vm).unwrap();
    write_cgroup(&vm, true, 1_000);
    let mut collector = Collector::new("node-a", "firecracker");
    assert_eq!(next().kind, LifecycleKind::Start);

    set(&vm, 1, 1);
    let pause = next();
    assert_eq!(pause.kind, LifecycleKind::Pause);
    let running = {
        collector.handle(&LifecycleEvent {
            kind: LifecycleKind::Start,
            ..pause.clone()
        });
        collector
            .handle(&pause)
            .expect("pause closes the running interval")
    };
    assert_eq!(running.state, SandboxState::Running);

    set(&vm, 0, 1);
    let resume = next();
    assert_eq!(resume.kind, LifecycleKind::Resume);
    let paused = collector.handle(&resume).expect("resume closes the pause");
    assert_eq!(paused.state, SandboxState::Paused);

    set(&vm, 0, 0);
    assert_eq!(next().kind, LifecycleKind::Stop);
}

#[test]
fn rescan_finds_what_a_full_queue_dropped() {
    let root = tempfile::tempdir().unwrap();
    for id in ["stays", "stops", "goes"] {
        fs::create_dir(root.path().join(id)).unwrap();
        write_cgroup(&root.path().join(id), true, 0);
    }
    let mut w = CgroupWatcher::new(root.path()).unwrap();
    for _ in 0..3 {
        w.next_event().unwrap();
    }
    write_cgroup(&root.path().join("stops"), false, 10);
    fs::remove_dir_all(root.path().join("goes")).unwrap();
    fs::create_dir(root.path().join("new")).unwrap();
    write_cgroup(&root.path().join("new"), true, 10);
    w.rescan().unwrap();
    let got: Vec<_> = (0..3)
        .map(|_| w.next_event().unwrap().unwrap())
        .map(|e| (e.sandbox_id, e.kind, e.partial_start))
        .collect();
    assert_eq!(
        got,
        [
            ("goes".into(), LifecycleKind::Stop, false),
            ("stops".into(), LifecycleKind::Stop, false),
            ("new".to_string(), LifecycleKind::Start, true),
        ]
    );
}
