//! The cost page of `mvmeter serve`: where it can be reached, and that it
//! shows what the CLI prints.

use std::{
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    path::Path,
    process::{Child, Command, Stdio},
    time::Duration,
};

use mvmeter_core::{Identity, Resources, SandboxState, UsageInterval};
use mvmeter_store::SqliteLedger;
use serde_json::Value;

struct Server(Child);

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

fn serve(ledger: &Path, port: u16, args: &[&str]) -> Server {
    let child = Command::new(env!("CARGO_BIN_EXE_mvmeter"))
        .arg("--ledger")
        .arg(ledger)
        .arg("serve")
        .args(args)
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let server = Server(child);
    for _ in 0..100 {
        if get(port, "/healthz", "localhost").is_ok_and(|r| r.ends_with("ok\n")) {
            return server;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    panic!("serve did not start");
}

fn get(port: u16, path: &str, host: &str) -> std::io::Result<String> {
    let mut c = TcpStream::connect(("127.0.0.1", port))?;
    write!(c, "GET {path} HTTP/1.1\r\nHost: {host}\r\n\r\n")?;
    let mut out = String::new();
    c.read_to_string(&mut out)?;
    Ok(out)
}

fn status(port: u16, path: &str, host: &str) -> u16 {
    let r = get(port, path, host).unwrap();
    r.split(' ').nth(1).unwrap().parse().unwrap()
}

fn summary(port: u16, query: &str) -> Value {
    let r = get(port, &format!("/ui/summary?{query}"), "localhost").unwrap();
    serde_json::from_str(r.split_once("\r\n\r\n").unwrap().1).unwrap_or_else(|_| panic!("{r}"))
}

#[test]
fn the_page_is_not_exposed_by_accident() {
    let dir = tempfile::tempdir().unwrap();
    let ledger = dir.path().join("l.db");
    SqliteLedger::open(&ledger).unwrap();
    for (host, args, want) in [
        ("127.0.0.1", &[][..], 200),
        ("127.0.0.1", &["--no-ui"][..], 404),
        ("0.0.0.0", &[][..], 404),
        // The fleet API is for the aggregator, not for people.
        ("0.0.0.0", &["--fleet-api"][..], 404),
    ] {
        let port = free_port();
        let listen = format!("{host}:{port}");
        let _s = serve(&ledger, port, &[&["--listen", &listen], args].concat());
        for path in ["/", "/ui/app.js", "/ui/style.css", "/ui/summary"] {
            assert_eq!(status(port, path, "localhost"), want, "{host} {args:?}");
        }
        assert_eq!(status(port, "/metrics", "localhost"), 200);
    }

    // Asked for by name, it is served there.
    let port = free_port();
    let listen = format!("0.0.0.0:{port}");
    let _s = serve(
        &ledger,
        port,
        &["--listen", &listen, "--ui-listen", &listen],
    );
    assert_eq!(status(port, "/ui/summary", "node-1:9464"), 200);
}

#[test]
fn the_page_can_have_a_loopback_address_of_its_own() {
    let dir = tempfile::tempdir().unwrap();
    let ledger = dir.path().join("l.db");
    SqliteLedger::open(&ledger).unwrap();
    let (metrics, page) = (free_port(), free_port());
    let _s = serve(
        &ledger,
        metrics,
        &[
            "--listen",
            &format!("0.0.0.0:{metrics}"),
            "--ui-listen",
            &format!("127.0.0.1:{page}"),
        ],
    );
    assert_eq!(status(metrics, "/metrics", "localhost"), 200);
    assert_eq!(status(metrics, "/ui/summary", "localhost"), 404);
    assert_eq!(status(page, "/ui/summary", "localhost"), 200);
    assert_eq!(status(page, "/", "localhost"), 200);
    assert_eq!(status(page, "/metrics", "localhost"), 404);
    assert_eq!(status(page, "/v1/intervals", "localhost"), 404);
    assert_eq!(status(page, "/healthz", "localhost"), 200);
}

#[test]
fn other_sites_cannot_read_a_local_page() {
    let dir = tempfile::tempdir().unwrap();
    let ledger = dir.path().join("l.db");
    SqliteLedger::open(&ledger).unwrap();
    let port = free_port();
    let _s = serve(&ledger, port, &["--listen", &format!("127.0.0.1:{port}")]);
    for (host, want) in [
        ("127.0.0.1:9", 200),
        ("[::1]:9", 200),
        ("evil.example", 403),
    ] {
        assert_eq!(status(port, "/ui/summary", host), want, "{host}");
        assert_eq!(status(port, "/", host), want, "{host}");
    }
    let page = get(port, "/", "localhost").unwrap();
    assert!(page.contains("default-src 'none'; script-src 'self'"));
    assert!(!page.contains("Access-Control-Allow-Origin"));
    assert_eq!(status(port, "/ui/summary?since=soon", "localhost"), 400);
}

fn iv(sandbox: &str, owner: (&str, &str), at_s: u64, secs: u64, cpu_s: u64) -> UsageInterval {
    let some = |s: &str| (!s.is_empty()).then(|| s.to_string());
    UsageInterval {
        interval_id: format!("{sandbox}-{at_s}"),
        sandbox_id: sandbox.into(),
        node: "n".into(),
        runtime: "firecracker".into(),
        state: SandboxState::Running,
        start_ms: at_s * 1000,
        end_ms: (at_s + secs) * 1000,
        identity: Identity {
            tenant: some(owner.0),
            session: some(owner.1),
            ..Default::default()
        },
        resources: Resources {
            vcpu_alloc: 2,
            mem_alloc_bytes: 2 << 30,
            cpu_usage_usec: cpu_s * 1_000_000,
            ..Default::default()
        },
        flags: vec![],
        run_start_ms: None,
    }
}

/// Column `col` (from the right) of `group`'s row in the CLI's output.
fn cli(ledger: &Path, rates: &Path, args: &[&str], group: &str, col: usize) -> f64 {
    let out = Command::new(env!("CARGO_BIN_EXE_mvmeter"))
        .arg("--ledger")
        .arg(ledger)
        .arg("--rates")
        .arg(rates)
        .args(args)
        .output()
        .unwrap();
    let text = String::from_utf8(out.stdout).unwrap();
    let line = text.lines().find(|l| l.starts_with(group));
    let line = line.unwrap_or_else(|| panic!("no {group} in {text}"));
    let field = line.split_whitespace().rev().nth(col).unwrap();
    field.trim_start_matches('$').parse().unwrap()
}

#[test]
fn figures_match_the_cli() {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let ago = |s: u64| now - s;
    let dir = tempfile::tempdir().unwrap();
    let rates = dir.path().join("rates.json");
    // A minimum makes pricing depend on what lies before the window.
    std::fs::write(
        &rates,
        r#"{"currency":"EUR","default":{"node_type":"x","vcpu_second":0.01,"gib_second":0.001,
            "gb_month_stored":0,"gb_egress":0},"billing":{"minimum_secs":600}}"#,
    )
    .unwrap();
    let intervals = [
        iv("old", ("acme", "s1"), ago(200_000), 60, 50),
        iv("old", ("acme", "s1"), ago(4_000), 60, 50),
        iv("a", ("acme", "s2"), ago(3_600), 900, 90),
        // The next owner of the same sandbox.
        iv("a", ("globex", "s3"), ago(1_800), 300, 3),
        iv("b", ("globex", "s3"), ago(900), 30, 1),
        iv("c", ("", ""), ago(600), 120, 1),
    ];
    let db = dir.path().join("l.db");
    SqliteLedger::open(&db)
        .unwrap()
        .append_all(&intervals)
        .unwrap();
    let jsonl = dir.path().join("l.jsonl");
    let lines: Vec<String> = intervals
        .iter()
        .map(|i| serde_json::to_string(i).unwrap())
        .collect();
    std::fs::write(&jsonl, lines.join("\n") + "\n").unwrap();

    for ledger in [&db, &jsonl] {
        let port = free_port();
        let child = Command::new(env!("CARGO_BIN_EXE_mvmeter"))
            .arg("--ledger")
            .arg(ledger)
            .arg("--rates")
            .arg(&rates)
            .args(["serve", "--listen", &format!("127.0.0.1:{port}")])
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let _s = Server(child);
        for _ in 0..100 {
            if get(port, "/healthz", "localhost").is_ok() {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        for since in ["24h", "all"] {
            let v = summary(port, &format!("since={since}&action=pause&after=30s"));
            assert_eq!(v["currency"], "EUR");
            assert_eq!(v["example_prices"], false);
            let mut args = vec!["idle", "--by", "tenant", "--what-if", "pause=30s"];
            if since != "all" {
                args.extend(["--since", since]);
            }
            let close = |got: &Value, col: usize, group: &str, args: &[&str]| {
                let want = cli(ledger, &rates, args, group, col);
                let got = got.as_f64().unwrap();
                assert!(
                    (got - want).abs() < 1e-6,
                    "{since} {group} {col}: {got} {want}"
                );
            };
            let mut rows = vec![("TOTAL".to_string(), &v["total"])];
            for t in v["tenants"]["top"].as_array().unwrap() {
                let name = t["name"].as_str().unwrap_or("(unattributed)");
                rows.push((name.to_string(), t));
            }
            assert_eq!(rows.len(), 4);
            for (name, row) in &rows {
                close(&row["cost"], 0, name, &args);
                close(&row["saved"][1], 1, name, &args);
                close(&row["saved"][0], 2, name, &args);
            }
            args[2] = "session";
            for t in v["tenants"]["top"].as_array().unwrap() {
                for s in t["sessions"]["top"].as_array().unwrap() {
                    let name = s["name"].as_str().unwrap_or("(unattributed)");
                    close(&s["cost"], 0, name, &args);
                    close(&s["saved"][1], 1, name, &args);
                }
            }
        }
        // "a" was used by both tenants, but it is one sandbox.
        let v = summary(port, "since=24h");
        assert_eq!(v["total"]["sandboxes"], 4);
        let of = |name: &str| {
            let rows = v["tenants"]["top"].as_array().unwrap();
            rows.iter().find(|t| t["name"] == name).unwrap()["sandboxes"].clone()
        };
        assert_eq!((of("acme"), of("globex")), (2.into(), 2.into()));
    }
}
