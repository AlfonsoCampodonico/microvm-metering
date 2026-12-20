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
- *Firecracker API socket (planned).* Pause/resume and snapshot/restore go
  through the API socket and never touch cgroups.
- *Cloud Hypervisor, Kata (planned).* Kata on Kubernetes maps a pod sandbox to
  a VM; identity comes from pod labels and annotations.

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

**Ledger.** Append-only JSON lines, flushed per interval. SQLite on one node
next, then Postgres or ClickHouse for a fleet. Cost records are always derived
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
