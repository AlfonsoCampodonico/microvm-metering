# Snapshot storage

A snapshot costs storage from the moment it is written until it is restored,
discarded or deleted. It usually outlives the VMM that wrote it: the
orchestrator pauses the VM, snapshots it, kills the VMM, and restores later,
sometimes much later. The agent meters that whole stretch, so one session
that runs, pauses, sits snapshotted for an hour and is restored shows as one
unbroken line of intervals, with the snapshot priced in each of them.

## What the agent needs

Tell the agent where the snapshot is, on the `snapshot` event:

```bash
curl --unix-socket /srv/jailer/firecracker/vm1/root/run/firecracker.socket \
  -X PUT http://localhost/snapshot/create \
  -d '{"snapshot_path": "/srv/snap/vm1/vmstate", "mem_file_path": "/srv/snap/vm1/mem"}'
sudo mvmeter-agent notify vm1 snapshot --snapshot-path /srv/snap/vm1
```

or as one line on the event socket:

```json
{"sandbox_id": "vm1", "event": "snapshot", "snapshot_paths": ["/srv/snap/vm1"]}
```

The agent must be able to read those paths under the same name. In Kubernetes,
list their directories in the chart's `agent.snapshotDirs`; otherwise the
intervals are flagged `snapshot_size_unknown` and not priced for storage.

Paths can be files or directories (a Cloud Hypervisor snapshot is a
directory). They can also go in the sandbox's identity sidecar as
`"snapshot_paths": [...]`, which is the easy route for Cloud Hypervisor: its
`vm.snapshotted` event says nothing about where the snapshot went, and the
sidecar is read on every snapshot.

The agent counts **bytes allocated on disk** (`st_blocks`), not file size.
A Firecracker memory file is as large as guest memory but sparse; a diff
snapshot even more so. Each snapshot of the same sandbox adds its paths, so
a full snapshot followed by diffs is counted as the sum. A directory too big to
measure at once is measured in the background, and the last known size stands
until then. When the size changes by 10% or more (and 1 MiB), the interval is
closed and the next one opens at the new size; until then smaller changes are
billed at the largest size seen. Paths that do not exist yet when they are
reported are looked for every 30 s, for 5 minutes.

## Object storage (S3)

The agent cannot see a snapshot once it is in object storage, so the
orchestrator reports what the sandbox's snapshots take there. It is held
apart from the files on the node, priced at its own rate, and both count
while both exist (a snapshot is often still on the node after it was
uploaded):

```bash
# Uploaded: 412 MB of new compressed chunks in the bucket.
sudo mvmeter-agent notify vm1 snapshot --object-bytes 412000000
# The uploaded copy was deleted, the files on the node were not.
sudo mvmeter-agent notify vm1 snapshot --object-bytes 0
```

On the socket the field is `snapshot_object_bytes`. Each report replaces
the last one, so send the total for the sandbox, not the increment. If the
store deduplicates chunks across snapshots, report the chunks this
snapshot's manifest references: a chunk shared by two snapshots is then
counted for both, which errs on the side of the snapshot's owner paying.

A report with only `snapshot_object_bytes` never changes the state of a
running VM, so it can arrive after the VM was woken. If a snapshot goes
straight to object storage, send `pause` before it. A report of 0 leaves the
state alone in every case.

## When it stops counting

| Part | Stops counting when |
| --- | --- |
| files on the node | every path is gone (checked every 30 s), or `discard` |
| object storage | a report of 0, `discard`, or a new VMM starting or restoring under the same sandbox ID, also while the agent was down |

```bash
sudo mvmeter-agent notify vm1 discard   # all of it, everywhere
```

A restored VM keeps paying for snapshot files that are still on disk, since
they still take space. Delete them, or send `discard`, once the restore no
longer needs them.

## Snapshots with no VM

A `snapshot` event for a sandbox ID with nothing running opens a
snapshot-only interval for it. That is how to meter a checkpoint kept to
fork new sandboxes from: give it an ID of its own, a sidecar
(`<id>.json`) with its tenant, and send `snapshot` when it is taken and
`discard` when its retention runs out. Forks are new sandboxes and are
metered as such.

## A hibernating orchestrator, end to end

An orchestrator that hibernates idle sandboxes, uploads hibernations that
stay asleep for ten minutes, and wakes them under the same ID:

| Step | What it sends | Effect |
| --- | --- | --- |
| pause, write `snap.mem` + `snap.state`, kill the VMM | `pause`, then `snapshot` with both files as paths | interval closes; the snapshot is metered on its own (`vmm_exited`) |
| upload after 10 minutes | `snapshot --object-bytes N` | new interval: node files + N bytes in object storage |
| wake: new VMM under the same ID, files deleted after the load | nothing extra (the new VMM's start) | object copy ends at the start; node files end when deleted |
| node lost, hibernation brought back on another node under the same ID | `snapshot` with the downloaded files and `--object-bytes N`, to the new node's agent | the new node meters it from there |

Pass the two snapshot files, not the directory that holds them, when that
directory also keeps disks the woken VM goes on using.

## What the ledger shows

A Firecracker sandbox that is paused at 10:00, snapshotted at 10:01, has its
VMM killed at 10:01:05 and is restored (new VMM, same ID) at 11:00:

| state | from | to | `snapshot_bytes` | flags |
| --- | --- | --- | --- | --- |
| running | 09:30 | 10:00 | 0 | |
| paused | 10:00 | 10:01 | 0 | |
| snapshotted | 10:01 | 10:01:05 | 812 MB | |
| snapshotted | 10:01:05 | 11:00 | 812 MB | `vmm_exited` |
| running | 11:00 | ... | 812 MB until the files are deleted | |

- The `vmm_exited` interval has no vCPUs, memory or counters: it is only
  the snapshot. It keeps the identity (tenant, session, task) the sandbox
  had.
- A `snapshotted` interval with no size gets `snapshot_size_unknown` and is
  not priced for storage. That is what you get from a `snapshot` event with
  neither paths nor bytes, and its interval ends with the VMM.
- An agent restart does not lose a held snapshot: it is in the checkpoint,
  and the time the agent was down is metered (`agent_restart`).

Restoring under a **new** sandbox ID is not joined to the old one by the
agent. Put the same `session` on both and `mvmeter cost --by session` adds
them up. A restore on another node under the same ID is joined by the ID
itself in the fleet view, but the lost node's agent cannot close its
snapshot interval: the snapshot is billed up to that agent's last flush.

## Pricing

Both parts are priced per GB-month (1 GB = 10^9 bytes, a month = 30 days)
and reported together as one cost component, `snapshot`:

| Interval field | Rate card field | Falls back to |
| --- | --- | --- |
| `snapshot_bytes` (on the node) | `snapshot_gb_month` | `gb_month_stored` |
| `snapshot_object_bytes` (object storage) | `object_gb_month` | `snapshot_gb_month`, then `gb_month_stored` |

```json
{ "node_type": "m7i.2xlarge", "vcpu_second": 0.0000116, "gib_second": 0.0000013,
  "gb_month_stored": 0.08, "gb_egress": 0.09, "object_gb_month": 0.023 }
```

Exports carry it as `mvmeter_cost_total{component="snapshot"}` and the
usage counter `mvmeter_snapshot_gb_seconds_total`
([metrics.md](metrics.md)). The `idle --what-if snapshot=...` estimate
charges the snapshots it would have taken at the same rate
([what-if.md](what-if.md)).
