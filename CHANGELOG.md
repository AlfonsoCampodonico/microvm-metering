# Changelog

All notable changes to this project are listed here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and versions follow
[Semantic Versioning](https://semver.org/). Before 1.0, minor versions may
change the ledger format, flags and metric names.

## [Unreleased]

## [0.4.0] - 2026-12-24

### Upgrade notes

- **`billing.minimum_secs` applies to a sandbox's first run.** It used to go to
  its earliest interval, whatever that was. A VM restored or started paused has
  an empty running interval first, was charged the minimum for it, and then paid
  for its real run on top. A sandbox that only held a snapshot has no minimum
  any more. If you set `minimum_secs`, some past costs go down, and
  `serve --state` counts its ledger once more from the start.
- A `snapshot` event with only `snapshot_object_bytes` (`notify <id> snapshot
  --object-bytes N`) no longer changes the state of a running VM. To say that a
  VM was snapshotted straight to object storage, send `pause` first.

### Added

- Flag `missed_resume`: with `agent_restart`, a paused VM went on running at some
  point while the agent was down.
- `/v1/node` reports the intervals still open on the node, read from the agent's
  checkpoint. `mvmeter serve --checkpoint` says where that is, if the agent does
  not use the default.

### Fixed

- `mvmeter fleet cost` counts sandboxes that are still running. They were missing
  until their interval closed, up to an hour later, and showed as idle capacity
  meanwhile. Update the nodes and the aggregator; `fleet cost` names the nodes
  that cannot say yet.
- A report that a snapshot was uploaded, or its uploaded copy deleted, no longer
  turns a running VM into a snapshotted one, which cost nothing for compute and
  memory until its next resume, restore or stop.
- Cloud Hypervisor: a VMM that died while the agent was down, and whose cgroup is
  gone, is no longer metered as running. The agent looks for a process that has
  the VM's event file open.
- A VM restored under the same ID while the agent was down no longer keeps paying
  for the uploaded copy of its snapshot.
- A VM resumed over the API while the agent was down goes on as running, not
  paused, if its guest used CPU meanwhile.
- A crash just after a rollover, pause or snapshot no longer loses the state of
  the sandbox and the snapshot it holds.
- A second run in the same cgroup (a pod's sandbox recreated, a run too short to
  be seen) no longer counts the CPU and IO of the runs before it again.
- A snapshot that grows or shrinks on the node by 10% (and 1 MiB) gets a new
  interval, instead of being billed at its largest size until the next rollover.
- Snapshot paths reported before the files are written are looked for again for
  5 minutes, instead of never being priced.

## [0.3.1] - 2026-12-22

### Fixed

- Kata: the agent no longer panics on its first HTTPS request to the Kubernetes
  API (`No CryptoProvider for Rustls`). With `kata` in `--runtimes` it could not
  start in a cluster, and took metering of the node's other runtimes with it.
  All earlier releases are affected.
- Kata: pods are found when kubelet's `cgroupRoot` is set and the systemd
  driver prefixes their slices (`kubelet-kubepods-...`). They were ignored.

## [0.3.0] - 2026-12-22

### Added

- Cost page: `mvmeter serve` on a loopback address answers `/` with a read-only
  page for the operator: cost per tenant and session, idle compute, and what a
  pause or snapshot timeout would have saved. `--ui-listen` puts it on an
  address of its own, `--no-ui` turns it off. See docs/ui.md.
- Chart: `fleet.ui` serves the page for all nodes from the fleet aggregator's
  database, `exporter.ui` for one node from the agent's pod. Both listen on the
  pod's `127.0.0.1`, for `kubectl port-forward`, and are off by default.

### Fixed

- A window too long to represent, such as `--since 99999999999999d`, is an
  error instead of wrapping around.

## [0.2.0] - 2026-12-22

### Upgrade notes

- **Price models are strict.** Unknown fields, negative prices and duplicate
  node types are errors. A typo such as `minimum_sec` used to be ignored.
- **The fleet API is off by default beyond loopback.** `serve` answers
  `/v1/node` and `/v1/intervals` only on a loopback address, with
  `--tls-client-ca`, or with `--fleet-api`.
- **Long intervals are split every hour** (`--rollover`, `off` to disable), so
  a running sandbox shows up in the ledger. The pieces carry `run_start_ms` and
  are billed as one stretch.
- Intervals with no known vCPU or memory size carry a new `alloc_unknown` flag.
- CloudEvents report `memory_allocated_gib_seconds` as 0 for `snapshotted`
  intervals.
- `mvmeter import` exits non-zero when it skipped lines.
- An event with an `at_ms` more than 5 seconds in the future is refused.

### Added

- Agent: `--rollover`, `--retain` (delete old sandboxes from the SQLite
  ledger, off by default) and `--tenant-namespace-only` (Kata: ignore tenant
  annotations, which pod authors choose).
- CLI: `mvmeter prune --older-than`, `serve --state` (counters survive a
  restart and pruning) and `serve --fleet-api`.
- Chart: `agent.snapshotDirs`, `agent.rollover`, `agent.retain`,
  `agent.kata.tenantNamespaceOnly` and `exporter.keepState`.

### Fixed

- Agent restarts:
  - The checkpoint is kept up to date while the agent runs, so a crash or
    SIGKILL no longer loses the open intervals. It is not deleted before the
    next run has replaced it.
  - Paused VMs stay paused across a restart instead of being billed as
    running.
  - Usage and snapshots of VMs that stopped while the agent was down are kept.
  - A restart no longer applies the billing minimum or rounding again.
- Ledger errors: intervals wait in memory and in the checkpoint and are
  retried, instead of ending the agent. A torn JSON line no longer swallows
  the next interval.
- Kata: pods are metered however late their metadata arrives, and a failed
  RuntimeClass lookup is retried instead of dropping the pod.
- Cloud Hypervisor: a VMM that is killed or crashes ends its interval, and
  dead VMMs are not reopened when the agent starts.
- Adapters rescan when the kernel drops inotify events.
- Event socket: limits on line length and connections.
- Exporter: a slow or idle client no longer blocks scrapes and health checks.
- `serve` and `fleet pull` notice a SQLite ledger replaced under the same path,
  and `seq` numbers are not reused after rows are deleted.
- Metrics no longer hold every sandbox in memory when no billing minimum is
  set, and large ledgers are read in pages.
- One malformed ledger or span line no longer stops the rest from being read.
- Fleet: a corrected clock no longer counts as a second boot, so node hours
  are not doubled.
- Chart: the agent can see snapshot files (`agent.snapshotDirs`); before, their
  size read as 0. Install notes show `https` when TLS is on.

### Changed

- The container image's base images are pinned by digest.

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

[0.4.0]: https://github.com/AlfonsoCampodonico/microvm-metering/tree/v0.4.0
[0.3.1]: https://github.com/AlfonsoCampodonico/microvm-metering/tree/v0.3.1
[0.3.0]: https://github.com/AlfonsoCampodonico/microvm-metering/tree/v0.3.0
[0.2.0]: https://github.com/AlfonsoCampodonico/microvm-metering/tree/v0.2.0
[0.1.1]: https://github.com/AlfonsoCampodonico/microvm-metering/tree/v0.1.1
[0.1.0]: https://github.com/AlfonsoCampodonico/microvm-metering/tree/v0.1.0
