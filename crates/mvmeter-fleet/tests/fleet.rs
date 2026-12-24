use std::collections::BTreeMap;

use mvmeter_core::{
    AllocationPolicy, Identity, PriceModel, RateCard, Resources, SandboxState, UsageInterval,
};
use mvmeter_fleet::{
    alloc::{allocate, AllocationConfig},
    host::Host,
    pull_once,
    reconcile::{reconcile, Bill},
    FleetStore, LocalSource,
};
use mvmeter_store::SqliteLedger;

const GIB: u64 = 1 << 30;
const HOUR: u64 = 3_600_000;

fn iv(id: &str, node: &str, tenant: Option<&str>, start_ms: u64, end_ms: u64) -> UsageInterval {
    UsageInterval {
        interval_id: id.into(),
        sandbox_id: format!("vm-{id}"),
        node: node.into(),
        runtime: "firecracker".into(),
        state: SandboxState::Running,
        start_ms,
        end_ms,
        identity: Identity {
            tenant: tenant.map(String::from),
            ..Default::default()
        },
        resources: Resources {
            vcpu_alloc: 2,
            mem_alloc_bytes: 4 * GIB,
            cpu_usage_usec: (end_ms - start_ms) * 1000, // one vCPU busy
            mem_peak_bytes: 2 * GIB,
            ..Default::default()
        },
        flags: vec![],
        run_start_ms: None,
    }
}

/// $1 per vCPU-hour and $0.25 per GiB-hour keeps the arithmetic readable.
fn model() -> PriceModel {
    PriceModel::from(RateCard {
        node_type: "test".into(),
        vcpu_second: 1.0 / 3600.0,
        gib_second: 0.25 / 3600.0,
        gb_month_stored: 0.0,
        gb_egress: 0.0,
        snapshot_gb_month: None,
        object_gb_month: None,
    })
}

fn host(vcpus: u32, gib: u64) -> Host {
    Host {
        vcpus,
        mem_bytes: gib * GIB,
        boot_ms: 0,
    }
}

#[test]
fn pulls_are_incremental_idempotent_and_survive_a_replaced_ledger() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("node.db");
    let mut node = SqliteLedger::open(&path).unwrap();
    for n in 0..7 {
        node.append(&iv(&format!("a{n}"), "node-1", Some("acme"), n, n + 1))
            .unwrap();
    }
    let mut src = LocalSource::new(&path);
    src.host = Some(host(8, 32));
    let mut fleet = FleetStore::in_memory().unwrap();

    // Pages of 3, at most 2 pages per round: the first round falls behind.
    let s = pull_once(&mut fleet, &src, 3, 2, 1_000).unwrap();
    assert_eq!((s.added, s.cursor, s.behind), (6, 6, true));
    let s = pull_once(&mut fleet, &src, 3, 2, 2_000).unwrap();
    assert_eq!((s.added, s.cursor, s.behind), (1, 7, false));
    let s = pull_once(&mut fleet, &src, 3, 2, 3_000).unwrap();
    assert_eq!((s.received, s.added), (0, 0));
    assert_eq!(fleet.ledger().len().unwrap(), 7);

    // Node info is an uptime heartbeat.
    let boots = fleet.nodes_in(0, u64::MAX).unwrap();
    assert_eq!(boots.len(), 1);
    assert_eq!(
        (boots[0].first_seen_ms, boots[0].last_seen_ms),
        (1_000, 3_000)
    );

    // The node's ledger is replaced (disk wiped, re-imported): new ID, so
    // the cursor starts over, and the overlap is deduplicated by ID.
    drop(node);
    std::fs::remove_file(&path).unwrap();
    let mut node = SqliteLedger::open(&path).unwrap();
    node.append(&iv("a0", "node-1", Some("acme"), 0, 1))
        .unwrap();
    node.append(&iv("b0", "node-1", Some("acme"), 9, 10))
        .unwrap();
    let s = pull_once(&mut fleet, &src, 3, 2, 4_000).unwrap();
    assert_eq!((s.received, s.added, s.cursor), (2, 1, 2));
    assert_eq!(fleet.ledger().len().unwrap(), 8);
}

#[test]
fn the_fleet_store_is_a_plain_ledger() {
    let dir = tempfile::tempdir().unwrap();
    let node_path = dir.path().join("node.db");
    let fleet_path = dir.path().join("fleet.db");
    SqliteLedger::open(&node_path)
        .unwrap()
        .append(&iv("x", "n", Some("acme"), 0, 10))
        .unwrap();
    let mut fleet = FleetStore::open(&fleet_path).unwrap();
    pull_once(&mut fleet, &LocalSource::new(&node_path), 100, 10, 1).unwrap();
    drop(fleet);
    let all = mvmeter_store::read(&fleet_path, 0).unwrap();
    assert_eq!(all.len(), 1);
}

#[test]
fn intervals_are_clipped_to_the_window() {
    let model = model();
    let cfg = AllocationConfig::default();
    // 2 vCPU + 4 GiB = $3/hour, running 2 hours, window covers the 2nd half.
    let i = iv("a", "n", Some("acme"), 0, 2 * HOUR);
    let r = allocate(&[i], &[], &model, &cfg, HOUR, 3 * HOUR);
    assert_eq!(r.rows.len(), 1);
    assert!((r.rows[0].compute - 2.0).abs() < 1e-9);
    assert!((r.rows[0].memory - 1.0).abs() < 1e-9);
    assert_eq!(r.nodes_without_capacity, ["n"]);
}

#[test]
fn shared_pools_follow_their_policies() {
    let model = model();
    let mut warm = iv("w", "node-1", None, 0, HOUR);
    warm.identity.labels.insert("pool".into(), "warm".into());
    let mut big = iv("b", "node-1", Some("big"), 0, HOUR);
    big.resources.vcpu_alloc = 6; // $6 + $1 = $7
    let small = iv("s", "node-1", Some("small"), 0, HOUR); // $2 + $1 = $3
    let intervals = vec![warm, big, small];
    // 16 vCPU + 32 GiB for one hour = $24.
    let nodes = vec![mvmeter_fleet::NodeBoot {
        node: "node-1".into(),
        boot_ms: 0,
        vcpus: 16,
        mem_bytes: 32 * GIB,
        instance_id: Some("i-1".into()),
        first_seen_ms: 0,
        last_seen_ms: HOUR,
    }];

    // Defaults: pools are their own rows, nothing hidden in tenants.
    let r = allocate(
        &intervals,
        &nodes,
        &model,
        &AllocationConfig::default(),
        0,
        HOUR,
    );
    let row = |r: &mvmeter_fleet::FleetReport, o: &str| {
        r.rows
            .iter()
            .find(|x| x.owner == o)
            .cloned()
            .unwrap_or_default()
    };
    assert!((row(&r, "big").total - 7.0).abs() < 1e-9);
    assert!((row(&r, "(warm pool)").warm_pool - 3.0).abs() < 1e-9);
    assert!((row(&r, "(idle capacity)").idle_capacity - 11.0).abs() < 1e-9);
    assert!(
        (r.totals.total - 24.0).abs() < 1e-9,
        "everything adds up to capacity"
    );
    assert!((r.capacity() - 24.0).abs() < 1e-9);

    // Spread by allocation: big holds 70% of allocated cost.
    let mut cfg = AllocationConfig::default();
    cfg.warm_pool.as_mut().unwrap().policy = AllocationPolicy::ByAllocated;
    cfg.idle_capacity = AllocationPolicy::ByAllocated;
    let r = allocate(&intervals, &nodes, &model, &cfg, 0, HOUR);
    assert_eq!(r.rows.len(), 2);
    assert!((row(&r, "big").total - 7.0 * 24.0 / 10.0).abs() < 1e-9);
    assert!((r.totals.total - 24.0).abs() < 1e-9);

    // VMM reservation: 0.5 vCPU + 1 GiB per sandbox = $0.75/hour each,
    // carved out of idle capacity.
    let mut cfg = AllocationConfig::default();
    cfg.vmm_overhead.cpu_millis = 500;
    cfg.vmm_overhead.mem_bytes = GIB;
    let r = allocate(&intervals, &nodes, &model, &cfg, 0, HOUR);
    assert!((row(&r, "small").vmm_overhead - 0.75).abs() < 1e-9);
    assert!((row(&r, "(warm pool)").warm_pool - 3.75).abs() < 1e-9);
    assert!((row(&r, "(idle capacity)").idle_capacity - (11.0 - 3.0 * 0.75)).abs() < 1e-9);
    assert!((r.totals.total - 24.0).abs() < 1e-9);

    // ...or charged to the platform team.
    cfg.vmm_overhead.policy = Some(AllocationPolicy::ToOwner {
        owner: "platform".into(),
    });
    let r = allocate(&intervals, &nodes, &model, &cfg, 0, HOUR);
    assert_eq!(row(&r, "small").vmm_overhead, 0.0);
    assert!((row(&r, "platform").vmm_overhead - 1.5).abs() < 1e-9);
}

#[test]
fn by_used_follows_cpu_and_memory_actually_used() {
    let model = model();
    let mut busy = iv("busy", "n", Some("busy"), 0, HOUR);
    busy.resources.cpu_usage_usec = 2 * HOUR * 1000; // both vCPUs
    let mut lazy = iv("lazy", "n", Some("lazy"), 0, HOUR);
    lazy.resources.cpu_usage_usec = 0;
    lazy.resources.mem_peak_bytes = 0;
    let nodes = vec![mvmeter_fleet::NodeBoot {
        node: "n".into(),
        boot_ms: 0,
        vcpus: 8,
        mem_bytes: 16 * GIB,
        instance_id: None,
        first_seen_ms: 0,
        last_seen_ms: HOUR,
    }];
    let cfg = AllocationConfig {
        idle_capacity: AllocationPolicy::ByUsed,
        ..Default::default()
    };
    let r = allocate(&[busy, lazy], &nodes, &model, &cfg, 0, HOUR);
    let lazy = r.rows.iter().find(|x| x.owner == "lazy").unwrap();
    assert_eq!(lazy.idle_capacity, 0.0);
    assert!((r.totals.total - 12.0).abs() < 1e-9);
}

#[test]
fn config_comes_from_the_price_model_file() {
    let c = AllocationConfig::from_price_model_json(
        r#"{"default": {"node_type":"x","vcpu_second":1,"gib_second":0,"gb_month_stored":0,"gb_egress":0},
            "allocation": {"group_by": "label:team",
                           "vmm_overhead": {"mem_bytes": 33554432},
                           "warm_pool": null,
                           "idle_capacity": {"kind": "by_allocated"}}}"#,
    )
    .unwrap();
    assert_eq!(c.group_by, "label:team");
    assert!(c.warm_pool.is_none());
    assert_eq!(c.idle_capacity, AllocationPolicy::ByAllocated);
    // No section: defaults.
    let d = AllocationConfig::from_price_model_json(r#"{"node_type":"x"}"#).unwrap();
    assert_eq!(d, AllocationConfig::default());
    assert!(
        AllocationConfig::from_price_model_json(r#"{"allocation":{"group_by":"colour"}}"#).is_err()
    );
    assert!(AllocationConfig::from_price_model_json(
        r#"{"allocation":{"warm_pool":{"match":{},"policy":{"kind":"by_used"}}}}"#
    )
    .is_err());
}

/// The M2 exit test, simulated: a month of a small fleet with nodes coming
/// and going, an aggregator pulling every 30 s, and a bill computed from
/// the instance price. The meter has to land within 5% of the bill.
#[test]
fn a_simulated_month_reconciles_within_five_percent() {
    // m7i.2xlarge-like: 8 vCPU, 32 GiB, $0.4032/hour. Split two thirds to
    // vCPU and one third to memory.
    let hourly = 0.4032;
    let card = RateCard {
        node_type: "m7i.2xlarge".into(),
        vcpu_second: hourly * 2.0 / 3.0 / 8.0 / 3600.0,
        gib_second: hourly / 3.0 / 32.0 / 3600.0,
        gb_month_stored: 0.08,
        gb_egress: 0.09,
        snapshot_gb_month: None,
        object_gb_month: None,
    };
    let model = PriceModel::from(card);
    let month = 30 * 24 * HOUR;
    // (node, instance, boot, shutdown): two long-lived, one scaled in mid
    // month, one scaled out for a week.
    let fleet_nodes = [
        ("node-a", "i-a", 0, month),
        ("node-b", "i-b", 0, month),
        ("node-c", "i-c", 0, month / 2),
        ("node-d", "i-d", 10 * 24 * HOUR, 17 * 24 * HOUR),
    ];
    let mut fleet = FleetStore::in_memory().unwrap();
    let mut bill = Bill::default();
    let pull_every = 30_000;
    let mut seq = 0u64;
    for (node, inst, up, down) in fleet_nodes {
        let info = mvmeter_fleet::NodeInfo {
            node: node.into(),
            ledger_id: format!("ledger-{node}"),
            vcpus: 8,
            mem_bytes: 32 * GIB,
            boot_ms: up,
            instance_id: Some(inst.into()),
            max_seq: 0,
            open: None,
        };
        // Heartbeats at each pull while the node is up.
        let mut t = up.next_multiple_of(pull_every);
        while t < down {
            fleet.observe_node(&info, t).unwrap();
            t += pull_every;
        }
        // Sandboxes: back-to-back 20-minute runs, two at a time.
        let mut intervals = Vec::new();
        let mut t = up;
        while t + 20 * 60_000 <= down {
            for slot in 0..2 {
                seq += 1;
                intervals.push(iv(
                    &format!("{node}-{seq}"),
                    node,
                    Some(["acme", "globex"][slot]),
                    t,
                    t + 20 * 60_000,
                ));
            }
            t += 20 * 60_000;
        }
        fleet
            .ingest(
                &mvmeter_fleet::IntervalsPage {
                    node: node.into(),
                    ledger_id: info.ledger_id.clone(),
                    next: intervals.len() as i64,
                    max: intervals.len() as i64,
                    intervals,
                },
                down,
            )
            .unwrap();
        // EC2 bills per second while running.
        bill.lines
            .insert(inst.into(), hourly * (down - up) as f64 / HOUR as f64);
    }

    let intervals = fleet.intervals_in(0, month).unwrap();
    let nodes = fleet.nodes_in(0, month).unwrap();
    let report = allocate(
        &intervals,
        &nodes,
        &model,
        &AllocationConfig::default(),
        0,
        month,
    );
    let r = reconcile(&report.nodes, &bill, 5.0);
    assert!(r.passes(), "metered {} vs billed {}", r.metered, r.billed);
    assert!(r.rows.iter().all(|row| row.status() == "ok"));
    // Heartbeats every 30 s lose at most one period per boot.
    assert!(r.diff_pct().unwrap().abs() < 0.1);

    // A node without an agent shows up as unmetered and fails the gate.
    bill.lines.insert("i-rogue".into(), hourly * 24.0 * 30.0);
    let r = reconcile(&report.nodes, &bill, 5.0);
    assert!(!r.passes());
    let rogue = r.rows.iter().find(|x| x.node == "i-rogue").unwrap();
    assert_eq!(rogue.status(), "not metered");

    // Capacity decomposes: tenants + idle capacity = what the nodes cost.
    let by_owner: BTreeMap<_, _> = report
        .rows
        .iter()
        .map(|r| (r.owner.as_str(), r.total))
        .collect();
    assert!(by_owner["acme"] > 0.0 && by_owner["(idle capacity)"] > 0.0);
    assert!((report.totals.total - report.capacity()).abs() < 1e-6);
}

#[test]
fn a_clock_step_is_not_a_reboot() {
    let mut fleet = FleetStore::in_memory().unwrap();
    let info = |boot_ms| mvmeter_fleet::NodeInfo {
        node: "n".into(),
        ledger_id: "l".into(),
        vcpus: 4,
        mem_bytes: 1 << 30,
        boot_ms,
        instance_id: Some("i-1".into()),
        max_seq: 0,
        open: None,
    };
    fleet.observe_node(&info(1_000), 10_000).unwrap();
    // The clock is stepped by a few seconds either way.
    fleet.observe_node(&info(4_000), 20_000).unwrap();
    fleet.observe_node(&info(500), 30_000).unwrap();
    let boots = fleet.nodes_in(0, 100_000).unwrap();
    assert_eq!(boots.len(), 1);
    assert_eq!(boots[0].up_ms_in(0, 100_000), 29_000);
    // A real reboot begins after the last answer.
    fleet.observe_node(&info(40_000), 50_000).unwrap();
    let boots = fleet.nodes_in(0, 100_000).unwrap();
    assert_eq!(boots.len(), 2);
    let up: u64 = boots.iter().map(|b| b.up_ms_in(0, 100_000)).sum();
    assert_eq!(up, 39_000);
}

#[test]
fn overlapping_boots_already_stored_count_once() {
    let fleet = FleetStore::in_memory().unwrap();
    fleet
        .ledger()
        .connection()
        .execute_batch(
            "INSERT INTO fleet_nodes VALUES ('n', 1000, 4, 1, NULL, 1000, 10000);
             INSERT INTO fleet_nodes VALUES ('n', 4000, 8, 2, 'i', 10000, 20000);",
        )
        .unwrap();
    let boots = fleet.nodes_in(0, 100_000).unwrap();
    assert_eq!(boots.len(), 1);
    assert_eq!(boots[0].up_ms_in(0, 100_000), 19_000);
    assert_eq!(
        (boots[0].vcpus, boots[0].instance_id.as_deref()),
        (8, Some("i"))
    );
}

/// A node whose sandbox has not closed its interval yet.
struct Node {
    db: LocalSource,
    open: Option<Vec<UsageInterval>>,
}

impl mvmeter_fleet::Source for Node {
    fn label(&self) -> String {
        self.db.label()
    }
    fn node(&self) -> Result<mvmeter_fleet::NodeInfo, mvmeter_fleet::pull::BoxError> {
        let mut info = self.db.node()?;
        info.open = self.open.clone();
        Ok(info)
    }
    fn page(
        &self,
        after: i64,
        limit: u32,
    ) -> Result<mvmeter_fleet::IntervalsPage, mvmeter_fleet::pull::BoxError> {
        self.db.page(after, limit)
    }
}

#[test]
fn a_sandbox_still_running_is_not_idle_capacity() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("node.db");
    let mut ledger = SqliteLedger::open(&path).unwrap();
    let mut db = LocalSource::new(&path);
    db.node = Some("node-1".into());
    db.host = Some(host(2, 4)); // exactly one sandbox: $3 an hour
    let mut fleet = FleetStore::in_memory().unwrap();

    let vm = |id: &str, start_ms, end_ms| UsageInterval {
        sandbox_id: "vm".into(),
        ..iv(id, "node-1", Some("acme"), start_ms, end_ms)
    };
    // What acme pays and what is idle, over the first two hours.
    let cost = |fleet: &FleetStore| {
        let mut all = fleet.intervals_in(0, 2 * HOUR).unwrap();
        let open = fleet.open_by_node().unwrap().into_values().flatten();
        all.extend(mvmeter_fleet::open::not_closed(open.collect(), &all));
        let nodes = fleet.nodes_in(0, 2 * HOUR).unwrap();
        let cfg = AllocationConfig::default();
        let r = allocate(&all, &nodes, &model(), &cfg, 0, 2 * HOUR);
        let of = |o: &str| {
            r.rows
                .iter()
                .find(|r| r.owner == o)
                .map_or(0.0, |r| r.total)
        };
        (of("acme"), of("(idle capacity)"))
    };
    let near = |got: (f64, f64), want: (f64, f64)| {
        assert!(
            (got.0 - want.0).abs() < 1e-6 && (got.1 - want.1).abs() < 1e-6,
            "{got:?}, not {want:?}"
        );
    };

    // Half an hour in: nothing in the ledger, but the node is busy.
    let mut node = Node {
        db,
        open: Some(vec![vm("open", 0, HOUR / 2)]),
    };
    pull_once(&mut fleet, &node, 100, 10, HOUR / 2).unwrap();
    assert_eq!(fleet.ledger().len().unwrap(), 0, "the ledger stays exact");
    near(cost(&fleet), (1.5, 0.0));

    // It closed between the two reads of one pull: both have it, paid once.
    ledger.append(&vm("closed", 0, HOUR)).unwrap();
    node.open = Some(vec![vm("open", 0, HOUR)]);
    pull_once(&mut fleet, &node, 100, 10, HOUR).unwrap();
    near(cost(&fleet), (3.0, 0.0));

    // The next interval goes on from there; an answer that still has the old
    // start only adds what the ledger does not cover.
    for start in [HOUR, 0] {
        node.open = Some(vec![vm("open", start, HOUR * 3 / 2)]);
        pull_once(&mut fleet, &node, 100, 10, HOUR * 3 / 2).unwrap();
        near(cost(&fleet), (4.5, 0.0));
    }

    // It stopped: the time after that is idle.
    ledger.append(&vm("last", HOUR, HOUR * 3 / 2)).unwrap();
    node.open = Some(vec![]);
    pull_once(&mut fleet, &node, 100, 10, 2 * HOUR).unwrap();
    near(cost(&fleet), (4.5, 1.5));

    // A node on an older version does not keep an answer it can't renew.
    node.open = None;
    pull_once(&mut fleet, &node, 100, 10, 2 * HOUR).unwrap();
    assert!(fleet.open_by_node().unwrap().is_empty());
}
