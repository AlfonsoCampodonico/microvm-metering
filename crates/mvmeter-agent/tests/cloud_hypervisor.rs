//! Drives the Cloud Hypervisor adapter with an event-monitor file written the
//! way the VMM writes it: pretty-printed JSON objects separated by blank lines.

use std::{
    fs::{self, OpenOptions},
    io::Write,
    path::Path,
    sync::mpsc,
    thread,
    time::Duration,
};

use mvmeter_agent::{
    cloud_hypervisor::EventMonitorWatcher, LifecycleEvent, LifecycleKind, RuntimeAdapter,
};

fn emit(file: &Path, secs: u64, source: &str, event: &str) {
    let mut f = OpenOptions::new().append(true).open(file).unwrap();
    let body = format!(
        "{{\n  \"timestamp\": {{\n    \"secs\": {secs},\n    \"nanos\": 0\n  }},\n  \"source\": \"{source}\",\n  \"event\": \"{event}\",\n  \"properties\": null\n}}\n\n"
    );
    // Split the write so the adapter sees a half object first.
    let (a, b) = body.split_at(body.len() / 2);
    f.write_all(a.as_bytes()).unwrap();
    f.flush().unwrap();
    f.write_all(b.as_bytes()).unwrap();
}

fn spawn(mut w: EventMonitorWatcher) -> mpsc::Receiver<LifecycleEvent> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        while let Ok(Some(ev)) = w.next_event() {
            if tx.send(ev).is_err() {
                break;
            }
        }
    });
    rx
}

#[test]
fn follows_a_vm_through_pause_snapshot_and_shutdown() {
    let dir = tempfile::tempdir().unwrap();
    let rx = spawn(EventMonitorWatcher::new(dir.path(), "/sys/fs/cgroup/ch").unwrap());
    let next = || rx.recv_timeout(Duration::from_secs(5)).unwrap();

    let file = dir.path().join("vm-ch.events");
    fs::write(&file, "").unwrap();
    emit(&file, 0, "vmm", "starting");
    emit(&file, 0, "vm", "booting");
    let start = next();
    assert_eq!(start.kind, LifecycleKind::Start);
    assert_eq!(start.sandbox_id, "vm-ch");
    assert_eq!(start.cgroup_path, Path::new("/sys/fs/cgroup/ch/vm-ch"));

    emit(&file, 0, "vm", "booted");
    emit(&file, 2, "vm", "pausing");
    emit(&file, 2, "vm", "paused");
    let pause = next();
    assert_eq!(pause.kind, LifecycleKind::Pause);
    // Offsets are anchored to wall-clock time, never in the future.
    assert!(pause.at_ms >= start.at_ms && pause.at_ms <= mvmeter_agent::now_ms());

    emit(&file, 3, "vm", "snapshotted");
    assert_eq!(next().kind, LifecycleKind::Snapshot);
    emit(&file, 4, "vm", "resumed");
    assert_eq!(next().kind, LifecycleKind::Resume);
    emit(&file, 5, "vm", "shutdown");
    assert_eq!(next().kind, LifecycleKind::Stop);
    emit(&file, 5, "vmm", "shutdown");
    assert!(rx.recv_timeout(Duration::from_millis(300)).is_err());
}

#[test]
fn restore_starts_paused_and_restart_reports_running_vms() {
    let dir = tempfile::tempdir().unwrap();
    // A VM that was already running, and one that already finished.
    let running = dir.path().join("live.events");
    fs::write(&running, "").unwrap();
    // A live VMM has its event file open.
    let _vmm = OpenOptions::new().append(true).open(&running).unwrap();
    emit(&running, 0, "vm", "booting");
    let done = dir.path().join("done.events");
    fs::write(&done, "").unwrap();
    emit(&done, 0, "vm", "booting");
    emit(&done, 1, "vm", "shutdown");

    let rx = spawn(EventMonitorWatcher::new(dir.path(), "/cg").unwrap());
    let next = || rx.recv_timeout(Duration::from_secs(5)).unwrap();
    let ev = next();
    assert_eq!(
        (ev.sandbox_id.as_str(), ev.kind),
        ("live", LifecycleKind::Start)
    );
    assert!(ev.partial_start);

    let restored = dir.path().join("rs.events");
    fs::write(&restored, "").unwrap();
    emit(&restored, 0, "vm", "restoring");
    emit(&restored, 1, "vm", "restored");
    assert_eq!(next().kind, LifecycleKind::Start);
    assert_eq!(next().kind, LifecycleKind::Pause);
    emit(&restored, 2, "vm", "resumed");
    assert_eq!(next().kind, LifecycleKind::Resume);

    // A new VMM reusing the ID truncates the file and starts over. The old
    // one never said it stopped.
    fs::write(&restored, "").unwrap();
    emit(&restored, 0, "vm", "booting");
    let old = next();
    assert_eq!(old.kind, LifecycleKind::Stop);
    let again = next();
    assert!(old.at_ms <= again.at_ms);
    assert_eq!(
        (again.sandbox_id.as_str(), again.kind),
        ("rs", LifecycleKind::Start)
    );
    assert!(rx.recv_timeout(Duration::from_millis(300)).is_err());
}

fn cgroup(dir: &Path, populated: bool) {
    fs::create_dir_all(dir).unwrap();
    fs::write(
        dir.join("cgroup.events"),
        format!("populated {}\nfrozen 0\n", populated as u8),
    )
    .unwrap();
}

#[test]
fn a_killed_vmm_stops_when_its_cgroup_empties() {
    let dir = tempfile::tempdir().unwrap();
    let cg = tempfile::tempdir().unwrap();
    let rx = spawn(EventMonitorWatcher::new(dir.path(), cg.path()).unwrap());
    let next = || rx.recv_timeout(Duration::from_secs(5)).unwrap();
    for (id, remove) in [("emptied", false), ("removed", true)] {
        let file = dir.path().join(format!("{id}.events"));
        fs::write(&file, "").unwrap();
        emit(&file, 0, "vm", "booting");
        assert_eq!(next().kind, LifecycleKind::Start);
        // Empty until the orchestrator puts the VMM in: not a stop.
        cgroup(&cg.path().join(id), false);
        assert!(rx.recv_timeout(Duration::from_millis(200)).is_err());
        cgroup(&cg.path().join(id), true);
        assert!(rx.recv_timeout(Duration::from_millis(200)).is_err());
        if remove {
            fs::remove_dir_all(cg.path().join(id)).unwrap();
        } else {
            cgroup(&cg.path().join(id), false);
        }
        let stop = next();
        assert_eq!(
            (stop.sandbox_id.as_str(), stop.kind),
            (id, LifecycleKind::Stop)
        );
        // Exactly one, even if the file says it too.
        emit(&file, 9, "vmm", "shutdown");
        assert!(rx.recv_timeout(Duration::from_millis(200)).is_err());
    }
}

#[test]
fn a_vmm_that_died_before_the_agent_started_is_not_metered() {
    let dir = tempfile::tempdir().unwrap();
    let cg = tempfile::tempdir().unwrap();
    for (id, alive) in [("dead", false), ("live", true)] {
        let file = dir.path().join(format!("{id}.events"));
        fs::write(&file, "").unwrap();
        emit(&file, 0, "vm", "booting");
        cgroup(&cg.path().join(id), alive);
    }
    let rx = spawn(EventMonitorWatcher::new(dir.path(), cg.path()).unwrap());
    let ev = rx.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(ev.sandbox_id, "live");
    cgroup(&cg.path().join("live"), false);
    let ev = rx.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(
        (ev.sandbox_id.as_str(), ev.kind),
        ("live", LifecycleKind::Stop)
    );
}

#[test]
fn a_vmm_whose_cgroup_is_gone_is_alive_only_if_it_has_its_event_file_open() {
    use std::os::unix::fs::symlink;
    let dir = tempfile::tempdir().unwrap();
    let cg = tempfile::tempdir().unwrap();
    for id in ["dead", "live"] {
        let file = dir.path().join(format!("{id}.events"));
        fs::write(&file, "").unwrap();
        emit(&file, 0, "vm", "booting");
    }
    let started = |proc: &Path| {
        let mut w =
            EventMonitorWatcher::with_proc_root(dir.path(), cg.path(), proc.to_path_buf()).unwrap();
        // Something after the startup scan, so there is always an event.
        let end = dir.path().join("zz.events");
        fs::write(&end, "").unwrap();
        emit(&end, 0, "vm", "booting");
        let mut ids = vec![];
        loop {
            let ev = w.next_event().unwrap().unwrap();
            if ev.sandbox_id == "zz" {
                fs::remove_file(&end).unwrap();
                return ids;
            }
            ids.push(ev.sandbox_id);
        }
    };

    // The host's /proc: every process can be looked at.
    let proc = tempfile::tempdir().unwrap();
    let p = proc.path();
    for d in ["self/ns", "7/fd", "7/fdinfo", "8/fd", "8/fdinfo"] {
        fs::create_dir_all(p.join(d)).unwrap();
    }
    symlink("pid:[4026531836]", p.join("self/ns/pid")).unwrap();
    symlink(dir.path().join("live.events"), p.join("7/fd/3")).unwrap();
    fs::write(p.join("7/fdinfo/3"), "pos:\t0\nflags:\t0100001\n").unwrap();
    // Reading it (a log shipper) is not writing it.
    symlink(dir.path().join("dead.events"), p.join("8/fd/3")).unwrap();
    fs::write(p.join("8/fdinfo/3"), "pos:\t0\nflags:\t0100000\n").unwrap();
    assert_eq!(started(p), ["live"]);

    // Another PID namespace: only a reboot since says they are gone.
    let proc = tempfile::tempdir().unwrap();
    let p = proc.path();
    fs::create_dir_all(p.join("self/ns")).unwrap();
    symlink("pid:[4026532000]", p.join("self/ns/pid")).unwrap();
    fs::write(p.join("stat"), "cpu 1 2\nbtime 1000\n").unwrap();
    assert_eq!(started(p), ["dead", "live"]);
    let later = mvmeter_agent::now_ms() / 1000 + 60;
    fs::write(p.join("stat"), format!("cpu 1 2\nbtime {later}\n")).unwrap();
    assert!(started(p).is_empty());
}
