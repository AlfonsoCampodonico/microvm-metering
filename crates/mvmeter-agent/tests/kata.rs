//! Kata on Kubernetes, end to end without a cluster: a fake kubelet cgroup
//! tree on a temp dir, pod metadata fed the way the pod watch would, and a
//! fake API server for the client.

use std::{
    fs,
    io::{BufRead, BufReader, Write},
    net::TcpListener,
    path::Path,
    sync::mpsc,
    thread,
    time::Duration,
};

use mvmeter_agent::{
    kata::{KataWatcher, PodUpdate},
    kube::{Client, KubeConfig, WatchEnd, WatchEvent},
    pod::{Pod, PodInfo, PodPolicy},
    Collector, LifecycleEvent, LifecycleKind, RuntimeAdapter,
};

const UID: &str = "0f3c5a52-1c7e-4d0e-9a8e-3f1b2c4d5e6f";
const RUNC_UID: &str = "11111111-2222-3333-4444-555555555555";

fn pod_json(uid: &str, class: &str) -> String {
    format!(
        r#"{{"metadata": {{"uid": "{uid}", "name": "sbx", "namespace": "team-a",
            "resourceVersion": "7",
            "annotations": {{"mvmeter.io/tenant": "acme", "mvmeter.io/session": "sess-1"}}}},
          "spec": {{"nodeName": "node-1", "runtimeClassName": "{class}",
            "overhead": {{"cpu": "250m", "memory": "160Mi"}},
            "containers": [{{"resources": {{"limits": {{"cpu": "2", "memory": "1Gi"}}}}}}]}}}}"#
    )
}

fn info(uid: &str, class: &str) -> PodInfo {
    let pod: Pod = serde_json::from_str(&pod_json(uid, class)).unwrap();
    PodPolicy::default().info(&pod, &mut |_| None)
}

fn systemd_dir(uid: &str) -> String {
    format!("kubepods-burstable-pod{}.slice", uid.replace('-', "_"))
}

fn write_cgroup(dir: &Path, populated: bool, usage_usec: u64) {
    fs::write(dir.join("cpu.stat"), format!("usage_usec {usage_usec}\n")).unwrap();
    fs::write(
        dir.join("cgroup.events"),
        format!("populated {}\nfrozen 0\n", populated as u8),
    )
    .unwrap();
}

fn events(mut w: KataWatcher) -> mpsc::Receiver<LifecycleEvent> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        while let Ok(Some(ev)) = w.next_event() {
            if tx.send(ev).is_err() {
                break;
            }
        }
    });
    rx
}

fn recv(rx: &mpsc::Receiver<LifecycleEvent>) -> LifecycleEvent {
    rx.recv_timeout(Duration::from_secs(5)).expect("an event")
}

#[test]
fn kata_pod_is_metered_with_identity_and_overhead_runc_is_not() {
    let root = tempfile::tempdir().unwrap();
    let w = KataWatcher::new(root.path(), vec![]).unwrap();
    let pods = w.pod_sender();
    let rx = events(w);
    pods.send(PodUpdate::Upsert(Box::new(info(RUNC_UID, "runc"))));
    pods.send(PodUpdate::Upsert(Box::new(info(UID, "kata-fc"))));

    // kubelet creates the QoS slice on first use, then the pod slices.
    let qos = root.path().join("kubepods-burstable.slice");
    fs::create_dir(&qos).unwrap();
    thread::sleep(Duration::from_millis(50));
    let runc = qos.join(systemd_dir(RUNC_UID));
    fs::create_dir(&runc).unwrap();
    write_cgroup(&runc, true, 0);
    let kata = qos.join(systemd_dir(UID));
    fs::create_dir(&kata).unwrap();
    // The VM is booting by the time the agent looks: CPU already used.
    write_cgroup(&kata, true, 700_000);

    let start = recv(&rx);
    assert_eq!(start.kind, LifecycleKind::Start);
    assert_eq!(start.sandbox_id, UID, "the runc pod is never reported");
    assert!(!start.partial_start);
    let meta = start.meta.as_ref().expect("pod metadata");
    assert!(meta.cgroup_fresh);

    let mut c = Collector::new("node-1", "kata");
    assert!(c.handle(&start).is_none());
    thread::sleep(Duration::from_millis(20));
    write_cgroup(&runc, false, 9_000_000);
    write_cgroup(&kata, false, 3_700_000);
    let stop = recv(&rx);
    assert_eq!(stop.kind, LifecycleKind::Stop);
    let i = c.handle(&stop).expect("an interval");

    // Zero baseline: the boot CPU before the first look counts too.
    assert_eq!(i.resources.cpu_usage_usec, 3_700_000);
    assert_eq!(i.runtime, "kata");
    assert_eq!(i.identity.tenant.as_deref(), Some("acme"));
    assert_eq!(i.identity.session.as_deref(), Some("sess-1"));
    assert_eq!(i.identity.labels["k8s.namespace"], "team-a");
    assert_eq!(i.resources.vcpu_alloc, 2);
    assert_eq!(i.resources.mem_alloc_bytes, 1 << 30);
    assert_eq!(i.resources.overhead_cpu_millis, 250);
    assert_eq!(i.resources.overhead_mem_bytes, 160 << 20);
    assert!(i.flags.is_empty(), "{:?}", i.flags);
    assert!(rx.recv_timeout(Duration::from_millis(200)).is_err());
}

#[test]
fn start_waits_for_late_metadata_and_keeps_the_cgroup_time() {
    let root = tempfile::tempdir().unwrap();
    let w = KataWatcher::new(root.path(), vec![]).unwrap();
    let pods = w.pod_sender();
    let rx = events(w);

    // cgroupfs layout, pod directly under the root (Guaranteed QoS).
    let dir = root.path().join(format!("pod{UID}"));
    fs::create_dir(&dir).unwrap();
    write_cgroup(&dir, true, 0);
    let before = mvmeter_agent::now_ms();
    assert!(rx.recv_timeout(Duration::from_millis(300)).is_err());
    pods.send(PodUpdate::Upsert(Box::new(info(UID, "kata"))));
    let start = recv(&rx);
    assert_eq!(start.kind, LifecycleKind::Start);
    assert!(
        start.at_ms <= before + 50,
        "start is when the cgroup filled"
    );
}

#[test]
fn running_pods_at_startup_are_partial() {
    let root = tempfile::tempdir().unwrap();
    let dir = root
        .path()
        .join(format!("kubepods-pod{}.slice", UID.replace('-', "_")));
    fs::create_dir(&dir).unwrap();
    write_cgroup(&dir, true, 5_000);
    let w = KataWatcher::new(root.path(), vec![info(UID, "kata-qemu")]).unwrap();
    let rx = events(w);
    let start = recv(&rx);
    assert!(start.partial_start);
    assert!(!start.meta.unwrap().cgroup_fresh);
}

/// Serve one canned HTTP response per connection, in order, and hand back
/// each request line.
fn fake_api(responses: Vec<(u16, String)>) -> (String, mpsc::Receiver<String>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        for (status, body) in responses {
            let (mut s, _) = listener.accept().unwrap();
            let mut r = BufReader::new(s.try_clone().unwrap());
            let mut line = String::new();
            r.read_line(&mut line).unwrap();
            let _ = tx.send(line.trim().to_string());
            loop {
                let mut h = String::new();
                r.read_line(&mut h).unwrap();
                if h.trim().is_empty() {
                    break;
                }
            }
            write!(
                s,
                "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{body}"
            )
            .unwrap();
        }
    });
    (url, rx)
}

#[test]
fn client_lists_then_watches_this_nodes_pods() {
    let list = format!(
        r#"{{"kind":"PodList","metadata":{{"resourceVersion":"100"}},"items":[{}]}}"#,
        pod_json(UID, "kata")
    );
    let one = |kind: &str, rv: &str| {
        let mut pod: serde_json::Value = serde_json::from_str(&pod_json(RUNC_UID, "runc")).unwrap();
        pod["metadata"]["resourceVersion"] = rv.into();
        serde_json::json!({ "type": kind, "object": pod }).to_string()
    };
    let watch = [
        one("ADDED", "101"),
        one("DELETED", "102"),
        r#"{"type":"BOOKMARK","object":{"metadata":{"resourceVersion":"105"}}}"#.into(),
    ]
    .join("\n");
    let gone = r#"{"type":"ERROR","object":{"kind":"Status","code":410}}"#.to_string();
    let (url, reqs) = fake_api(vec![
        (200, list),
        (200, watch),
        (200, gone),
        (403, "{}".into()),
    ]);
    let client = Client::new(KubeConfig::url(&url)).unwrap();

    let (pods, version) = client.list_pods("node-1").unwrap();
    assert_eq!(version, "100");
    assert_eq!(pods[0].metadata.uid, UID);
    assert_eq!(
        reqs.recv().unwrap(),
        "GET /api/v1/pods?fieldSelector=spec.nodeName%3Dnode-1 HTTP/1.1"
    );

    let mut seen = vec![];
    let end = client
        .watch_pods("node-1", &version, &mut |ev| {
            seen.push(match ev {
                WatchEvent::Upsert(p) => format!("up {}", p.metadata.uid),
                WatchEvent::Deleted(p) => format!("del {}", p.metadata.uid),
            })
        })
        .unwrap();
    assert_eq!(seen, [format!("up {RUNC_UID}"), format!("del {RUNC_UID}")]);
    assert_eq!(end, WatchEnd::Closed("105".into()));
    let req = reqs.recv().unwrap();
    assert!(
        req.contains("watch=1") && req.contains("resourceVersion=100"),
        "{req}"
    );

    let end = client.watch_pods("node-1", "105", &mut |_| {}).unwrap();
    assert_eq!(end, WatchEnd::Expired);

    // A RuntimeClass the agent may not read: no handler, and it is cached.
    assert_eq!(client.handler_of("secure"), None);
    assert_eq!(client.handler_of("secure"), None);
}

#[test]
fn runtime_class_lookups_survive_a_failing_api_server() {
    let ok = r#"{"handler":"kata-fc"}"#.to_string();
    let (url, reqs) = fake_api(vec![(503, "{}".into()), (200, ok)]);
    let client = Client::new(KubeConfig::url(&url)).unwrap();
    assert_eq!(client.handler_of("secure").as_deref(), Some("kata-fc"));
    assert_eq!(reqs.iter().count(), 2);
    // Kept, without asking again (the server is gone).
    assert_eq!(client.handler_of("secure").as_deref(), Some("kata-fc"));
}

#[test]
fn a_second_run_in_the_same_pod_cgroup_counts_only_its_own_cpu() {
    let root = tempfile::tempdir().unwrap();
    let w = KataWatcher::new(root.path(), vec![]).unwrap();
    let pods = w.pod_sender();
    let rx = events(w);
    pods.send(PodUpdate::Upsert(Box::new(info(UID, "kata-fc"))));
    let cg = root.path().join(systemd_dir(UID));
    fs::create_dir(&cg).unwrap();
    let mut c = Collector::new("node-1", "kata");
    let mut cpu = vec![];
    // The second VM has used 2 s before the agent looks.
    for (populated, usage) in [
        (true, 1_000_000),
        (false, 9_000_000),
        (true, 11_000_000),
        (false, 12_000_000),
    ] {
        write_cgroup(&cg, populated, usage);
        let ev = recv(&rx);
        cpu.extend(c.handle(&ev).map(|i| i.resources.cpu_usage_usec));
        thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(cpu, [9_000_000, 3_000_000]);
    // A third one came and went between two looks.
    write_cgroup(&cg, false, 12_500_000);
    let (start, stop) = (recv(&rx), recv(&rx));
    assert!(start.missed_start);
    c.handle(&start);
    let i = c.handle(&stop).unwrap();
    assert_eq!(i.resources.cpu_usage_usec, 500_000);
}
