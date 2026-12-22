# Collectors

The agent reads counters at lifecycle boundaries (start, pause, resume,
snapshot, restore, stop). Each interval stores the difference between the
reading that opened it and the reading that closed it. The periodic
reads (the optional idle sampler below, and one a minute for the restart
checkpoint) change no counter.

## cgroup v2

All files are read from the sandbox's own cgroup (for Firecracker, the
jailer's `/sys/fs/cgroup/<parent>/<id>`). Only `cpu.stat` is required; the
other files read as zero when their controller is not enabled in the
parent's `cgroup.subtree_control`.

| Field | Source | Notes |
| --- | --- | --- |
| `cpu_usage_usec` | `cpu.stat` `usage_usec` | Always present. |
| `cpu_user_usec`, `cpu_system_usec` | `cpu.stat` | System time includes KVM exits handled in the host kernel. |
| `cpu_throttled_usec` | `cpu.stat` `throttled_usec` | Needs the `cpu` controller and a `cpu.max` quota. High values mean the guest was CPU-starved by its own limit. |
| `mem_peak_bytes` | `memory.peak` | See below. Needs Linux 5.19+. |
| `mem_swap_peak_bytes` | `memory.swap.peak` | Same rules as `memory.peak`. |
| `oom_kills` | `memory.events` `oom_kill` | |
| `io_read_bytes`, `io_write_bytes`, `io_read_ops`, `io_write_ops` | `io.stat`, summed over devices | Needs the `io` controller. |

**Per-interval memory peak.** `memory.peak` is a lifetime high-water mark.
Since Linux 6.12, writing to it resets the peak seen through that file
descriptor only, so the agent opens `memory.peak` at the start of every
interval, writes to it, and reads the same descriptor at the end. On older
kernels it falls back to the lifetime value; an interval that did not start
in a fresh cgroup (after a pause, or `partial_start`) then carries the
`mem_peak_lifetime` flag, because its peak may belong to an earlier interval.

**Block IO.** Firecracker drives are files on the host, so `io.stat` is the
IO the VMM process did for the guest. Buffered writes are charged when the
host page cache writes them back, which can be after the interval (or the
VM) ended. Drives opened with `O_DIRECT` are charged immediately.

## Network (tap devices)

Counters are read on the host side of the guest's taps, so the host's `rx`
is the guest's `tx`. Several taps are summed.

**Finding the taps**, in order:

1. `tap` and `taps` in the identity sidecar. The orchestrator creates the
   taps, so it always knows their names. This is the reliable path.
2. Discovery: each process in the sandbox cgroup (`cgroup.procs`) is checked
   for open `/dev/net/tun` descriptors; `/proc/<pid>/fdinfo/<fd>` names the
   interface in its `iff:` line. Firecracker opens its taps when the network
   interface is configured, which is often after the cgroup is populated, so
   if none are found at start the agent looks again once a second for up to
   60 seconds. A VMM that opens its taps later than that, or a run shorter
   than the first retry, still needs the sidecar.

**Reading the counters.** With the jailer's `--netns`, the tap is not
visible in the host's `/sys/class/net`. The agent therefore opens a
`net/dev` file inside the VM's network namespace and keeps it open for the
whole run:

- If the sidecar gives `netns` (e.g. `/var/run/netns/<id>`), a short-lived
  thread `setns`es into it and opens `/proc/thread-self/net/dev`. Needs
  `CAP_SYS_ADMIN`.
- Otherwise, if discovery found a process holding the tap,
  `/proc/<pid>/net/dev` of that process.
- Otherwise, `/sys/class/net/<tap>/statistics` in the host namespace.

An open `/proc/.../net/dev` stays bound to its namespace and keeps it alive,
so the final read still works after the VMM has exited, which is exactly when
the stop interval closes. The namespace (and its taps) is released when the
run's last interval closes.

If the tap is gone before the final read, the interval keeps the last
counters it saw, so the traffic since then is lost rather than reported as a
negative number. A tap first found after the interval opened is assumed to be
fresh (baseline zero).

## Idle sampler

A counter says how much CPU a sandbox used in an interval, not when. To
answer "what would pausing after 30 s idle save?" exactly, the agent also
reads `cpu.stat` `usage_usec` of each **running** sandbox every tick and
calls the tick idle when the CPU it used was under a share of the vCPUs.
Consecutive idle ticks are a stretch; the closed interval records the
stretch lengths in `resources.idle`:

```json
"idle": {"sample_ms": 1000, "below_permille": 50, "min_ms": 1000,
         "stretches_ms": [41000, 3000], "ends_idle": true}
```

| Flag | Env | Default | |
| --- | --- | --- | --- |
| `--idle-sample` | `MVMETER_IDLE_SAMPLE` | `1s` | Tick (`500ms`, `2s`, ...). `off` turns the sampler off. |
| `--idle-below` | `MVMETER_IDLE_BELOW` | `5` | Percent of the vCPUs under which a tick is idle. |

- Cost: one small file read per running sandbox per tick, and no wake-ups
  while nothing runs. Paused and snapshotted intervals are not sampled.
- Stretch ends are as precise as the tick. Interior stretches shorter than
  one tick are not recorded; past 512 stretches in one interval the
  shortest are dropped and `min_ms` is raised, so the record stays exact for
  any timeout of at least `min_ms`.
- `starts_idle` / `ends_idle` mark a stretch touching the interval's start
  or end, so `mvmeter idle --what-if` can join stretches across intervals
  that an agent restart split.
- No stretches are recorded when vCPUs are unknown (idle has no meaning),
  or when the final reading was lost (`stats_lost`). The interval metered
  while the agent was down (`agent_restart`) has none either; a run that
  includes one falls back to the estimated range.
- The sampler measures host CPU of the VMM, so a guest spinning in a busy
  loop is busy and a guest blocked on IO is idle, which is what a pause
  policy would see.

## Testing

- `cargo test` runs the fake cgroup and fake `/proc` tests anywhere.
- `tests/real_net.rs` creates a real tap and a real network namespace; it
  runs as root with `/dev/net/tun` and skips otherwise.
- `scripts/demo-cgroup.sh` exercises the cgroup side on a real cgroup v2 host.
