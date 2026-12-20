# microvm-metering

Exact usage and cost metering for microVM sandboxes.

`microvm-metering` measures what each sandbox actually used, from lifecycle
events and host counters, and attributes that cost to the **tenant, session and
task** that caused it. Think of it as OpenCost for short-lived, idle-heavy,
VM-isolated workloads: agent sandboxes, CI builds, code-execution fleets.

> **Status: M0 spike.** The host agent meters Firecracker microVMs from the
> jailer's cgroup v2 tree and writes a local ledger; the CLI prices it, and
> `mvmeter fleet` pulls every node into one store, allocates shared cost and
> reconciles against the cloud bill ([docs/fleet.md](docs/fleet.md)). The CLI can export
> Prometheus and OpenTelemetry metrics ([docs/metrics.md](docs/metrics.md)), and
> CloudEvents for billing systems ([docs/cloudevents.md](docs/cloudevents.md)). See the
> [roadmap](docs/roadmap.md).

## Why

Kubecost and OpenCost split shared node cost across long-lived pods. Sandbox
fleets break the assumptions behind that model:

- **Lifetimes are shorter than the scrape interval.** A 20-second sandbox can
  start and stop between two Prometheus scrapes and never show up.
- **The VM ID is the wrong key.** One agent session can span several microVMs
  through pause, snapshot and restore. You bill per tenant, session or task.
- **Idle time drives cost.** Agents mostly wait on model calls while the VM
  bills the whole time. Nobody reports how much of that was idle.
- **Overhead has no owner.** VMM memory, warm pools, snapshot storage and
  unused node capacity get paid for but never allocated.
- **Compute is only half the bill.** Token spend lives with the model provider.

Hosted sandbox platforms meter per sandbox for their own billing. Teams running
their own fleets have no open-source equivalent. More in
[docs/problem.md](docs/problem.md).

## How it works

```
 Firecracker / jailer          mvmeter-agent (per host)                 mvmeter CLI
 ───────────────────          ────────────────────────                 ───────────
 mkdir cgroup  ───inotify──▶  track sandbox
 process enters ──populated=1─▶ open interval, read cpu.stat baseline
 process exits ──populated=0──▶ close interval: cpu.stat, memory.peak,  ──▶ cost / idle
                               tap bytes, identity sidecar ──▶ ledger      by session…
```

No polling: the kernel raises an inotify event when a cgroup's `populated`
flag flips, so start and stop times are exact and the final counters are read
while the cgroup still exists. Details in [docs/architecture.md](docs/architecture.md).

The unit of measurement is a **usage interval**: one sandbox, in one state,
between two lifecycle events. Cost is always derived from intervals, so
history can be re-priced when rates or policies change. Schema:
[spec/usage-interval.schema.json](spec/usage-interval.schema.json), model:
[docs/data-model.md](docs/data-model.md).

## Quick start

```bash
cargo build --release

# Price the bundled example ledger
./target/release/mvmeter --ledger examples/intervals.jsonl cost --by session
./target/release/mvmeter --ledger examples/intervals.jsonl --rates examples/rates.json idle --by tenant

# Try the agent on real cgroup v2, no KVM needed (root)
sudo CGROUP_ROOT=/sys/fs/cgroup/mvmeter-demo ./scripts/demo-cgroup.sh
```

On a Firecracker host, run the jailer with `--cgroup-version 2` and at least
one `--cgroup` limit (that is what makes it create a per-VM cgroup), and start
the agent next to it:

```bash
sudo ./target/release/mvmeter-agent \
  --cgroup-root /sys/fs/cgroup/firecracker \
  --identity-dir /run/mvmeter/identity \
  --ledger /var/lib/mvmeter/intervals.db   # the default; .jsonl also works, see docs/ledger.md

mvmeter cost --by session --since 24h
mvmeter idle --by tenant
mvmeter idle --by session --since 24h --what-if pause=30s   # see docs/what-if.md
```

Identity comes from a sidecar file the orchestrator writes before boot,
`<identity-dir>/<jailer-id>.json`:

```json
{"tenant": "acme", "session": "sess-9k2", "task": "build-4411",
 "labels": {"kind": "build"}, "vcpus": 2, "mem_mib": 4096, "tap": "tap-7f3a"}
```

Pauses made through the Firecracker API socket are invisible on the host, so
the orchestrator reports them: `mvmeter-agent notify vm1 pause` (or one JSON
line to `/run/mvmeter/events.sock`). Cloud Hypervisor needs no help: add
`--runtimes firecracker,cloud-hypervisor` and start each VMM with
`--event-monitor path=/run/mvmeter/cloud-hypervisor/<id>.events`.

On Kubernetes, `--runtimes kata` meters pods under a Kata RuntimeClass: start
and stop from the pod cgroup, identity from pod annotations or labels
(`mvmeter.io/tenant`, `mvmeter.io/session`, `mvmeter.io/task`), and the
RuntimeClass's pod overhead as its own cost line. See
[docs/kata.md](docs/kata.md).

Prices come from a price model file: per-node rate cards, billing rounding
and minimums, and per-tenant discounts. A bare rate card works too. See
[docs/data-model.md](docs/data-model.md#price-model) and
[examples/price-model.json](examples/price-model.json).

To get the numbers into your monitoring stack:

```bash
mvmeter serve --listen 0.0.0.0:9464 --labels tenant,node,state     # Prometheus scrape
mvmeter export --endpoint https://otel-collector:4318/v1/metrics   # OTLP/HTTP push
```

Or into a billing system, one CloudEvent per interval:

```bash
mvmeter export --events-checkpoint /var/lib/mvmeter/events.checkpoint.json \
  --events-endpoint https://openmeter.example/api/v1/events   # only what's new each run
```

See [docs/try-it.md](docs/try-it.md) for the full walkthrough.

## Layout

| Path | What |
| --- | --- |
| `crates/mvmeter-core` | Usage interval, rate card, price model, cost records and rollups |
| `crates/mvmeter-agent` | Host agent: runtime adapters, cgroup readers, collector, ledger |
| `crates/mvmeter-export` | Metric aggregation, Prometheus text, OTLP JSON and CloudEvents |
| `crates/mvmeter-store` | Interval ledgers: JSON lines and SQLite |
| `crates/mvmeter-fleet` | Fleet aggregator: pull node ledgers, allocation policies, bill reconciliation |
| `crates/mvmeter` | CLI: `cost`, `idle`, `intervals`, `export`, `serve`, `import`, `fleet` |
| `dashboards/` | Grafana dashboard for the Prometheus metrics |
| `spec/` | Usage-interval JSON Schema, usable without the agent |
| `docs/` | Problem, architecture, data model, roadmap |

## Non-goals

- Billing or invoicing. It produces usage records; a billing system consumes them.
- Hosted-provider APIs in v1. Self-hosted fleets first.
- Dashboards beyond a CLI and one Grafana board.
- Enforcing budgets or killing sandboxes.

## License

Apache 2.0. See [LICENSE](LICENSE).
