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
    let mut c = Command::new(env!("CARGO_BIN_EXE_mvmeter"));
    c.arg("--ledger").arg(example("intervals.jsonl"));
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
