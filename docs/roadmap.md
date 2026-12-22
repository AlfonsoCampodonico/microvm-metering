# Roadmap

Each milestone ends with something you can demo. Status as of 2026-12-20:
v0.1.0. Nothing has been validated on a real KVM host or reconciled against
a real cloud bill yet, so every exit criterion that needs real hardware is
still open.

1. **M0: Spike** *(built; exit not met)*. A Rust agent on one host that watches
   Firecracker start and stop events and reads cgroup v2 stats.
   - Done: inotify cgroup watcher, collector, JSONL ledger, identity sidecars,
     `mvmeter cost | idle | intervals`, tests on fake and real cgroup v2.
   - Done early (from M1/M2): price model (per-node rate cards, rounding,
     minimums, adjustments), Prometheus `/metrics` and OTLP/HTTP JSON export.
   - Also done: Cloud Hypervisor adapter (event-monitor file), pause and
     resume from the cgroup freezer, and an event socket plus
     `mvmeter-agent notify` for Firecracker API-socket pauses and snapshots.
   - Exit (open, needs a real host): correct intervals for 1,000 sandboxes of
     5 to 60 seconds on a real Firecracker host, checked against VMM logs.
2. **M1: MVP ledger** *(built; exit not met on a real node)*. SQLite store, static rate card file, graceful shutdown
   (flush open intervals on SIGTERM), and the pause simulator.
   - Done: SQLite ledger (`mvmeter-store`), `mvmeter import` from JSONL,
     incremental `serve` that reads only new intervals per scrape.
   - Done: SIGTERM/SIGINT flush, and a checkpoint so a restarted agent
     meters the time it was down (`agent_restart`, `missed_stop`).
   - Done: `mvmeter idle --what-if pause=30s|snapshot=5m`, a low/high
     estimate from interval data ([what-if.md](what-if.md)).
   - Done: per-VM idle sampler in the agent (`--idle-sample`), so
     `--what-if` gives one measured figure for sampled runs.
   - Exit: `mvmeter cost --by session --since 24h` and
     `mvmeter idle --what-if pause=30s` work on one node.
3. **M2: Fleet** *(in progress)*. Central aggregator, OTel metrics and CloudEvents export,
   allocation policies for VMM overhead and warm pools.
   - Done: CloudEvents export (`export --format cloudevents`, batch push
     with `--events-endpoint`, `--events-checkpoint` to send only new
     intervals, OpenMeter-ready; docs/cloudevents.md).
   - Done: OTLP push and Prometheus `serve` over TLS with post-quantum key
     exchange and optional mTLS.
   - Done: fleet aggregator (`mvmeter fleet pull | cost | reconcile | nodes`,
     crate `mvmeter-fleet`): pull over HTTPS with a `seq` cursor, dedupe by
     `interval_id`, node capacity and uptime, allocation policies for VMM
     overhead, warm pools and idle capacity, and a reconciliation report
     that exits non-zero outside tolerance ([fleet.md](fleet.md)).
   - Next: run `fleet reconcile` on a real cluster for a billing month.
   - Exit: the cluster total matches the cloud bill within 5%.
4. **M3: Kubernetes and Kata** *(built; real Kata node check open)*. RuntimeClass-aware adapter, pod-overhead
   accounting, identity from pod labels and annotations.
   - Done: `--runtimes kata` (pod cgroups + pod list/watch, class name or
     handler match), identity from annotations and labels, workload size
     from limits or requests, `spec.overhead` recorded and priced as its own
     `overhead` component. See [kata.md](kata.md).
   - Done: container image, Helm chart (DaemonSet, exporter, ServiceMonitor,
     `kata` values and RBAC, optional Grafana dashboard ConfigMap), kind e2e
     with a fake Kata RuntimeClass, started by hand
     ([kubernetes.md](kubernetes.md)).
   - To do: a check on a real Kata node.
   - Exit: runs as a DaemonSet with a Helm chart.
5. **M4: Token join and v0.1** *(built; v0.1.0 tagged)*. Join OTel GenAI spans by
   session, a Grafana board, docs.
   - Done: Grafana board (`dashboards/mvmeter-cost.json`).
   - Done: `--spans` reads OTLP/JSON GenAI spans, `tokens` prices in the
     price model, `cost --by session` shows sandbox and token cost side by
     side, `mvmeter tokens` by model ([tokens.md](tokens.md)). Worked
     example: [examples/agent-session](examples/agent-session/README.md).
   - Done: token cost in `export`/`serve` metrics (`serve` follows the span
     files) and `mvmeter.model.usage.v1` CloudEvents.
   - Next: an OTLP/HTTP receiver so spans don't go through a file.
   - Exit: one end-to-end example (agent session → compute + tokens → total).
6. **M5: Snapshots** *(in progress)*. Pause, snapshot and restore events
   are in (M0).
   - Done: snapshot storage priced as its own `snapshot` cost component, in
     the metrics and CloudEvents. The agent measures it (allocated bytes of
     the snapshot's paths, or a reported size) and keeps metering it after
     the VMM exits, until restore, `discard` or deletion, across agent
     restarts; S3 copies reported as `snapshot_object_bytes` at their own
     rate; checkpoints with no VM; `snapshot=` what-if charges for it
     ([snapshots.md](snapshots.md)).
   - To do: carrying a session across a restore into a new VMM under a new
     sandbox ID or on another node.
   - Exit: one session spanning pause, snapshot and restore shows as one
     continuous cost line.

Outside the milestones: a read-only cost page for the operator in
`mvmeter serve` ([ui.md](ui.md)). A view for tenants would need logins and
per-tenant access, and is not planned yet.

## Open questions

- [ ] Identity on raw Firecracker: sidecar file (today), MMDS, or an
      orchestrator API?
- [ ] Guest-side vs host cgroup idle. Balloon devices and steal time may skew
      `active_ratio`.
- [x] Per-interval memory peaks: the agent resets `memory.peak` at each
      boundary on Linux 6.12+, and flags `mem_peak_lifetime` on older kernels
      ([collectors.md](collectors.md)).
- [ ] Disk usage: rootfs and overlay growth per sandbox.

## Risks

- **Accuracy is the whole product.** If totals don't match the cloud bill,
  nobody trusts it. M2's 5% reconciliation gate exists for this reason.
- **Runtime churn.** Runtimes expose different metrics. Keep adapters thin and
  the core runtime-agnostic.
- **Scope creep toward billing.** Stop at usage records.
