//! `mvmeter export --format cloudevents` end to end, printing and pushing.

use std::{
    io::{BufRead, BufReader, Read, Write},
    net::TcpListener,
    path::PathBuf,
    process::Command,
    sync::mpsc,
    thread,
};

use serde_json::Value;

fn example(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../examples")
        .join(name)
}

fn mvmeter() -> Command {
    let mut c = bare();
    c.arg("--ledger").arg(example("intervals.jsonl"));
    c
}

/// The binary with a clean environment and no --ledger.
fn bare() -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_mvmeter"));
    // Keep the developer's OTLP and events settings out of the test.
    for var in [
        "OTEL_EXPORTER_OTLP_METRICS_ENDPOINT",
        "OTEL_EXPORTER_OTLP_HEADERS",
        "OTEL_EXPORTER_OTLP_CERTIFICATE",
        "OTEL_EXPORTER_OTLP_CLIENT_CERTIFICATE",
        "OTEL_EXPORTER_OTLP_CLIENT_KEY",
        "MVMETER_EVENTS_ENDPOINT",
        "MVMETER_EVENTS_HEADERS",
    ] {
        c.env_remove(var);
    }
    c
}

fn ledger_len() -> usize {
    std::fs::read_to_string(example("intervals.jsonl"))
        .unwrap()
        .lines()
        .filter(|l| !l.trim().is_empty())
        .count()
}

#[test]
fn prints_one_event_per_interval() {
    let out = mvmeter()
        .args(["export", "--format", "cloudevents", "--subject", "session"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let events: Vec<Value> = String::from_utf8(out.stdout)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(events.len(), ledger_len());
    for e in &events {
        assert_eq!(e["specversion"], "1.0");
        assert_eq!(e["type"], "mvmeter.sandbox.usage.v1");
        assert!(e["source"].as_str().unwrap().starts_with("mvmeter/"));
        assert_eq!(e["id"], e["data"]["interval_id"]);
        assert!(e["subject"].is_string());
        assert!(e["data"]["cost"]["total"].is_number());
    }
}

/// Accept `n` requests; send each (request head, body) back over the channel.
fn receiver(n: usize) -> (String, mpsc::Receiver<(String, String)>) {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap().to_string();
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        for _ in 0..n {
            let (mut s, _) = l.accept().unwrap();
            let mut r = BufReader::new(s.try_clone().unwrap());
            let mut head = String::new();
            let mut len = 0;
            loop {
                let mut line = String::new();
                r.read_line(&mut line).unwrap();
                if line == "\r\n" {
                    break;
                }
                if let Some(v) = line.to_lowercase().strip_prefix("content-length:") {
                    len = v.trim().parse().unwrap();
                }
                head.push_str(&line);
            }
            let mut body = vec![0; len];
            r.read_exact(&mut body).unwrap();
            s.write_all(b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\n\r\n")
                .unwrap();
            tx.send((head, String::from_utf8(body).unwrap())).unwrap();
        }
    });
    (addr, rx)
}

#[test]
fn pushes_batches_with_headers() {
    let total = ledger_len();
    assert!(total >= 2, "example ledger too small for this test");
    let batches = total.div_ceil(2);
    let (addr, rx) = receiver(batches);
    let out = mvmeter()
        .args(["export", "--events-endpoint"])
        .arg(format!("http://{addr}/api/v1/events"))
        .args(["--batch-size", "2"])
        .env("MVMETER_EVENTS_HEADERS", "authorization=Bearer%20t0k")
        // Meant for the OTLP collector: must not be sent to the events URL.
        .env("OTEL_EXPORTER_OTLP_HEADERS", "x-otlp-secret=nope")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let mut seen = 0;
    for _ in 0..batches {
        let (head, body) = rx.recv().unwrap();
        let h = head.to_lowercase();
        assert!(h.starts_with("post /api/v1/events "), "{head}");
        assert!(h.contains("content-type: application/cloudevents-batch+json"));
        assert!(h.contains("authorization: bearer t0k"));
        assert!(!h.contains("x-otlp-secret"));
        let arr: Vec<Value> = serde_json::from_str(&body).unwrap();
        assert!(!arr.is_empty() && arr.len() <= 2);
        seen += arr.len();
    }
    assert_eq!(seen, total);
}

#[test]
fn batch_size_one_sends_single_events() {
    let total = ledger_len();
    let (addr, rx) = receiver(total);
    let out = mvmeter()
        .args(["export", "--batch-size", "1", "--events-endpoint"])
        .arg(format!("http://{addr}/e"))
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    for _ in 0..total {
        let (head, body) = rx.recv().unwrap();
        assert!(head
            .to_lowercase()
            .contains("content-type: application/cloudevents+json"));
        let e: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(e["specversion"], "1.0");
    }
}

#[test]
fn refuses_the_otlp_endpoint_flag() {
    let out = mvmeter()
        .args([
            "export",
            "--format",
            "cloudevents",
            "--endpoint",
            "http://x/v1/metrics",
        ])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("--events-endpoint"));
}

// --- --events-checkpoint ---------------------------------------------------

fn line(id: &str, sandbox: &str, tenant: &str, start_ms: u64, end_ms: u64) -> String {
    format!(
        r#"{{"interval_id":"{id}","sandbox_id":"{sandbox}","node":"node-1","runtime":"firecracker","state":"running","start_ms":{start_ms},"end_ms":{end_ms},"identity":{{"tenant":"{tenant}"}},"resources":{{"vcpu_alloc":2,"cpu_usage_usec":1000000,"mem_alloc_bytes":0,"mem_peak_bytes":0,"disk_bytes":0,"net_tx_bytes":0,"net_rx_bytes":0}}}}"#
    )
}

fn import(db: &std::path::Path, jsonl: &std::path::Path) {
    let out = bare()
        .arg("--ledger")
        .arg(db)
        .arg("import")
        .arg(jsonl)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// Run `export --events-checkpoint` in print mode; return the events and stderr.
fn run_checkpointed(db: &std::path::Path, cp: &std::path::Path) -> (Vec<Value>, String) {
    let out = bare()
        .arg("--ledger")
        .arg(db)
        .arg("--rates")
        .arg(example("price-model.json"))
        .args(["export", "--batch-size", "3", "--events-checkpoint"])
        .arg(cp)
        .output()
        .unwrap();
    let err = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(out.status.success(), "{err}");
    let events = String::from_utf8(out.stdout)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    (events, err)
}

#[test]
fn checkpoint_sends_only_new_intervals() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("ledger.db");
    let cp = dir.path().join("state/events.json");
    import(&db, &example("intervals.jsonl"));

    let (first, _) = run_checkpointed(&db, &cp);
    assert_eq!(first.len(), ledger_len());
    let (again, _) = run_checkpointed(&db, &cp);
    assert!(again.is_empty());

    // vm-a1 already had its first interval sent, so this one must not get
    // minimum_secs (10 s in the example model); vm-new's first one must.
    let more = dir.path().join("more.jsonl");
    std::fs::write(
        &more,
        format!(
            "{}\n{}\n",
            line(
                "vm-a1-late",
                "vm-a1",
                "acme",
                1_734_703_900_000,
                1_734_703_902_000
            ),
            line(
                "vm-new-1",
                "vm-new",
                "zeta",
                1_734_703_900_000,
                1_734_703_902_000
            ),
        ),
    )
    .unwrap();
    import(&db, &more);
    let (new, _) = run_checkpointed(&db, &cp);
    let ids: Vec<&str> = new.iter().map(|e| e["id"].as_str().unwrap()).collect();
    assert_eq!(ids, ["vm-a1-late", "vm-new-1"]);
    let compute = |e: &Value| e["data"]["cost"]["compute"].as_f64().unwrap();
    // 2 vCPU x 2 s x rate x acme's 0.8 adjustment, vs 2 vCPU x 10 s x rate.
    assert!((compute(&new[0]) - 0.0000116 * 2.0 * 2.0 * 0.8).abs() < 1e-12);
    assert!((compute(&new[1]) - 0.0000116 * 2.0 * 10.0).abs() < 1e-12);

    // A recreated ledger has a new ID: start over rather than skip rows.
    std::fs::remove_file(&db).unwrap();
    import(&db, &example("intervals.jsonl"));
    let (redo, err) = run_checkpointed(&db, &cp);
    assert_eq!(redo.len(), ledger_len());
    assert!(err.contains("another ledger"), "{err}");
}

#[test]
fn checkpoint_does_not_advance_past_a_failed_push() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("ledger.db");
    let cp = dir.path().join("events.json");
    import(&db, &example("intervals.jsonl"));

    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap();
    thread::spawn(move || {
        let (mut s, _) = l.accept().unwrap();
        let mut buf = [0u8; 65536];
        let _ = s.read(&mut buf);
        s.write_all(b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 4\r\n\r\nbusy")
            .unwrap();
    });
    let out = bare()
        .arg("--ledger")
        .arg(&db)
        .args(["export", "--batch-size", "100", "--events-endpoint"])
        .arg(format!("http://{addr}/api/v1/events"))
        .arg("--events-checkpoint")
        .arg(&cp)
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("503"));
    assert!(!cp.exists());
}

#[test]
fn checkpoint_needs_sqlite() {
    let dir = tempfile::tempdir().unwrap();
    let out = mvmeter()
        .args(["export", "--events-checkpoint"])
        .arg(dir.path().join("cp.json"))
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("SQLite"));
}
