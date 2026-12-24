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

/// Wait until `done`, or fail.
fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !done() {
        assert!(Instant::now() < deadline, "timed out: {what}");
        thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn sigkill_and_a_failed_start_lose_nothing() {
    let root = tempfile::tempdir().unwrap();
    let state = tempfile::tempdir().unwrap();
    let ledger = state.path().join("intervals.jsonl");
    let checkpoint = state.path().join("intervals.jsonl.open.json");
    let cg = root.path().join("vm-1");
    fs::create_dir(&cg).unwrap();
    write(&cg, true, 1_000);
    let mut a = agent(root.path(), &ledger);
    wait_for("the running checkpoint", || {
        fs::read_to_string(&checkpoint).is_ok_and(|t| t.contains("vm-1"))
    });
    a.kill().unwrap();
    a.wait().unwrap();
    assert!(read(&ledger).is_empty());

    // Can't start: there is no such cgroup root.
    let status = agent(&root.path().join("missing"), &ledger).wait().unwrap();
    assert!(!status.success());

    write(&cg, true, 51_000);
    term(agent(root.path(), &ledger));
    let all = read(&ledger);
    assert_eq!(all[0].flags[0], "agent_restart");
    let cpu: u64 = all.iter().map(|i| i.resources.cpu_usage_usec).sum();
    assert_eq!(cpu, 50_000);
}

#[test]
fn intervals_survive_a_ledger_that_cannot_be_written() {
    let root = tempfile::tempdir().unwrap();
    let state = tempfile::tempdir().unwrap();
    let checkpoint = state.path().join("cp.json");
    let cg = root.path().join("vm-1");
    fs::create_dir(&cg).unwrap();
    write(&cg, true, 1_000);
    let run = |ledger: &Path, cp: &Path| {
        let child = Command::new(env!("CARGO_BIN_EXE_mvmeter-agent"))
            .args(["--event-socket", "none", "--node", "n", "--cgroup-root"])
            .arg(root.path())
            .arg("--ledger")
            .arg(ledger)
            .arg("--checkpoint")
            .arg(cp)
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        thread::sleep(Duration::from_millis(300));
        unsafe { libc::kill(child.id() as i32, libc::SIGTERM) };
        child.wait_with_output().unwrap()
    };
    // The disk is full: the interval goes into the checkpoint.
    assert!(run(Path::new("/dev/full"), &checkpoint).status.success());
    let ledger = state.path().join("l.jsonl");
    assert!(run(&ledger, &checkpoint).status.success());
    let all = read(&ledger);
    assert_eq!(all.len(), 3, "the kept one, the gap, and this run's");
    assert!(all[0].flags.contains(&"agent_shutdown".to_string()));

    // Neither can be written: it is printed, and the exit code says so.
    let out = run(Path::new("/dev/full"), Path::new("/dev/null/cp.json"));
    assert!(!out.status.success());
    let log = String::from_utf8(out.stderr).unwrap();
    assert!(log
        .lines()
        .any(|l| serde_json::from_str::<UsageInterval>(l).is_ok()));
}

#[test]
fn a_long_lived_sandbox_shows_up_while_running() {
    let root = tempfile::tempdir().unwrap();
    let state = tempfile::tempdir().unwrap();
    let ledger = state.path().join("intervals.jsonl");
    let cg = root.path().join("vm-1");
    fs::create_dir(&cg).unwrap();
    write(&cg, true, 1_000);
    let mut a = Command::new(env!("CARGO_BIN_EXE_mvmeter-agent"))
        .args(["--event-socket", "none", "--rollover", "1s"])
        .arg("--cgroup-root")
        .arg(root.path())
        .arg("--ledger")
        .arg(&ledger)
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    wait_for("two rollovers", || read(&ledger).len() >= 2);
    a.kill().unwrap();
    a.wait().unwrap();
    let all = read(&ledger);
    assert_eq!(all[1].start_ms, all[0].end_ms);
    assert_eq!(all[1].run_start_ms, Some(all[0].start_ms));
}

/// Doesn't outlive a failed test.
struct Killed(Child);

impl Drop for Killed {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Whatever is in the ledger, the checkpoint has gone past it: a crash at
/// any moment keeps the state of a paused VM.
#[test]
fn the_checkpoint_is_ahead_of_the_ledger() {
    let root = tempfile::tempdir().unwrap();
    let state = tempfile::tempdir().unwrap();
    let ledger = state.path().join("intervals.jsonl");
    let checkpoint = state.path().join("intervals.jsonl.open.json");
    let socket = state.path().join("events.sock");
    let cg = root.path().join("vm-1");
    fs::create_dir(&cg).unwrap();
    write(&cg, true, 1_000);
    let bin = env!("CARGO_BIN_EXE_mvmeter-agent");
    let a = Command::new(bin)
        .args(["--node", "n", "--rollover", "1s", "--cgroup-root"])
        .arg(root.path())
        .arg("--ledger")
        .arg(&ledger)
        .arg("--event-socket")
        .arg(&socket)
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut a = Killed(a);
    wait_for("the event socket", || socket.exists());
    wait_for("a pause", || {
        Command::new(bin)
            .args(["notify", "vm-1", "pause", "--socket"])
            .arg(&socket)
            .stderr(Stdio::null())
            .status()
            .unwrap()
            .success()
    });
    let until = Instant::now() + Duration::from_secs(5);
    let mut seen = 0;
    while Instant::now() < until {
        // Whole lines only; the ledger first, since both move on.
        let text = fs::read_to_string(&ledger).unwrap_or_default();
        let done = text.rfind('\n').map_or("", |n| &text[..n]);
        if let Some(l) = done.lines().last() {
            let i: UsageInterval = serde_json::from_str(l).unwrap();
            let cp = mvmeter_agent::checkpoint::load(&checkpoint);
            let open = cp.open.iter().find(|c| c.sandbox_id == "vm-1").unwrap();
            assert!(open.at_ms >= i.end_ms, "{} < {}", open.at_ms, i.end_ms);
            seen = done.lines().count();
        }
        thread::sleep(Duration::from_millis(1));
    }
    a.0.kill().unwrap();
    a.0.wait().unwrap();
    assert!(seen > 3, "{seen} intervals");

    // What the crash left goes on as paused.
    term(agent(root.path(), &ledger));
    let last = read(&ledger).pop().unwrap();
    assert_eq!(last.state, mvmeter_core::SandboxState::Paused);
}
