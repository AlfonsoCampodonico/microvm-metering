# Data model

The core unit is a **usage interval**: one sandbox, in one state, between two
lifecycle events. Intervals are raw measurements, append-only, never edited.
Cost is derived later, so history can be re-priced when rates or policies
change. Schema: [`spec/usage-interval.schema.json`](../spec/usage-interval.schema.json).

```json
{
  "interval_id": "vm-7f3a-1797778480711-1",
  "sandbox_id": "vm-7f3a",
  "node": "node-1",
  "runtime": "firecracker",
  "state": "running",
  "start_ms": 1797778480711,
  "end_ms": 1797778509387,
  "identity": {
    "tenant": "acme",
    "session": "sess-9k2",
    "task": "build-4411",
    "labels": {"kind": "build"}
  },
  "resources": {
    "vcpu_alloc": 2,
    "cpu_usage_usec": 18400000,
    "mem_alloc_bytes": 4294967296,
    "mem_peak_bytes": 1610612736,
    "disk_bytes": 0,
    "net_tx_bytes": 52428800,
    "net_rx_bytes": 314572800,
    "cpu_user_usec": 12000000,
    "cpu_system_usec": 6400000,
    "cpu_throttled_usec": 0,
    "mem_swap_peak_bytes": 0,
    "oom_kills": 0,
    "io_read_bytes": 104857600,
    "io_write_bytes": 20971520,
    "io_read_ops": 2100,
    "io_write_ops": 640,
    "net_tx_packets": 41000,
    "net_rx_packets": 230000
  },
  "flags": []
}
```

Where each resource comes from, and its caveats, is in
[collectors.md](collectors.md).

| Concept | Meaning |
| --- | --- |
| Usage interval | Raw measurement; append-only, never edited |
| Rate card | Price per vCPU-second, GiB-second, GB-month stored (optionally a separate GB-month for snapshots) and GB egress, per node type |
| Allocation policy | How overhead and idle capacity are spread: by allocated, by used, or to a named owner |
| Cost record | Interval × rate card × policy; can be rebuilt at any time |
| Rollup | All cost records for one tenant, session or task, plus (later) joined token spend |

## Pricing rules (current)

- `running`: pays for allocated vCPUs and memory for the whole interval.
- `paused`: pays for memory, not vCPUs.
- `snapshotted`: pays for neither vCPUs nor memory.
- Disk (`disk_bytes`: rootfs, overlay, snapshot) is priced per GB-month in
  every state, with a month counted as 30 days.
- Snapshot storage is priced per GB-month in every state, as its own
  `snapshot` component: `snapshot_bytes` (on the node) at
  `snapshot_gb_month` (default `gb_month_stored`), `snapshot_object_bytes`
  (object storage such as S3) at `object_gb_month` (default the snapshot
  rate). It is held from the snapshot until it is restored,
  discarded or deleted, also after the VMM exits; see
  [snapshots.md](snapshots.md).
- Egress is priced per GB the guest sent.
- Pod overhead (`overhead_cpu_millis`, `overhead_mem_bytes`, Kubernetes
  RuntimeClass overhead such as the Kata VMM and shim) is priced at the same
  vCPU and GiB rates but reported as its own `overhead` component: CPU while
  running, memory while running or paused. It is part of `total` unless the
  price model sets `"billing": {"exclude_overhead": true}`. It never counts
  toward `idle_compute`.
- `idle_compute` = compute cost × (1 − `active_ratio`), where
  `active_ratio` = CPU used ÷ (vCPUs allocated × wall seconds).

## Price model

`mvmeter --rates FILE` takes either a bare rate card (as in
[`examples/rates.json`](../examples/rates.json)) or a full price model
([`examples/price-model.json`](../examples/price-model.json)):

| Field | Meaning |
| --- | --- |
| `currency` | ISO 4217 code, exported as a metric label. Default `USD`. |
| `default` | Rate card for any node not listed in `nodes`. |
| `rate_cards` | Extra rate cards, one per `node_type`. |
| `nodes` | Node name → `node_type`, to price mixed fleets. |
| `billing.granularity_secs` | Round each interval up to a multiple of this. `0` bills exact milliseconds. Intervals that continue one another (`run_start_ms`) are rounded as one. |
| `billing.minimum_secs` | Minimum billable seconds, applied to each sandbox's first run: its earliest `running` interval that is not empty (or is flagged `missed_start`), with the ones that continue it. |
| `billing.exclude_overhead` | `true` leaves pod overhead unpriced. Default `false`: priced as the `overhead` component. |
| `adjustments` | Discounts or markups: `{name, match: {tenant, node, runtime, labels}, multiplier}`. All set fields must match; matching multipliers compound. |

Unknown fields are errors, so a misspelled `minimum_sec` is refused instead of
ignored. So are negative prices and two rate cards with the same `node_type`.

The idle share of compute always comes from the measured active ratio, so
rounding and minimums never make a sandbox look busier than it was.
