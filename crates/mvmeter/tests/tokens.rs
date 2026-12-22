//! The agent-session example end to end: sandbox intervals plus GenAI spans,
//! joined by session (docs/examples/agent-session).

use std::{path::PathBuf, process::Command};

fn example(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../docs/examples/agent-session")
        .join(name)
}

fn mvmeter(args: &[&str]) -> (String, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_mvmeter"))
        .arg("--ledger")
        .arg(example("intervals.jsonl"))
        .arg("--rates")
        .arg(example("price-model.json"))
        .arg("--spans")
        .arg(example("spans.jsonl"))
        .args(args)
        .output()
        .unwrap();
    let stdout = String::from_utf8(out.stdout).unwrap();
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert!(out.status.success(), "{stderr}");
    (stdout, stderr)
}

fn row<'a>(out: &'a str, group: &str) -> Vec<&'a str> {
    out.lines()
        .find(|l| l.starts_with(group))
        .unwrap_or_else(|| panic!("no row {group} in\n{out}"))
        .split_whitespace()
        .collect()
}

#[test]
fn session_shows_sandbox_and_token_cost_together() {
    let (out, err) = mvmeter(&["cost", "--by", "session"]);
    // sess-agent-42: 1 sandbox, 600 s, $0.015972 sandbox, 4 calls,
    // 117,600 tokens, $0.298650 tokens. The agent's own summed span is
    // skipped, so tokens are not counted twice.
    assert_eq!(
        row(&out, "sess-agent-42"),
        [
            "sess-agent-42",
            "1",
            "600.0",
            "$0.015972",
            "4",
            "117600",
            "$0.298650",
            "$0.314622"
        ]
    );
    assert_eq!(row(&out, "(unattributed)")[4], "1");
    assert_eq!(row(&out, "TOTAL").last(), Some(&"$0.380132"));
    assert!(err.contains("7 model calls (1 without a session, 1 parent totals skipped)"));
}

#[test]
fn tenant_comes_from_the_sessions_sandboxes() {
    // The triage spans carry only a conversation id; globex comes from the
    // ledger's intervals for that session.
    let (out, _) = mvmeter(&["cost", "--by", "tenant"]);
    assert_eq!(row(&out, "globex")[6], "$0.012800");
}

#[test]
fn tokens_by_model() {
    let (out, _) = mvmeter(&["tokens"]);
    assert_eq!(
        row(&out, "example-large"),
        ["example-large", "5", "121000", "68000", "9400", "$0.346650"]
    );
}

#[test]
fn spans_need_a_session_grouping() {
    let out = Command::new(env!("CARGO_BIN_EXE_mvmeter"))
        .arg("--ledger")
        .arg(example("intervals.jsonl"))
        .arg("--spans")
        .arg(example("spans.jsonl"))
        .args(["cost", "--by", "node"])
        .output()
        .unwrap();
    assert!(!out.status.success());
}

#[test]
fn export_prints_token_metrics_and_events() {
    let (out, _) = mvmeter(&["export", "--labels", "tenant,session"]);
    assert!(out.contains(
        r#"mvmeter_model_calls_total{tenant="acme",session="sess-agent-42",model="example-large"} 4"#
    ));
    let (out, _) = mvmeter(&["export", "--format", "cloudevents"]);
    let tokens: Vec<serde_json::Value> = out
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .filter(|e: &serde_json::Value| e["type"] == "mvmeter.model.usage.v1")
        .collect();
    assert_eq!(tokens.len(), 7);
    let total: f64 = tokens
        .iter()
        .map(|e| e["data"]["cost"]["total"].as_f64().unwrap())
        .sum();
    assert!((total - 0.35945).abs() < 1e-9);
}

#[test]
fn serve_follows_the_span_file() {
    use std::io::{Read, Write};
    let dir = tempfile::tempdir().unwrap();
    let spans = dir.path().join("spans.jsonl");
    std::fs::write(&spans, "").unwrap();
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let mut child = Command::new(env!("CARGO_BIN_EXE_mvmeter"))
        .arg("--ledger")
        .arg(example("intervals.jsonl"))
        .arg("--rates")
        .arg(example("price-model.json"))
        .arg("--spans")
        .arg(&spans)
        .args(["serve", "--no-fleet-api", "--labels", "session", "--listen"])
        .arg(format!("127.0.0.1:{port}"))
        .spawn()
        .unwrap();
    let scrape = || -> String {
        for _ in 0..100 {
            // A connection can also hit the probe socket above: a process
            // another test is starting holds a copy of it for a moment.
            let mut body = String::new();
            let read = std::net::TcpStream::connect(("127.0.0.1", port)).and_then(|mut s| {
                s.write_all(b"GET /metrics HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n")?;
                s.read_to_string(&mut body)
            });
            if read.is_ok_and(|n| n > 0) {
                return body;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        panic!("serve did not start");
    };
    assert!(!scrape().contains("mvmeter_model_calls_total"));
    std::fs::copy(example("spans.jsonl"), &spans).unwrap();
    let body = scrape();
    child.kill().unwrap();
    let _ = child.wait();
    assert!(
        body.contains(
            r#"mvmeter_model_calls_total{session="sess-agent-42",model="example-large"} 4"#
        ),
        "{body}"
    );
}
