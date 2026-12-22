# microvm-metering

Exact usage and cost metering for microVM sandboxes.

`microvm-metering` measures what each sandbox actually used, from lifecycle
events and host counters, and attributes that cost to the **tenant, session and
task** that caused it. Think of it as OpenCost for short-lived, idle-heavy,
VM-isolated workloads: agent sandboxes, CI builds, code-execution fleets.

## What works today

| Area | What | Docs |
| --- | --- | --- |
| Runtimes | Firecracker (jailer cgroups), Cloud Hypervisor (`--event-monitor` files), Kata Containers pods on Kubernetes (`--runtimes kata`) | [architecture](docs/architecture.md), [kata](docs/kata.md) |
| Lifecycle | Exact start/stop from cgroup `populated`; pause/resume from the cgroup freezer; Firecracker API pauses and snapshots via `mvmeter-agent notify` or the event socket | [architecture](docs/architecture.md) |
| Collectors | CPU user/system/throttled, memory peak, swap, IO bytes and ops, OOM kills, tap bytes and packets, pod overhead | [collectors](docs/collectors.md) |
| Snapshots | Snapshot storage held from `snapshot` until restore, `discard` or deletion, also after the VMM exits: allocated bytes of its files on the node, plus a reported size in object storage (S3), each at its own rate; checkpoints with no VM metered on their own | [snapshots](docs/snapshots.md) |
| Idle sampler | Per-VM idle stretches sampled in the agent (`--idle-sample 1s`, `--idle-below 5`) | [collectors](docs/collectors.md#idle-sampler) |
| Ledger | SQLite by default (`/var/lib/mvmeter/intervals.db`), JSON lines optional, `mvmeter import` between them, optional retention (`--retain`, `mvmeter prune`) | [ledger](docs/ledger.md) |
| Restarts | A checkpoint kept up to date while the agent runs, plus a SIGTERM/SIGINT flush, so a stopped or killed agent meters the gap when it comes back (`agent_restart`, `missed_stop`) | [architecture](docs/architecture.md#stop-and-restart) |
| Pricing | Price model: per-node rate cards, rounding, minimums, per-tenant adjustments; overhead and snapshot storage as their own cost components | [data model](docs/data-model.md#price-model) |
| What-if | `idle --what-if pause=30s\|snapshot=5m`: one measured figure for sampled runs, a low/high range otherwise | [what-if](docs/what-if.md) |
| Metrics | `mvmeter serve` (Prometheus, incremental) and `mvmeter export` (OTLP/HTTP), both over TLS with post-quantum key exchange, optional mTLS | [metrics](docs/metrics.md) |
| Cost page | `mvmeter serve` on a loopback address has a read-only page for the operator at `/`: cost per tenant and session, idle compute, what-if | [ui](docs/ui.md) |
| Billing export | CloudEvents (`export --format cloudevents`, `--events-endpoint`), `--events-checkpoint` sends only new intervals | [cloudevents](docs/cloudevents.md) |
| Dashboards | Grafana board for cost, idle spend, usage, token spend and ledger lag | [dashboards](dashboards/README.md) |
| Tokens | `--spans` reads OpenTelemetry GenAI spans (OTLP/JSON), prices tokens per model, and joins them to sessions: `cost --by session` shows sandbox and token cost side by side; `mvmeter tokens` by model; token metrics in `export`/`serve` and token CloudEvents. Spans come from a file for now | [tokens](docs/tokens.md), [example](docs/examples/agent-session/README.md) |
| Fleet | `mvmeter fleet pull \| cost \| reconcile \| nodes`: pulls every node's ledger from `serve` over HTTPS with a `seq` cursor, allocates VMM overhead, warm pools and idle capacity by policy, and reconciles against the cloud bill | [fleet](docs/fleet.md) |
| Kubernetes | Helm chart (agent DaemonSet, exporter, ServiceMonitor, optional dashboard ConfigMap), container image, kind e2e (started by hand) | [kubernetes](docs/kubernetes.md) |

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

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/img/how-it-works-dark.svg">
  <img alt="The jailer creates a per-VM cgroup; mvmeter-agent sees it through inotify, opens an interval when populated=1, closes it when populated=0 with cpu.stat, memory.peak, tap bytes and the identity sidecar, and writes it to the ledger; the mvmeter CLI reads the ledger to report cost and idle time by tenant, session or task." src="docs/img/how-it-works-light.svg" width="100%">
</picture>

Cloud Hypervisor and Kata follow the same model with their own start and
stop signals (event-monitor files, pod cgroups plus the pod watch).

Start and stop are not polled: the kernel raises an inotify event when a
cgroup's `populated` flag flips, so the times are exact and the final counters
are read while the cgroup still exists. Details in [docs/architecture.md](docs/architecture.md).

The unit of measurement is a **usage interval**: one sandbox, in one state,
between two lifecycle events. Cost is always derived from intervals, so
history can be re-priced when rates or policies change. Schema:
[spec/usage-interval.schema.json](spec/usage-interval.schema.json), model:
[docs/data-model.md](docs/data-model.md).

## Quick start

Install the published crates:

```bash
cargo install mvmeter          # the CLI: cost, idle, export, serve, fleet (any OS)
cargo install mvmeter-agent    # the host agent (Linux only)
```

Price an example ledger:

```bash
curl -sSLO https://raw.githubusercontent.com/AlfonsoCampodonico/microvm-metering/main/examples/intervals.jsonl
curl -sSLO https://raw.githubusercontent.com/AlfonsoCampodonico/microvm-metering/main/examples/rates.json

mvmeter --ledger intervals.jsonl cost --by session
mvmeter --ledger intervals.jsonl --rates rates.json idle --by tenant
```

Try the agent on real cgroup v2, no KVM needed (Linux, root):

```bash
curl -sSLO https://raw.githubusercontent.com/AlfonsoCampodonico/microvm-metering/main/scripts/demo-cgroup.sh
sudo BIN=$HOME/.cargo/bin CGROUP_ROOT=/sys/fs/cgroup/mvmeter-demo bash demo-cgroup.sh
```

To build from a checkout instead, `cargo build --release` puts both binaries in
`target/release/`.

On a Firecracker host, run the jailer with `--cgroup-version 2` and at least
one `--cgroup` limit (that is what makes it create a per-VM cgroup), and start
the agent next to it:

```bash
sudo ~/.cargo/bin/mvmeter-agent \
  --cgroup-root /sys/fs/cgroup/firecracker \
  --identity-dir /run/mvmeter/identity \
  --ledger /var/lib/mvmeter/intervals.db   # the default; .jsonl also works, see docs/ledger.md

mvmeter cost --by session --since 24h
mvmeter idle --by tenant
mvmeter idle --by session --since 24h --what-if pause=30s   # see docs/what-if.md
mvmeter --spans spans.jsonl cost --by session               # compute + tokens, see docs/tokens.md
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

To look at it in a browser, run `serve` and open <http://127.0.0.1:9464>:

```bash
mvmeter --rates prices.json serve
```

The page is for you, the operator: it shows every tenant and has no login, so
it is only served on a loopback address unless you say otherwise
([docs/ui.md](docs/ui.md)).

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

Both speak HTTPS: `serve --tls-cert/--tls-key` (add `--tls-client-ca` for
mutual TLS) and `export --client-cert/--client-key`. TLS uses rustls with
X25519MLKEM768 post-quantum key exchange. Beyond loopback, `serve` exposes the
fleet aggregator's API only with `--tls-client-ca` or `--fleet-api`. A Grafana board for these metrics is
in [dashboards/](dashboards/README.md).

On Kubernetes, the Helm chart runs the agent as a DaemonSet with `serve` beside
it:

```bash
helm install mvmeter deploy/helm/mvmeter -n mvmeter --create-namespace \
  --set image.repository=ghcr.io/<you>/mvmeter --set serviceMonitor.enabled=true
```

See [docs/kubernetes.md](docs/kubernetes.md) for values, host paths and the
kind e2e, and [docs/try-it.md](docs/try-it.md) for the full walkthrough.

## Layout

| Path | What |
| --- | --- |
| `crates/mvmeter-core` | Usage interval, rate card, price model, cost records and rollups |
| `crates/mvmeter-agent` | Host agent: runtime adapters, cgroup readers, collector, ledger |
| `crates/mvmeter-export` | Metric aggregation, Prometheus text, OTLP JSON and CloudEvents |
| `crates/mvmeter-store` | Interval ledgers: JSON lines and SQLite |
| `crates/mvmeter-fleet` | Fleet aggregator: pull node ledgers, allocation policies, bill reconciliation |
| `crates/mvmeter` | CLI: `cost`, `idle`, `tokens`, `intervals`, `export`, `serve`, `import`, `prune`, `fleet` |
| `dashboards/` | Grafana dashboard for the Prometheus metrics |
| `deploy/` | Dockerfile, Helm chart, kind e2e script |
| `spec/` | Usage-interval JSON Schema, usable without the agent |
| `docs/` | Problem, architecture, data model, roadmap |

## Non-goals

- Billing or invoicing. It produces usage records; a billing system consumes them.
- Hosted-provider APIs in v1. Self-hosted fleets first.
- Dashboards beyond a CLI and one Grafana board.
- Enforcing budgets or killing sandboxes.

## License

Apache 2.0. See [LICENSE](LICENSE).
