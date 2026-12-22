use std::io::Write;

use mvmeter_core::{Identity, Resources, SandboxState, UsageInterval};
use mvmeter_store::{Follower, Format, SqliteLedger};

fn iv(id: &str, sandbox: &str, start_ms: u64, end_ms: u64) -> UsageInterval {
    UsageInterval {
        interval_id: id.into(),
        sandbox_id: sandbox.into(),
        node: "node-1".into(),
        runtime: "firecracker".into(),
        state: SandboxState::Running,
        start_ms,
        end_ms,
        identity: Identity {
            tenant: Some("acme".into()),
            session: Some("s1".into()),
            ..Default::default()
        },
        resources: Resources {
            vcpu_alloc: 2,
            cpu_usage_usec: 1_000_000,
            ..Default::default()
        },
        flags: vec!["partial_start".into()],
        run_start_ms: None,
    }
}

#[test]
fn detects_format_by_extension_and_header() {
    let dir = tempfile::tempdir().unwrap();
    assert_eq!(Format::detect("-".as_ref()), Format::Jsonl);
    assert_eq!(Format::detect(&dir.path().join("a.jsonl")), Format::Jsonl);
    assert_eq!(Format::detect(&dir.path().join("a.db")), Format::Sqlite);
    let odd = dir.path().join("ledger");
    SqliteLedger::open(&odd).unwrap();
    assert_eq!(Format::detect(&odd), Format::Sqlite);
}

#[test]
fn appends_are_idempotent_and_round_trip() {
    let mut l = SqliteLedger::in_memory().unwrap();
    let a = iv("a1", "a", 1_000, 2_000);
    assert!(l.append(&a).unwrap());
    assert!(!l.append(&a).unwrap());
    assert_eq!(l.append_all([&a, &iv("b1", "b", 1_500, 3_000)]).unwrap(), 1);
    assert_eq!(l.len().unwrap(), 2);
    assert_eq!(l.get("a1").unwrap(), Some(a));
}

#[test]
fn window_reads_use_end_time() {
    let mut l = SqliteLedger::in_memory().unwrap();
    l.append_all(&[iv("a", "a", 0, 1_000), iv("b", "b", 0, 5_000)])
        .unwrap();
    let got: Vec<_> = l
        .read(2_000)
        .unwrap()
        .into_iter()
        .map(|i| i.interval_id)
        .collect();
    assert_eq!(got, vec!["b"]);
    assert_eq!(l.read(0).unwrap().len(), 2);
}

#[test]
fn sqlite_follower_returns_only_new_rows() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("intervals.db");
    let mut w = SqliteLedger::open(&path).unwrap();
    w.append(&iv("a", "a", 0, 1)).unwrap();

    let mut f = Follower::open(&path).unwrap();
    assert_eq!(f.poll().unwrap().unwrap().len(), 1);
    assert_eq!(f.poll().unwrap().unwrap().len(), 0);
    // A second process writing (the agent) is picked up.
    w.append(&iv("b", "b", 0, 2)).unwrap();
    w.append(&iv("c", "c", 0, 3)).unwrap();
    let ids: Vec<_> = f
        .poll()
        .unwrap()
        .unwrap()
        .into_iter()
        .map(|i| i.interval_id)
        .collect();
    assert_eq!(ids, vec!["b", "c"]);
}

#[test]
fn jsonl_follower_skips_partial_lines_and_notices_truncation() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("intervals.jsonl");
    let line = |i: &UsageInterval| serde_json::to_string(i).unwrap();
    let mut file = std::fs::File::create(&path).unwrap();
    writeln!(file, "{}", line(&iv("a", "a", 0, 1))).unwrap();
    let half = line(&iv("b", "b", 0, 2));
    write!(file, "{}", &half[..10]).unwrap();
    file.flush().unwrap();

    let mut f = Follower::open(&path).unwrap();
    assert_eq!(f.poll().unwrap().unwrap().len(), 1);
    writeln!(file, "{}", &half[10..]).unwrap();
    file.flush().unwrap();
    let got = f.poll().unwrap().unwrap();
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].interval_id, "b");

    std::fs::OpenOptions::new()
        .write(true)
        .truncate(true)
        .open(&path)
        .unwrap();
    assert!(f.poll().unwrap().is_none(), "truncation is reported");
    assert_eq!(f.poll().unwrap().unwrap().len(), 0);
}

#[test]
fn refuses_newer_schema() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("x.db");
    drop(SqliteLedger::open(&path).unwrap());
    let c = rusqlite::Connection::open(&path).unwrap();
    c.pragma_update(None, "user_version", 99).unwrap();
    drop(c);
    assert!(SqliteLedger::open(&path).is_err());
}

#[test]
fn pages_follow_seq_and_stop_at_limit() {
    let mut db = SqliteLedger::in_memory().unwrap();
    for n in 0..5 {
        db.append(&iv(&format!("i{n}"), "vm", n * 10, n * 10 + 10))
            .unwrap();
    }
    let p = db.read_page(0, 2).unwrap();
    assert_eq!(p.intervals.len(), 2);
    assert_eq!((p.next, p.max), (2, 5));
    let p = db.read_page(p.next, 10).unwrap();
    assert_eq!(p.intervals.len(), 3);
    assert_eq!(p.intervals[0].interval_id, "i2");
    assert_eq!(p.next, 5);
    let p = db.read_page(5, 10).unwrap();
    assert!(p.intervals.is_empty());
    assert_eq!(p.next, 5);
}

#[test]
fn overlap_reads_include_intervals_crossing_the_edges() {
    let mut db = SqliteLedger::in_memory().unwrap();
    db.append(&iv("before", "vm", 0, 100)).unwrap();
    db.append(&iv("crosses", "vm", 90, 210)).unwrap();
    db.append(&iv("inside", "vm", 120, 150)).unwrap();
    db.append(&iv("after", "vm", 200, 300)).unwrap();
    let ids: Vec<_> = db
        .read_overlapping(100, 200)
        .unwrap()
        .into_iter()
        .map(|i| i.interval_id)
        .collect();
    assert_eq!(ids, ["crosses", "inside"]);
}

#[test]
fn ledger_id_is_stable_per_file_and_new_for_a_new_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a.db");
    let id = SqliteLedger::open(&path).unwrap().ledger_id().unwrap();
    assert_eq!(id.len(), 32);
    assert_eq!(SqliteLedger::open(&path).unwrap().ledger_id().unwrap(), id);
    std::fs::remove_file(&path).unwrap();
    assert_ne!(SqliteLedger::open(&path).unwrap().ledger_id().unwrap(), id);
}

#[test]
fn finds_a_sandboxs_first_run() {
    let mut db = SqliteLedger::in_memory().unwrap();
    // Inserted out of order: b-2 starts earliest, b-3 ties with b-1.
    db.append_all(&[
        iv("b-1", "b", 2_000, 3_000),
        iv("b-2", "b", 1_000, 2_000),
        iv("b-3", "b", 1_000, 1_000),
        iv("c-1", "c", 0, 5_000),
    ])
    .unwrap();
    let b = db.first_run("b").unwrap().unwrap();
    let covers = |id: &str| b.covers(&db.get(id).unwrap().unwrap());
    assert!(covers("b-2"));
    assert!(!covers("b-1") && !covers("b-3"));
    assert_eq!(db.first_run("nope").unwrap(), None);
}

#[test]
fn a_window_knows_first_runs_outside_it() {
    let dir = tempfile::tempdir().unwrap();
    let is = [iv("a-1", "a", 0, 1_000), iv("a-2", "a", 5_000, 6_000)];
    let db = dir.path().join("l.db");
    SqliteLedger::open(&db).unwrap().append_all(&is).unwrap();
    let jsonl = dir.path().join("l.jsonl");
    let lines: Vec<_> = is
        .iter()
        .map(|i| serde_json::to_string(i).unwrap())
        .collect();
    std::fs::write(&jsonl, lines.join("\n")).unwrap();
    for p in [db, jsonl] {
        let (got, first) = mvmeter_store::read_priced(&p, 3_000).unwrap();
        assert_eq!(got.len(), 1);
        assert!(!first["a"].covers(&got[0]));
        assert!(first["a"].covers(&is[0]));
    }
}

#[test]
fn prune_drops_whole_sandboxes_and_never_rewinds_seq() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("l.db");
    let mut db = SqliteLedger::open(&path).unwrap();
    db.append_all(&[
        iv("old-1", "old", 0, 1_000),
        iv("old-2", "old", 1_000, 2_000),
        iv("live-1", "live", 0, 1_000),
        iv("live-2", "live", 1_000, 9_000),
    ])
    .unwrap();
    let mut f = Follower::open(&path).unwrap();
    assert_eq!(f.poll().unwrap().unwrap().len(), 4);
    assert_eq!(db.prune(5_000, 10).unwrap(), (1, 2));
    assert_eq!(db.len().unwrap(), 2);
    assert_eq!(db.prune(10_000, 10).unwrap(), (1, 2));
    assert!(db.is_empty().unwrap());
    assert_eq!(f.poll().unwrap().unwrap().len(), 0, "not a reset");
    let p = db.read_page(0, 10).unwrap();
    assert_eq!((p.next, p.max), (4, 4), "a new reader catches up");
    db.append(&iv("n", "n", 0, 1)).unwrap();
    assert_eq!(f.poll().unwrap().unwrap().len(), 1);
}

#[test]
fn a_replaced_sqlite_file_is_reported() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("l.db");
    let make = |p: &std::path::Path, ids: &[&str]| {
        let mut db = SqliteLedger::open(p).unwrap();
        for id in ids {
            db.append(&iv(id, "s", 0, 1)).unwrap();
        }
    };
    make(&path, &["a"]);
    let mut f = Follower::open(&path).unwrap();
    f.poll().unwrap();
    // The new ledger has more rows than the cursor, so only the file tells.
    let new = dir.path().join("new.db");
    make(&new, &["b", "c", "d"]);
    std::fs::rename(&new, &path).unwrap();
    assert!(f.poll().unwrap().is_none());
    assert_eq!(f.poll().unwrap().unwrap().len(), 3);
}

#[test]
fn older_lines_without_newer_counters_still_parse() {
    let mut v = serde_json::to_value(iv("a", "a", 0, 1)).unwrap();
    for k in [
        "mem_peak_bytes",
        "disk_bytes",
        "net_tx_bytes",
        "net_rx_bytes",
    ] {
        v["resources"].as_object_mut().unwrap().remove(k);
    }
    let text = format!("{v}\nnot json\n");
    let (got, skipped) = mvmeter_store::parse_jsonl(text.as_bytes()).unwrap();
    assert_eq!((got.len(), skipped), (1, 1));
}
