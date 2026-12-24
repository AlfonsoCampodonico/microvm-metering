# Architecture

Usage is measured on the host, priced once, then exported.

```
 runtime adapter ─▶ collector ─▶ ledger ─▶ aggregator (rate card, policies) ─▶ exporters
   (per host)       (per host)   (append-only)        (central)               CLI · OTel · CloudEvents
```

## Components

**Runtime adapter** (`mvmeter-agent::adapter`). A thin trait per runtime that
reports `Start`, `Pause`, `Resume`, `Snapshot`, `Restore` and `Stop` with the
sandbox ID and its cgroup. Everything runtime-specific lives here.

- *Firecracker (implemented).* With `--cgroup-version 2` and at least one
  `--cgroup` limit, the jailer creates `/sys/fs/cgroup/<parent-cgroup>/<id>`
  per microVM (`<parent-cgroup>` defaults to the exec file name,
  `firecracker`). Without a `--cgroup` flag it creates no per-VM cgroup, so
  set one, e.g. `--cgroup cpu.max="200000 100000"`, which also tells the agent
  the vCPU allocation. The adapter watches that
  tree with inotify: a new directory is a new sandbox; `populated 1` in its
  `cgroup.events` is start; `populated 0` is stop. The kernel raises a modify
  event on each flip, so there is no polling and no sampling gap.
  If the kernel drops events (a full inotify queue), the adapter rescans the
  tree.
  `frozen 1` while populated is a pause through the cgroup freezer, and
  `frozen 0` is the resume.
- *Event socket (implemented).* Firecracker pauses, resumes, snapshots and
  restores over its API socket without touching cgroups or emitting any
  event. The orchestrator that makes the call sends one JSON line to
  `/run/mvmeter/events.sock` (or runs `mvmeter-agent notify <id> pause`).
  Push, not poll: a 200 ms pause is as exact as a 2 hour one. An
  `at_ms` more than 5 seconds in the future is refused, a line may be at most
  64 KiB, and up to 256 connections are open at once.
- *Cloud Hypervisor (implemented).* Each VMM writes its lifecycle to an
  `--event-monitor` file, `<events-dir>/<id>.events`, which the adapter
  follows with inotify. `vm.booting` is start; `vm.paused`, `vm.resumed`,
  `vm.snapshotted` and `vm.restored` split the interval; `vm.shutdown`,
  `vm.deleted` and `vmm.shutdown` are stop. Event offsets are anchored to
  wall-clock time with the file's mtime. Cloud Hypervisor creates no cgroup,
  so the orchestrator places each VMM in `<ch-cgroup-root>/<id>`. At startup a
  VM whose cgroup is missing counts as running only if some process has its event
  file open for writing, as its VMM does all its life. That takes the host's PID
  namespace and root; without them the VM counts as running unless the host has
  rebooted since the file was written.
- *Kata (implemented).* One sandbox per Kubernetes pod. Start and stop come
  from kubelet's pod cgroup (inotify on `populated`); the pod list and watch
  for the node says which pods run under a Kata RuntimeClass, who they belong
  to (annotations and labels), their size and their pod overhead. See
  [kata.md](kata.md).

Each adapter runs on its own thread and feeds one channel; the agent keeps a
collector per runtime so every interval records where it ran. If an adapter
stops, the agent flushes open intervals and exits non-zero so its supervisor
restarts it. SIGTERM and SIGINT flush the same way and exit zero (see
[Stop and restart](#stop-and-restart)).

**Collector** (`mvmeter-agent::collector`). On every event it closes the
sandbox's open interval with a fresh read of `cpu.stat` (`usage_usec`),
`memory.peak` and the tap device's byte counters, then opens the next one. Edge
cases are kept, not dropped, and flagged:

| Flag | When |
| --- | --- |
| `partial_start` | The sandbox was already running when the agent started |
| `missed_start` | A whole run happened before the agent could see it; CPU is complete, wall time is not |
| `stats_lost` | The cgroup vanished before the final read; last known counters are used |
| `agent_shutdown` | Interval closed because the agent stopped |
| `agent_restart` | The time the agent was down, metered from the checkpoint; memory peaks are not known for it |
| `missed_stop` | With `agent_restart`: the sandbox stopped while the agent was down; CPU is complete, wall time is not |
| `missed_resume` | With `agent_restart`: a paused VM was resumed at some point while the agent was down. The gap stays in the state it was last seen in |
| `mem_peak_lifetime` | The cgroup's `memory.peak` could not be reset, so the peak covers the sandbox's whole life, not just this interval |
| `alloc_unknown` | No vCPU or memory size was known (no sidecar and no cgroup limits), so that part of the interval costs 0 |
| `identity_missing` | Kata: the pod carries no tenant annotation or label |
| `vmm_exited` | A snapshot-only interval: the VMM is gone and only snapshot storage is metered (see [snapshots](snapshots.md)) |
| `snapshot_size_unknown` | A `snapshotted` interval with no known size, so storage is unpriced |

### Stop and restart

The agent keeps a checkpoint of what is open, `<ledger>.open.json` by default
(`--checkpoint` moves it, `--checkpoint none` turns it off). For each sandbox
it holds the last counters read, the state, the cgroup and its inode, the
identity and the adapter's metadata. It is rewritten within 2 seconds of any
change and every 60 seconds otherwise, so it is there after a crash or a
SIGKILL too. Before a rollover, a pause or a snapshot goes into the ledger, the
checkpoint is written first, so a crash in between does not forget the state (on
a node with more than 256 open sandboxes, a pause or snapshot waits for the next
regular write).

On SIGTERM or SIGINT (or when an adapter stops) the agent closes every open
interval at one instant, flagged `agent_shutdown`, and writes the checkpoint a
last time.

The next run picks up from the checkpoint:

- A carried sandbox reported as already running (`partial_start`) in the
  same cgroup gets one interval for the gap, from the stop to now, in the
  state it was last seen in, flagged `agent_restart`. Its next interval
  starts where the gap ends and is not flagged `partial_start`, because
  nothing is missing. The state survives as well: a VM paused over the
  Firecracker API before the restart stays paused, unless its guest clearly ran
  meanwhile (user CPU time of a second and 1% of the gap or more): then it goes
  on as running and the gap is flagged `missed_resume`.
- A carried sandbox whose cgroup is still there but empty stopped while the
  agent was down: a zero-length interval with its remaining CPU and IO,
  flagged `agent_restart` and `missed_stop`.
- A cgroup that was removed, or recreated (new inode, or counters lower than
  carried), was a different run: the gap is not metered, and the new run is
  `partial_start` as before.
- A carried sandbox still running but not yet reported (an adapter waiting
  on orchestrator metadata) waits for its partial start, and is carried
  again if the agent stops first.

Restarting the agent never double counts: each gap starts where the flushed
interval ended, and empty cgroups that exist at startup are otherwise
treated as already metered. Interval sequence numbers continue across
restarts, so interval IDs stay unique. After a crash or SIGKILL the gap starts
at the last checkpoint, and what happened in between is in the gap's counters.
A host reboot ends every cgroup, so the open intervals are closed at the last
checkpoint.

Billing rounds up and applies minimums to a stretch, not to the pieces a
restart cuts it into: an interval that continues an earlier one in the same
state carries `run_start_ms`, the start of the whole stretch.

### Long-lived sandboxes

A sandbox that runs for days would show up in the ledger only when it stops.
`--rollover` (default `1h`, `off` turns it off) closes and reopens intervals
that have been open that long. The pieces carry `run_start_ms`, so they are
billed as one.

### When the ledger can't be written

A full disk or a locked database does not stop metering. Intervals wait in
memory and in the checkpoint, and the agent retries every 5 seconds. Beyond
50,000 waiting intervals the oldest are written to the agent's log as JSON
lines, which `mvmeter import` reads.

**Identity.** The orchestrator stamps tenant, session and task. On raw
Firecracker that is a sidecar JSON file per jailer ID, which also carries the
allocated vCPUs, memory and tap device. Without one, the collector falls back
to `cpu.max` and `memory.max`. For Kata pods it comes from pod annotations and
labels ([kata.md](kata.md)). Later: Firecracker MMDS.

**Ledger.** JSON lines or SQLite on one node, picked by the `--ledger` path
(see [ledger.md](ledger.md)); the fleet store is the same schema. Cost
records are always derived from intervals and can be rebuilt.

**Aggregator** (`mvmeter fleet`, crate `mvmeter-fleet`). Pulls every node's
ledger from `mvmeter serve` with a `seq` cursor into one fleet store,
deduplicated by `interval_id`, and records each node's capacity and uptime.
On top of that it prices a window at cost, spreads VMM overhead, warm pools
and idle node capacity over owners by policy, and reconciles node capacity
against the cloud bill. See [fleet.md](fleet.md).

**Exporters.** The `mvmeter` CLI: Prometheus and OTLP metrics
([metrics.md](metrics.md)) and one CloudEvent per interval for billing
systems ([cloudevents.md](cloudevents.md)). With `--spans`, model token cost
from OTel GenAI spans is joined in by session ID ([tokens.md](tokens.md)).

## What the CPU number means

`cpu_usage_usec` is host CPU time of the whole cgroup: vCPU threads plus the
VMM's own threads. It is what the host actually spent. Guest-side idle and
host-side idle can differ (balloon devices, steal time); comparing the two is
an open question on the roadmap.

## Budget

The agent sleeps in `read(2)` on an inotify fd and does a handful of small
file reads per lifecycle event. Three things run on a timer: the idle sampler
(`--idle-sample`, 1 s), the checkpoint's counter reading (60 s) and the check
of snapshot sizes (30 s). None of them decides when an interval starts or
stops. Target: well under 1% CPU on a busy node.
