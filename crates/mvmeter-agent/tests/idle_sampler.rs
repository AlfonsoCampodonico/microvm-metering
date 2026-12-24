//! The idle sampler on a fake cgroup: ticks driven by hand with fixed
//! timestamps, so stretch lengths are exact.

use std::{fs, path::Path};

use mvmeter_agent::{Collector, IdleSampler, LifecycleEvent, LifecycleKind};

fn cpu(dir: &Path, usage_usec: u64) {
    fs::write(dir.join("cpu.stat"), format!("usage_usec {usage_usec}\n")).unwrap();
}

fn ev(kind: LifecycleKind, at_ms: u64, cg: &Path) -> LifecycleEvent {
    LifecycleEvent {
        sandbox_id: "vm-1".into(),
        kind,
        at_ms,
        cgroup_path: cg.to_path_buf(),
        partial_start: false,
        missed_start: false,
        meta: None,
        snapshot: None,
        counted: None,
    }
}

fn setup(vcpus: u32) -> (tempfile::TempDir, tempfile::TempDir, Collector) {
    let root = tempfile::tempdir().unwrap();
    let ids = tempfile::tempdir().unwrap();
    fs::write(
        ids.path().join("vm-1.json"),
        format!(r#"{{"vcpus":{vcpus},"mem_mib":512}}"#),
    )
    .unwrap();
    fs::create_dir(root.path().join("vm-1")).unwrap();
    let c = Collector::new("n", "firecracker")
        .with_identity_dir(ids.path())
        .with_idle_sampler(IdleSampler {
            every_ms: 1000,
            below_permille: 50,
            min_ms: 1000,
        });
    (root, ids, c)
}

#[test]
fn running_interval_records_its_idle_stretches() {
    let (root, _ids, mut c) = setup(1);
    let vm = root.path().join("vm-1");
    cpu(&vm, 0);
    c.handle(&ev(LifecycleKind::Start, 0, &vm));
    assert!(c.sampling_idle());
    // Per second: busy, busy, idle ×40, busy, idle ×3 then pause.
    let mut usec = 0;
    let mut t = 0;
    let mut tick = |c: &mut Collector, busy: bool| {
        t += 1000;
        usec += if busy { 900_000 } else { 1_000 };
        cpu(&vm, usec);
        c.sample_idle(t);
    };
    for b in [true, true] {
        tick(&mut c, b);
    }
    for _ in 0..40 {
        tick(&mut c, false);
    }
    tick(&mut c, true);
    for _ in 0..3 {
        tick(&mut c, false);
    }
    let i = c.handle(&ev(LifecycleKind::Pause, 46_000, &vm)).unwrap();
    let idle = i.resources.idle.expect("sampled");
    assert_eq!(idle.stretches_ms, vec![40_000, 3_000]);
    assert!(!idle.starts_idle);
    assert!(idle.ends_idle);
    assert_eq!(idle.below_permille, 50);
    // The paused interval that follows is not sampled.
    assert!(!c.sampling_idle());
    let p = c.handle(&ev(LifecycleKind::Stop, 50_000, &vm)).unwrap();
    assert!(p.resources.idle.is_none());
}

#[test]
fn unknown_vcpus_are_not_sampled() {
    let (root, ids, mut c) = setup(1);
    fs::write(ids.path().join("vm-1.json"), r#"{"mem_mib":512}"#).unwrap();
    let vm = root.path().join("vm-1");
    cpu(&vm, 0);
    c.handle(&ev(LifecycleKind::Start, 0, &vm));
    assert!(!c.sampling_idle());
    let i = c.handle(&ev(LifecycleKind::Stop, 5_000, &vm)).unwrap();
    assert!(i.resources.idle.is_none());
}

#[test]
fn lost_final_reading_drops_the_stretches() {
    let (root, _ids, mut c) = setup(1);
    let vm = root.path().join("vm-1");
    cpu(&vm, 0);
    c.handle(&ev(LifecycleKind::Start, 0, &vm));
    c.sample_idle(1000);
    fs::remove_dir_all(&vm).unwrap();
    let i = c.handle(&ev(LifecycleKind::Stop, 2_000, &vm)).unwrap();
    assert!(i.flags.contains(&"stats_lost".to_string()));
    assert!(i.resources.idle.is_none());
}
