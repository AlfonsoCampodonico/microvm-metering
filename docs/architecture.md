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
  `frozen 1` while populated is a pause through the cgroup freezer, and
  `frozen 0` is the resume.
- *Event socket (implemented).* Firecracker pauses, resumes, snapshots and
  restores over its API socket without touching cgroups or emitting any
  event. The orchestrator that makes the call sends one JSON line to
  `/run/mvmeter/events.sock` (or runs `mvmeter-agent notify <id> pause`).
  Push, not poll: a 200 ms pause is as exact as a 2 hour one.
- *Cloud Hypervisor (implemented).* Each VMM writes its lifecycle to an
  `--event-monitor` file, `<events-dir>/<id>.events`, which the adapter
  follows with inotify. `vm.booting` is start; `vm.paused`, `vm.resumed`,
  `vm.snapshotted` and `vm.restored` split the interval; `vm.shutdown`,
  `vm.deleted` and `vmm.shutdown` are stop. Event offsets are anchored to
  wall-clock time with the file's mtime. Cloud Hypervisor creates no cgroup,
  so the orchestrator places each VMM in `<ch-cgroup-root>/<id>`.
- *Kata (planned).* Kata on Kubernetes maps a pod sandbox to a VM; identity
  comes from pod labels and annotations.

Each adapter runs on its own thread and feeds one channel; the agent keeps a
collector per runtime so every interval records where it ran. If an adapter
stops, the agent flushes open intervals and exits non-zero so its supervisor
restarts it.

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

Restarting the agent never double counts: empty cgroups that exist at startup
are treated as already metered.

**Identity.** The orchestrator stamps tenant, session and task. On raw
Firecracker that is a sidecar JSON file per jailer ID, which also carries the
allocated vCPUs, memory and tap device. Without one, the collector falls back
to `cpu.max` and `memory.max`. Later: Firecracker MMDS and pod annotations.

**Ledger.** JSON lines or SQLite on one node, picked by the `--ledger` path
(see [ledger.md](ledger.md)); Postgres or ClickHouse for a fleet later. Cost records are always derived
from intervals and can be rebuilt.

**Aggregator (planned).** Central service that resolves sessions spanning many
VMs, applies the rate card and allocation policies (VMM overhead, warm pools,
idle capacity, snapshots).

**Exporters.** Today the `mvmeter` CLI. Planned: OTel metrics, CloudEvents,
and a token join against OTel GenAI spans keyed on session ID.

## What the CPU number means

`cpu_usage_usec` is host CPU time of the whole cgroup: vCPU threads plus the
VMM's own threads. It is what the host actually spent. Guest-side idle and
host-side idle can differ (balloon devices, steal time); comparing the two is
an open question on the roadmap.

## Budget

The agent sleeps in `read(2)` on an inotify fd and does a handful of small
file reads per lifecycle event. Target: well under 1% CPU on a busy node.
