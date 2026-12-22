# CloudEvents export

Metrics ([metrics.md](metrics.md)) are cumulative counters for dashboards.
Billing and metering systems usually want the raw usage instead: one record
per billable unit, which they aggregate, price and invoice themselves.
`mvmeter export --format cloudevents` emits one [CloudEvents
1.0](https://github.com/cloudevents/spec/blob/v1.0.2/cloudevents/spec.md)
event per usage interval, in JSON structured mode, so it can feed
[OpenMeter](https://openmeter.io) or anything else that takes CloudEvents
(Knative, Argo Events, a queue behind an HTTP bridge).

```bash
# Print, one event per line (JSON lines)
mvmeter --rates prices.json export --format cloudevents --since 1h

# Push to OpenMeter
export MVMETER_EVENTS_HEADERS="authorization=Bearer%20$OPENMETER_TOKEN"
mvmeter --rates prices.json export --since 1h \
  --events-endpoint https://openmeter.example/api/v1/events
```

This document is the contract for the event format. Consumers inside this
repo (the fleet aggregator, for instance) should read events as described
here.

## Envelope

| Attribute | Value |
| --- | --- |
| `specversion` | `1.0` |
| `type` | `mvmeter.sandbox.usage.v1` |
| `source` | `<--source>/<node>`, default `mvmeter/<node>`. The node name is percent-encoded to stay a valid URI path segment. |
| `id` | The interval's `interval_id`. |
| `subject` | The billable entity: the identity field picked by `--subject` (`tenant` by default; also `session`, `task`, `sandbox`, `node`). Intervals with no value get `unattributed`. |
| `time` | When the interval ended, RFC 3339 UTC with milliseconds. |
| `datacontenttype` | `application/json` |

`id` is unique per node, and the node is in `source`, so `(source, id)`
identifies one interval across the fleet. Receivers that deduplicate on
that pair (OpenMeter does) can be sent the same interval any number of
times. Keep `--source` stable once events have been sent, or duplicates will
no longer be recognized.

The version in `type` changes only on a breaking change to `data`. New fields
may be added at any time; ignore the ones you don't know.

## `data`

`data` is the interval exactly as the ledger stores it (same field names as
[`spec/usage-interval.schema.json`](../spec/usage-interval.schema.json) and
[data-model.md](data-model.md)), with three additions.

```json
{
  "interval_id": "vm-a1-1734703331204-1",
  "sandbox_id": "vm-a1",
  "node": "node-1",
  "runtime": "firecracker",
  "state": "running",
  "start_ms": 1734703331204,
  "end_ms": 1734703359880,
  "start": "2024-12-20T14:02:11.204Z",
  "end": "2024-12-20T14:02:39.880Z",
  "identity": { "tenant": "acme", "session": "sess-9k2", "task": "build-4411", "labels": { "kind": "build" } },
  "resources": { "vcpu_alloc": 2, "cpu_usage_usec": 18400000, "mem_alloc_bytes": 4294967296, "net_tx_bytes": 52428800, "...": 0 },
  "usage": {
    "duration_seconds": 28.676,
    "cpu_allocated_seconds": 57.352,
    "cpu_used_seconds": 18.4,
    "cpu_idle_seconds": 38.952,
    "memory_allocated_gib_seconds": 114.704,
    "net_egress_bytes": 52428800,
    "active_ratio": 0.3208
  },
  "cost": {
    "currency": "USD",
    "compute": 0.00053824,
    "memory": 0.00012064,
    "storage": 0.0,
    "egress": 0.0037748736,
    "overhead": 0.0,
    "snapshot": 0.0,
    "idle_compute": 0.00036556,
    "total": 0.0044337536
  }
}
```

- **`start`, `end`**: `start_ms` and `end_ms` as RFC 3339 UTC.
- **`usage`**: quantities ready to sum. `cpu_allocated_seconds` is
  `vcpu_alloc × duration` while `running` and 0 when paused or snapshotted
  (they hold no vCPUs). `cpu_idle_seconds` is allocated minus used, floored
  at 0. `memory_allocated_gib_seconds` is `mem_alloc_bytes` in GiB × duration
  while running or paused, and 0 when snapshotted (nothing is held in
  memory). `net_egress_bytes` repeats `resources.net_tx_bytes`.
- **`cost`**: the interval priced with `--rates` (see
  [data-model.md](data-model.md)). `total` is compute + memory + storage +
  egress + overhead + snapshot; `idle_compute` is the part of `compute` spent idle, not
  an extra charge. Figures are floating point in the price model's currency.

`flags` and `identity.labels` are left out when empty, and `overhead_*`
resources when zero, as in the ledger.

## Pushing

`--events-endpoint` (or `MVMETER_EVENTS_ENDPOINT`) POSTs the events instead
of printing them, in batches of `--batch-size` (default 100) as
`application/cloudevents-batch+json`, a JSON array of structured events.
`--batch-size 1` sends each event alone as `application/cloudevents+json`,
for receivers that don't take batches. Any 2xx answer counts as accepted. If a
batch fails, the command stops and says how many events went through; run it
again, and the receiver drops the ones it already has.

| Flag | Environment variable | Notes |
| --- | --- | --- |
| `--events-endpoint` | `MVMETER_EVENTS_ENDPOINT` | `http://` or `https://` |
| `--events-headers` | `MVMETER_EVENTS_HEADERS` | `k=v,k2=v2`, values percent-encoded. Use the variable for tokens, so they stay out of `ps`. |
| `--subject` | | `tenant` (default), `session`, `task`, `sandbox`, `node` |
| `--source` | | default `mvmeter` |
| `--batch-size` | | default 100 |
| `--events-checkpoint` | `MVMETER_EVENTS_CHECKPOINT` | cursor file; see [below](#send-only-whats-new) |
| `--ca-cert`, `--client-cert`, `--client-key`, `--require-post-quantum`, `--timeout-secs` | flags only | Same TLS client as the OTLP push, post-quantum key exchange included ([metrics.md](metrics.md#post-quantum-tls)). |

The TLS options are shared with the OTLP push, but the
`OTEL_EXPORTER_OTLP_*` variables are deliberately not used here: an API key
or client certificate meant for the OpenTelemetry collector is never sent to
the events endpoint. Pass the TLS flags explicitly for the events push.
`--endpoint` (OTLP) cannot be combined with `--format cloudevents`.

### Send only what's new

With `--events-checkpoint <file>`, each run sends only the intervals added
to the ledger since the last successful one:

```bash
# every 5 minutes
*/5 * * * * mvmeter --rates /etc/mvmeter/prices.json export \
  --events-checkpoint /var/lib/mvmeter/events.checkpoint.json \
  --events-endpoint https://openmeter.example/api/v1/events
```

- The file holds the ledger's ID and the last row (`seq`) delivered:
  `{"ledger_id":"…","seq":1234}`. It is rewritten atomically after every
  batch the receiver accepts, so if a push fails the next run resends from
  the failed batch on, never skipping anything.
- It needs a SQLite ledger (the default). Move a JSON-lines ledger over with
  `mvmeter import` first.
- A recreated ledger gets a new ID, and the run sends it from the start
  instead of skipping its first rows. A missing checkpoint file also means
  "from the start", so the first run sends the whole history; add `--since`
  to that run to skip old intervals (they are passed over for good, not
  held back).
- Intervals are priced against the whole ledger, so `billing.minimum_secs`
  lands on each sandbox's real first interval even when that interval went
  out in an earlier run.
- Without `--events-endpoint` it prints the new events and moves the cursor
  on, for piping into another sender.
- Two runs at once may both send the same rows. The receiver's
  deduplication absorbs that, but don't schedule overlapping runs on
  purpose.

### Without a checkpoint

The ledger keeps every interval, so a stateless run can push an overlapping
window instead:

```bash
# every 10 minutes, look back an hour; duplicates are dropped by (source, id)
*/10 * * * * mvmeter --rates /etc/mvmeter/prices.json export --since 1h \
  --events-endpoint https://openmeter.example/api/v1/events
```

The window has to be shorter than the receiver's deduplication window, and
longer than the gap between runs plus any delay before intervals land in the
ledger. Intervals can land late: after the agent was down, or the ledger could
not be written, they carry the time they happened, which can be before the
window. `--events-checkpoint` goes by the order they were written and doesn't
miss them.

## OpenMeter

Point `--events-endpoint` at `/api/v1/events` and define meters on the
event type. Meter values and `groupBy` take JSONPath into `data`:

```yaml
meters:
  - slug: sandbox_vcpu_seconds
    eventType: mvmeter.sandbox.usage.v1
    aggregation: SUM
    valueProperty: $.usage.cpu_allocated_seconds
    groupBy:
      node: $.node
      state: $.state
      runtime: $.runtime
  - slug: sandbox_memory_gib_seconds
    eventType: mvmeter.sandbox.usage.v1
    aggregation: SUM
    valueProperty: $.usage.memory_allocated_gib_seconds
  - slug: sandbox_egress_bytes
    eventType: mvmeter.sandbox.usage.v1
    aggregation: SUM
    valueProperty: $.usage.net_egress_bytes
  - slug: sandbox_cost
    eventType: mvmeter.sandbox.usage.v1
    aggregation: SUM
    valueProperty: $.cost.total
    groupBy:
      session: $.identity.session
```

`subject` becomes OpenMeter's subject (the customer), so choose `--subject`
to match how customers are keyed there.

## Model token events

With `--spans`, one `mvmeter.model.usage.v1` event per model call follows
the interval events. Schema in [tokens.md](tokens.md#metrics-and-cloudevents).

## Caveats

- **Meter quantities, not `cost`, if you price elsewhere.** `cost` is
  mvmeter's own estimate from `--rates`. A billing system with its own prices
  should meter `usage` and ignore `cost`.
- **Minimum billable time with `--since` alone.** Without a checkpoint,
  `billing.minimum_secs` applies to the earliest interval of each sandbox
  *in the intervals read*. A sandbox that started before the `--since`
  window has its first in-window interval treated as its first, so `cost`
  can come out higher than in a full export, and the first version a
  receiver keeps wins. Use `--events-checkpoint`, which prices against the
  whole ledger, or meter `usage` instead of `cost`.
- **Re-pricing doesn't reach events already sent.** A receiver that
  deduplicates keeps the first cost it saw for an interval.
