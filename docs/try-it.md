# Try it

## 1. Price the example ledger (any OS)

```bash
cargo build
./target/debug/mvmeter --ledger examples/intervals.jsonl intervals
./target/debug/mvmeter --ledger examples/intervals.jsonl cost --by tenant
./target/debug/mvmeter --ledger examples/intervals.jsonl --rates examples/rates.json idle --by session
./target/debug/mvmeter --ledger examples/intervals.jsonl --rates examples/rates.json idle --by session --what-if pause=30s
```

## 2. Real cgroup v2, no KVM (Linux, root)

`scripts/demo-cgroup.sh` creates child cgroups the way the Firecracker jailer
does, runs a short busy loop in each, and prints what the agent recorded:

```bash
sudo CGROUP_ROOT=/sys/fs/cgroup/mvmeter-demo ./scripts/demo-cgroup.sh
```

```
SANDBOX                  STATE        SESSION              SECS  ACTIVE         COST
demo-1                   running      sess-1                0.3    100%    $0.000004
demo-2                   running      sess-1                0.6    100%    $0.000007
demo-3                   running      sess-2                0.9    100%    $0.000011
demo-4                   running      sess-2                0.0      5%    $0.000000
```

`demo-4` ran for a few milliseconds and is still metered.

## 3. Firecracker (Linux with KVM, root)

Start the agent first, then launch VMs through the jailer with cgroup v2. The
jailer only creates a per-VM cgroup when at least one `--cgroup` limit is set:

```bash
sudo mvmeter-agent --cgroup-root /sys/fs/cgroup/firecracker \
  --identity-dir /run/mvmeter/identity --ledger /var/lib/mvmeter/intervals.db &

# Per VM, before boot:
echo '{"tenant":"acme","session":"sess-1","vcpus":2,"mem_mib":1024,"tap":"tap-vm1"}' \
  | sudo tee /run/mvmeter/identity/vm1.json

sudo jailer --id vm1 --exec-file /usr/bin/firecracker \
  --uid 1000 --gid 1000 --cgroup-version 2 \
  --cgroup cpu.max="200000 100000" --cgroup memory.max=1207959552 \
  -- --config-file vm1.json
```

When the guest powers off, `mvmeter cost --by session` shows it.

### Pause, resume and snapshots

Firecracker pauses over its API socket and tells nobody, so whatever calls the
API tells the agent right after the call succeeds:

```bash
curl --unix-socket /srv/jailer/firecracker/vm1/root/run/firecracker.socket \
  -X PATCH http://localhost/vm -d '{"state": "Paused"}'
sudo mvmeter-agent notify vm1 pause    # or write one JSON line to the socket
```

The socket is `/run/mvmeter/events.sock` (`--event-socket`, `none` to turn it
off) and takes one JSON object per line, answering `ok` or `error: ...`:

```json
{"sandbox_id": "vm1", "event": "pause", "at_ms": 1766242800123}
```

`event` is `pause`, `resume`, `snapshot`, `restore` or `discard` (`start` and
`stop` too, for runtimes the agent can't watch). Give a snapshot its location
(`--snapshot-path /srv/snap/vm1`, and `--object-bytes` once it is in S3) so
its storage is metered until it is deleted, even after the VMM exits; see
[snapshots.md](snapshots.md). If you pause with the cgroup freezer
instead (`echo 1 > /sys/fs/cgroup/firecracker/vm1/cgroup.freeze`), the agent
sees it on its own and nothing needs to be sent.

## 4. Cloud Hypervisor (Linux with KVM, root)

Cloud Hypervisor reports its own lifecycle through `--event-monitor`. Give each
VMM a file named after the sandbox in the agent's events directory, and put the
VMM in a cgroup of the same name (Cloud Hypervisor doesn't create one):

```bash
sudo mvmeter-agent --runtimes firecracker,cloud-hypervisor \
  --ch-events-dir /run/mvmeter/cloud-hypervisor \
  --ch-cgroup-root /sys/fs/cgroup/cloud-hypervisor \
  --identity-dir /run/mvmeter/identity --ledger /var/lib/mvmeter/intervals.db &

sudo mkdir -p /sys/fs/cgroup/cloud-hypervisor/vm2
echo $$ | sudo tee /sys/fs/cgroup/cloud-hypervisor/vm2/cgroup.procs
cloud-hypervisor --api-socket /run/ch-vm2.sock \
  --event-monitor path=/run/mvmeter/cloud-hypervisor/vm2.events \
  --cpus boot=2 --memory size=1G --kernel vmlinux --disk path=rootfs.img
```

`vm.booting` opens the interval; `vm.paused`, `vm.resumed`, `vm.snapshotted`
and `vm.restored` split it; `vm.shutdown` closes it. Nothing needs to be sent
to the event socket.

## 5. Metrics

```bash
./target/debug/mvmeter --ledger examples/intervals.jsonl --rates examples/price-model.json export
./target/debug/mvmeter --ledger examples/intervals.jsonl serve --listen 127.0.0.1:9464 &
curl -s localhost:9464/metrics | grep mvmeter_cost_total
```

See [metrics.md](metrics.md) for the metric list and an OTLP push.

For billing systems, print one CloudEvent per interval instead:

```bash
./target/debug/mvmeter --ledger examples/intervals.jsonl --rates examples/price-model.json \
  export --format cloudevents --subject tenant
```

See [cloudevents.md](cloudevents.md) for the event format and pushing to
OpenMeter.
