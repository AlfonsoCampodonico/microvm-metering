//! The agent binary on a fake cgroup tree: SIGTERM flushes open intervals
//! and writes the checkpoint; the next run meters the gap from it.

use std::{
    fs,
    path::Path,
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};

use mvmeter_core::UsageInterval;

fn write(cg: &Path, populated: bool, usage_usec: u64) {
    fs::write(cg.join("cpu.stat"), format!("usage_usec {usage_usec}\n")).unwrap();
    fs::write(
        cg.join("cgroup.events"),
        format!("populated {}\nfrozen 0\n", populated as u8),
    )
    .unwrap();
}

fn agent(root: &Path, ledger: &Path) -> Child {
    Command::new(env!("CARGO_BIN_EXE_mvmeter-agent"))
        .args(["--runtimes", "firecracker", "--event-socket", "none"])
        .arg("--cgroup-root")
        .arg(root)
        .arg("--ledger")
        .arg(ledger)
        .args(["--node", "n"])
        .stderr(Stdio::null())
        .spawn()
        .unwrap()
}

fn term(mut child: Child) {
    // Let the agent finish its startup scan first.
    thread::sleep(Duration::from_millis(300));
    unsafe { libc::kill(child.id() as i32, libc::SIGTERM) };
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            assert!(status.success(), "agent exited with {status}");
            return;
        }
        assert!(Instant::now() < deadline, "agent ignored SIGTERM");
        thread::sleep(Duration::from_millis(20));
    }
}

fn read(ledger: &Path) -> Vec<UsageInterval> {
    fs::read_to_string(ledger)
        .unwrap_or_default()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

#[test]
fn sigterm_flushes_and_restart_meters_the_gap() {
    let root = tempfile::tempdir().unwrap();
    let state = tempfile::tempdir().unwrap();
    let ledger = state.path().join("intervals.jsonl");
    let checkpoint = state.path().join("intervals.jsonl.open.json");
    let cg = root.path().join("vm-1");
    fs::create_dir(&cg).unwrap();
    write(&cg, true, 1_000);

    term(agent(root.path(), &ledger));
    let first = read(&ledger);
    assert_eq!(first.len(), 1);
    assert!(first[0].flags.contains(&"agent_shutdown".to_string()));
    assert!(checkpoint.exists(), "checkpoint written on SIGTERM");

    write(&cg, true, 51_000);
    term(agent(root.path(), &ledger));
    let all = read(&ledger);
    let gap = all
        .iter()
        .find(|i| i.flags.contains(&"agent_restart".to_string()))
        .expect("gap interval");
    assert_eq!(gap.start_ms, first[0].end_ms);
    assert_eq!(gap.resources.cpu_usage_usec, 50_000);
    // first, gap, and the second run's own interval, flushed on SIGTERM.
    assert_eq!(all.len(), 3);
    assert!(checkpoint.exists());
}
