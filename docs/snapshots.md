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

Paths can be files or directories (a Cloud Hypervisor snapshot is a
directory). They can also go in the sandbox's identity sidecar as
`"snapshot_paths": [...]`, which is the easy route for Cloud Hypervisor: its
`vm.snapshotted` event says nothing about where the snapshot went, and the
sidecar is read on every snapshot.

The agent counts **bytes allocated on disk** (`st_blocks`), not file size.
A Firecracker memory file is as large as guest memory but sparse; a diff
snapshot even more so. Each snapshot of the same sandbox adds its paths, so
a full snapshot followed by diffs is counted as the sum.

For a snapshot the agent cannot stat (uploaded to object storage, kept on
another host), report its size instead:

```bash
sudo mvmeter-agent notify vm1 snapshot --snapshot-bytes 1073741824
```

## When it stops counting

| Snapshot given as | Stops counting when |
| --- | --- |
| paths | every path is gone (checked every 30 s), or a `discard` event |
| bytes | a `discard` event, or a new VMM starts or restores under the same sandbox ID |

```bash
sudo mvmeter-agent notify vm1 discard
```

A restored VM keeps paying for snapshot files that are still on disk, since
they still take space. Delete them, or send `discard`, once the restore no
longer needs them.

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

Restoring under a **new** sandbox ID (or on another node) is not joined to
the old one by the agent. Put the same `session` on both and
`mvmeter cost --by session` adds them up.

## Pricing

`snapshot_bytes` is priced per GB-month (1 GB = 10^9 bytes, a month = 30
days) at the rate card's `snapshot_gb_month`, or `gb_month_stored` when it
is not set, and reported as its own cost component, `snapshot`:

```json
{ "node_type": "m7i.2xlarge", "vcpu_second": 0.0000116, "gib_second": 0.0000013,
  "gb_month_stored": 0.08, "gb_egress": 0.09, "snapshot_gb_month": 0.023 }
```

Exports carry it as `mvmeter_cost_total{component="snapshot"}` and the
usage counter `mvmeter_snapshot_gb_seconds_total`
([metrics.md](metrics.md)). The `idle --what-if snapshot=...` estimate
charges the snapshots it would have taken at the same rate
([what-if.md](what-if.md)).
