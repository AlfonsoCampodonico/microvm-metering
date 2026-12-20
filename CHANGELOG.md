# Changelog

All notable changes to this project are listed here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and versions follow
[Semantic Versioning](https://semver.org/). Before 1.0, minor versions may
change the ledger format, flags and metric names.

## [0.1.1] - 2026-12-20

### Changed

- `mvmeter-store`: SQLite ledgers now use rusqlite 0.40 (bundled SQLite).
  The ledger format is unchanged; existing ledgers open as before.

## [0.1.0] - 2026-12-20

First release. Everything below is tested against fake and real cgroup v2, a
real tap device and network namespace, and a kind cluster with a fake Kata
RuntimeClass.

### Known limits

- **Not validated on a real KVM host.** No run yet against real Firecracker,
  Cloud Hypervisor or Kata VMs. Treat intervals and costs as unverified until
  that happens.
- **No real-bill reconciliation.** `mvmeter fleet reconcile` has only been run
  against synthetic bills, so the fleet total has not been checked against a
  real cloud bill.
- Token usage is read from OTLP/JSON span files; there is no OTLP receiver.
  Token prices are list prices (price model adjustments don't apply).
- A session that continues after a restore into a new VMM under a new sandbox
  ID, or on another node, shows up as separate sandboxes.

### Agent (`mvmeter-agent`)

- Runtimes: Firecracker (jailer cgroup v2 per VM), Cloud Hypervisor
  (`--event-monitor` files) and Kata Containers pods on Kubernetes
  (`--runtimes kata`, pod cgroups plus a pod watch, identity from pod
  annotations or labels, pod overhead recorded on its own).
- Exact start and stop from the cgroup `populated` flag via inotify; pause and
  resume from the cgroup freezer.
- Event socket (`/run/mvmeter/events.sock`) and `mvmeter-agent notify` for
  pauses, resumes, snapshots and restores made over the Firecracker API.
- Collectors: CPU user, system and throttled time, memory and swap peak, IO
  bytes and ops, OOM kills, tap bytes and packets.
- Idle sampler (`--idle-sample`, default 1s; `--idle-below`, default 5%)
  records idle stretches on each interval.
- Snapshot storage metered from `snapshot` until restore, `discard` or
  deletion, including after the VMM exits: allocated bytes of the snapshot
  files on the node, plus a reported size in object storage such as S3.
- SIGTERM/SIGINT flush and a checkpoint (`<ledger>.open.json`) so a restarted
  agent meters the time it was down (`agent_restart`, `missed_stop`).
- Data-quality flags on intervals instead of dropped data.

### Ledger and data model

- Usage interval schema: `spec/usage-interval.schema.json`.
- SQLite ledger by default (`/var/lib/mvmeter/intervals.db`), JSON lines
  optional, `mvmeter import` between them.
- Price model: per-node rate cards, billing rounding and minimums, per-tenant
  adjustments; cost components compute, memory, storage, egress, overhead and
  snapshot; per-model token prices.

### CLI (`mvmeter`)

- `cost`, `idle`, `intervals` and `tokens` reports, grouped by tenant,
  session, task and more.
- `idle --what-if pause=30s|snapshot=5m`: one measured figure for sampled
  runs, a low/high range otherwise.
- `--spans` joins OpenTelemetry GenAI token cost to sandbox cost by session.
- `serve`: incremental Prometheus `/metrics`, `/v1/node` and `/v1/intervals`
  for the fleet aggregator, HTTPS with optional mutual TLS.
- `export`: Prometheus text, OTLP JSON or OTLP/HTTP push, and CloudEvents
  (`--format cloudevents`, `--events-endpoint`, `--events-checkpoint`).
- `fleet pull | cost | reconcile | nodes`: pull every node's ledger over HTTPS
  with a sequence cursor, allocate VMM overhead, warm pools and idle capacity
  by policy, and compare against a cloud bill CSV.
- All TLS uses rustls with X25519MLKEM768 post-quantum key exchange preferred.

### Deployment

- Container image (`deploy/Dockerfile`) with both binaries.
- Helm chart `deploy/helm/mvmeter`: agent DaemonSet with `serve` beside it,
  headless Service, ServiceMonitor, Kata RBAC, optional fleet aggregator and
  Grafana dashboard ConfigMap.
- Grafana dashboard `dashboards/mvmeter-cost.json`: cost, idle spend, usage,
  model tokens and ledger health.
- kind end-to-end script `deploy/e2e/kind-e2e.sh`.

[0.1.1]: https://github.com/AlfonsoCampodonico/microvm-metering/tree/v0.1.1
[0.1.0]: https://github.com/AlfonsoCampodonico/microvm-metering/tree/v0.1.0
