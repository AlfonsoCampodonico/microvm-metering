//! `mvmeter serve` reads what is still open from the agent's checkpoint.

use std::{fs, path::Path};

use mvmeter_agent::{
    checkpoint::{self, Checkpoint},
    Collector, LifecycleEvent, LifecycleKind,
};
use mvmeter_core::SandboxState;
use mvmeter_fleet::open;

fn write(cg: &Path, usage_usec: u64, peak: u64) {
    fs::create_dir_all(cg).unwrap();
    fs::write(cg.join("cpu.stat"), format!("usage_usec {usage_usec}\n")).unwrap();
    fs::write(cg.join("memory.peak"), format!("{peak}\n")).unwrap();
}

#[test]
fn the_checkpoint_tells_what_is_still_running() {
    let dir = tempfile::tempdir().unwrap();
    let cg = dir.path().join("vm-1");
    write(&cg, 1_000_000, 10);
    fs::write(
        dir.path().join("vm-1.json"),
        r#"{"tenant":"acme","vcpus":2,"mem_mib":512}"#,
    )
    .unwrap();
    let mut c = Collector::new("node-a", "firecracker")
        .with_identity_dir(dir.path())
        .with_proc_root("/nonexistent");
    c.handle(&LifecycleEvent {
        sandbox_id: "vm-1".into(),
        kind: LifecycleKind::Start,
        at_ms: 1_000,
        cgroup_path: cg.clone(),
        partial_start: true,
        missed_start: false,
        meta: None,
        snapshot: None,
        counted: None,
    });
    write(&cg, 9_000_000, 4096);
    c.refresh(61_000);

    let ledger = dir.path().join("intervals.db");
    let path = checkpoint::default_path(&ledger);
    assert_eq!(path, open::default_checkpoint(&ledger));
    assert!(open::read(&path, "node-a", 0).unwrap().is_none());
    let save = |written_ms, open| {
        let cp = Checkpoint {
            written_ms,
            open,
            ..Default::default()
        };
        checkpoint::write(&path, &cp).unwrap();
    };
    save(61_000, c.carry());

    // Seen a moment ago, so it is still running now.
    let got = open::read(&path, "node-a", 90_000).unwrap().unwrap();
    assert_eq!(got.len(), 1);
    let i = &got[0];
    assert_eq!((i.start_ms, i.end_ms), (1_000, 90_000));
    assert_eq!(i.state, SandboxState::Running);
    assert_eq!(i.identity.tenant.as_deref(), Some("acme"));
    let r = &i.resources;
    assert_eq!((r.vcpu_alloc, r.mem_alloc_bytes), (2, 512 << 20));
    assert_eq!((r.cpu_usage_usec, r.mem_peak_bytes), (8_000_000, 4096));

    // The agent stopped looking long ago: only up to when it last did.
    let got = open::read(&path, "node-a", 10_000_000).unwrap().unwrap();
    assert_eq!(got[0].end_ms, 61_000);

    // After a graceful stop everything is closed, in the ledger.
    let (_, carried) = c.shutdown(95_000);
    assert_eq!(carried.len(), 1);
    save(95_000, carried);
    assert_eq!(open::read(&path, "node-a", 96_000).unwrap(), Some(vec![]));
}
