# Try it

## 1. Price the example ledger (any OS)

```bash
cargo build
./target/debug/mvmeter --ledger examples/intervals.jsonl intervals
./target/debug/mvmeter --ledger examples/intervals.jsonl cost --by tenant
./target/debug/mvmeter --ledger examples/intervals.jsonl --rates examples/rates.json idle --by session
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
  --identity-dir /run/mvmeter/identity --ledger /var/lib/mvmeter/intervals.jsonl &

# Per VM, before boot:
echo '{"tenant":"acme","session":"sess-1","vcpus":2,"mem_mib":1024,"tap":"tap-vm1"}' \
  | sudo tee /run/mvmeter/identity/vm1.json

sudo jailer --id vm1 --exec-file /usr/bin/firecracker \
  --uid 1000 --gid 1000 --cgroup-version 2 \
  --cgroup cpu.max="200000 100000" --cgroup memory.max=1207959552 \
  -- --config-file vm1.json
```

When the guest powers off, `mvmeter cost --by session` shows it.

## 4. Metrics

```bash
./target/debug/mvmeter --ledger examples/intervals.jsonl --rates examples/price-model.json export
./target/debug/mvmeter --ledger examples/intervals.jsonl serve --listen 127.0.0.1:9464 &
curl -s localhost:9464/metrics | grep mvmeter_cost_total
```

See [metrics.md](metrics.md) for the metric list and an OTLP push.
