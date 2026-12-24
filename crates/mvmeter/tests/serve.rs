//! `mvmeter serve`, `prune` and `import` as a user runs them.

use std::{
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    path::Path,
    process::{Child, Command, Stdio},
    time::Duration,
};

use mvmeter_core::{Identity, Resources, SandboxState, UsageInterval};
use mvmeter_store::SqliteLedger;

fn iv(id: &str, start_ms: u64, end_ms: u64) -> UsageInterval {
    UsageInterval {
        interval_id: id.into(),
        sandbox_id: id.into(),
        node: "n".into(),
        runtime: "firecracker".into(),
        state: SandboxState::Running,
        start_ms,
        end_ms,
        identity: Identity::default(),
        resources: Resources {
            vcpu_alloc: 1,
            mem_alloc_bytes: 1 << 30,
            ..Default::default()
        },
        flags: vec![],
        run_start_ms: None,
    }
}

struct Server(Child, String);

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn serve(ledger: &Path, host: &str, args: &[&str]) -> Server {
    let port = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let child = Command::new(env!("CARGO_BIN_EXE_mvmeter"))
        .arg("--ledger")
        .arg(ledger)
        .args(["serve", "--listen", &format!("{host}:{port}")])
        .args(args)
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let server = Server(child, format!("127.0.0.1:{port}"));
    // An answer, not just a connection: a process another test is starting
    // can hold a copy of the probe socket above for a moment.
    for _ in 0..100 {
        if try_get(&server, "/healthz").is_ok_and(|r| r.ends_with("ok\n")) {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    server
}

fn try_get(s: &Server, path: &str) -> std::io::Result<String> {
    let mut c = TcpStream::connect(&s.1)?;
    write!(c, "GET {path} HTTP/1.1\r\n\r\n")?;
    let mut out = String::new();
    c.read_to_string(&mut out)?;
    Ok(out)
}

fn get(s: &Server, path: &str) -> String {
    try_get(s, path).unwrap()
}

fn intervals_total(metrics: &str) -> f64 {
    metrics
        .lines()
        .filter(|l| l.starts_with("mvmeter_intervals_total"))
        .map(|l| l.rsplit(' ').next().unwrap().parse::<f64>().unwrap())
        .sum()
}

#[test]
fn totals_survive_a_restart_and_pruning() {
    let dir = tempfile::tempdir().unwrap();
    let ledger = dir.path().join("l.db");
    let state = dir.path().join("state.json");
    let state_arg = ["--state", state.to_str().unwrap()];
    let mut db = SqliteLedger::open(&ledger).unwrap();
    let many: Vec<_> = (0..12_000)
        .map(|n| iv(&format!("s{n}"), n, n + 1_000))
        .collect();
    db.append_all(&many).unwrap();
    let s = serve(&ledger, "127.0.0.1", &state_arg);
    assert_eq!(intervals_total(&get(&s, "/metrics")), 12_000.0);
    drop(s);

    let out = Command::new(env!("CARGO_BIN_EXE_mvmeter"))
        .arg("--ledger")
        .arg(&ledger)
        .args(["prune", "--older-than", "1d"])
        .output()
        .unwrap();
    assert!(out.status.success());
    assert!(db.is_empty().unwrap());
    db.append(&iv("new", 0, 1)).unwrap();

    let s = serve(&ledger, "127.0.0.1", &state_arg);
    assert_eq!(intervals_total(&get(&s, "/metrics")), 12_001.0);
    drop(s);
    // Other labels make the saved totals useless.
    let s = serve(
        &ledger,
        "127.0.0.1",
        &[&state_arg[..], &["--labels", "node"]].concat(),
    );
    assert_eq!(intervals_total(&get(&s, "/metrics")), 1.0);
}

#[test]
fn the_pull_api_is_not_exposed_by_accident() {
    let dir = tempfile::tempdir().unwrap();
    let ledger = dir.path().join("l.db");
    SqliteLedger::open(&ledger).unwrap();
    for (host, args, want) in [
        ("127.0.0.1", &[][..], "200"),
        ("127.0.0.1", &["--no-fleet-api"][..], "404"),
        ("0.0.0.0", &[][..], "404"),
        ("0.0.0.0", &["--fleet-api"][..], "200"),
    ] {
        let s = serve(&ledger, host, args);
        let got = get(&s, "/v1/intervals");
        assert!(
            got.starts_with(&format!("HTTP/1.1 {want}")),
            "{host} {args:?}: {got}"
        );
    }
}

#[test]
fn import_fails_when_lines_were_skipped() {
    let dir = tempfile::tempdir().unwrap();
    let from = dir.path().join("in.jsonl");
    let good = serde_json::to_string(&iv("a", 0, 1)).unwrap();
    std::fs::write(&from, format!("{good}\nbroken\n")).unwrap();
    let ledger = dir.path().join("l.db");
    let out = Command::new(env!("CARGO_BIN_EXE_mvmeter"))
        .arg("--ledger")
        .arg(&ledger)
        .arg("import")
        .arg(&from)
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert_eq!(SqliteLedger::open(&ledger).unwrap().len().unwrap(), 1);
}

/// Agent's checkpoint, `serve`, `fleet pull` and `fleet cost`, end to end.
#[test]
fn fleet_cost_counts_a_sandbox_that_is_still_running() {
    let dir = tempfile::tempdir().unwrap();
    let (ledger, fleet) = (dir.path().join("l.db"), dir.path().join("fleet.db"));
    drop(SqliteLedger::open(&ledger).unwrap());
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    std::fs::write(
        dir.path().join("l.db.open.json"),
        format!(
            r#"{{"written_ms":{now},"open":[{{"runtime":"firecracker","sandbox_id":"vm",
                "state":"running","at_ms":{},"cgroup":"/x","counters":{{"cpu_usage_usec":0,
                "tap_rx_bytes":0,"tap_tx_bytes":0}},"identity":{{"tenant":"acme"}},"vcpus":1,
                "mem_bytes":1073741824,"seen":{{"at_ms":{now},"counters":{{"cpu_usage_usec":5,
                "tap_rx_bytes":0,"tap_tx_bytes":0}}}}}}]}}"#,
            now - 1_000_000
        ),
    )
    .unwrap();
    let run = |args: &[&str]| {
        let out = Command::new(env!("CARGO_BIN_EXE_mvmeter"))
            .args(["fleet", "--store"])
            .arg(&fleet)
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        String::from_utf8(out.stdout).unwrap()
    };
    let pull = |s: &Server| {
        run(&[
            "pull",
            "--every",
            "0",
            "--target",
            &format!("http://{}", s.1),
        ])
    };

    let s = serve(&ledger, "127.0.0.1", &["--node", "n"]);
    pull(&s);
    let table = run(&["cost"]);
    assert!(table.contains("acme"), "{table}");
    assert!(!table.contains("note:"), "{table}");
    drop(s);

    // Told there is no checkpoint, the node can't say, and cost warns.
    let s = serve(
        &ledger,
        "127.0.0.1",
        &["--node", "n", "--checkpoint", "none"],
    );
    pull(&s);
    let table = run(&["cost"]);
    assert!(!table.contains("acme"), "{table}");
    assert!(table.contains("note: n did not say"), "{table}");
}
