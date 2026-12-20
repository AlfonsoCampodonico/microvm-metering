# Roadmap

Each milestone ends with something you can demo.

1. **M0: Spike** *(in progress)*. A Rust agent on one host that watches
   Firecracker start and stop events and reads cgroup v2 stats.
   - Done: inotify cgroup watcher, collector, JSONL ledger, identity sidecars,
     `mvmeter cost | idle | intervals`, tests on fake and real cgroup v2.
   - Done early (from M1/M2): price model (per-node rate cards, rounding,
     minimums, adjustments), Prometheus `/metrics` and OTLP/HTTP JSON export.
   - Also done: Cloud Hypervisor adapter (event-monitor file), pause and
     resume from the cgroup freezer, and an event socket plus
     `mvmeter-agent notify` for Firecracker API-socket pauses and snapshots.
   - Exit: correct intervals for 1,000 sandboxes of 5 to 60 seconds on a real
     Firecracker host, checked against VMM logs.
2. **M1: MVP ledger.** SQLite store, static rate card file, graceful shutdown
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
3. **M2: Fleet.** Central aggregator, OTel metrics and CloudEvents export,
   allocation policies for VMM overhead and warm pools.
   - Done: CloudEvents export (`export --format cloudevents`, batch push
     with `--events-endpoint`, `--events-checkpoint` to send only new
     intervals, OpenMeter-ready; docs/cloudevents.md).
   - Done: fleet aggregator (`mvmeter fleet pull | cost | reconcile | nodes`,
     crate `mvmeter-fleet`): pull over HTTPS with a `seq` cursor, dedupe by
     `interval_id`, node capacity and uptime, allocation policies for VMM
     overhead, warm pools and idle capacity, and a reconciliation report
     that exits non-zero outside tolerance ([fleet.md](fleet.md)).
   - Next: run `fleet reconcile` on a real cluster for a billing month.
   - Exit: the cluster total matches the cloud bill within 5%.
4. **M3: Kubernetes and Kata.** RuntimeClass-aware adapter, pod-overhead
   accounting, identity from pod labels and annotations.
   - Done: `--runtimes kata` (pod cgroups + pod list/watch, class name or
     handler match), identity from annotations and labels, workload size
     from limits or requests, `spec.overhead` recorded and priced as its own
     `overhead` component. See [kata.md](kata.md).
   - To do: chart values and RBAC for `kata`, a kind e2e with a fake Kata
     RuntimeClass, and a check on a real Kata node.
   - Exit: runs as a DaemonSet with a Helm chart.
5. **M4: Token join and v0.1.** Join OTel GenAI spans by session, a Grafana
   board, docs.
   - Exit: one end-to-end example (agent session → compute + tokens → total).
6. **M5: Snapshots.** Pause, snapshot and restore events are in (M0); still
   to do: storage cost for snapshotted state, and carrying a session across
   a restore into a new VMM.
   - Exit: one session spanning pause, snapshot and restore shows as one
     continuous cost line.

## Open questions

- [ ] Identity on raw Firecracker: sidecar file (today), MMDS, or an
      orchestrator API?
- [ ] Guest-side vs host cgroup idle. Balloon devices and steal time may skew
      `active_ratio`.
- [ ] `memory.peak` is a lifetime high-water mark; per-interval peaks need a
      reset (writable `memory.peak` on Linux 6.12+) at each boundary.
- [ ] Disk usage: rootfs and overlay growth per sandbox.

## Risks

- **Accuracy is the whole product.** If totals don't match the cloud bill,
  nobody trusts it. M2's 5% reconciliation gate exists for this reason.
- **Runtime churn.** Runtimes expose different metrics. Keep adapters thin and
  the core runtime-agnostic.
- **Scope creep toward billing.** Stop at usage records.
