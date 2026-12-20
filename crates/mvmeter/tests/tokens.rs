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
