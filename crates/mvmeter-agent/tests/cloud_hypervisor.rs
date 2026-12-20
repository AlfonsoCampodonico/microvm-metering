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

    // A new VMM reusing the ID truncates the file and starts over.
    fs::write(&restored, "").unwrap();
    emit(&restored, 0, "vm", "booting");
    let again = next();
    assert_eq!(
        (again.sandbox_id.as_str(), again.kind),
        ("rs", LifecycleKind::Start)
    );
    assert!(rx.recv_timeout(Duration::from_millis(300)).is_err());
}
