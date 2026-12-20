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
    "net_rx_bytes": 314572800
  },
  "flags": []
}
```

| Concept | Meaning |
| --- | --- |
| Usage interval | Raw measurement; append-only, never edited |
| Rate card | Price per vCPU-second, GiB-second, GB-month stored and GB egress, per node type |
| Allocation policy | How overhead and idle capacity are spread: by allocated, by used, or to a named owner |
| Cost record | Interval × rate card × policy; can be rebuilt at any time |
| Rollup | All cost records for one tenant, session or task, plus (later) joined token spend |

## Pricing rules (current)

- `running`: pays for allocated vCPUs and memory for the whole interval.
- `paused`: pays for memory, not vCPUs.
- `snapshotted`: pays for neither; snapshot storage is priced separately (planned).
- Egress is priced per GB the guest sent.
- `idle_compute` = compute cost × (1 − `active_ratio`), where
  `active_ratio` = CPU used ÷ (vCPUs allocated × wall seconds).
