# Fleet aggregator

`mvmeter fleet` collects every node's ledger into one fleet store, answers
fleet-wide cost questions with shared cost allocated by policy, and checks
the result against the cloud bill.

```
 node-1: agent ─▶ intervals.db ◀─ mvmeter serve ──┐
 node-2: agent ─▶ intervals.db ◀─ mvmeter serve ──┤  GET /v1/node
 node-N: agent ─▶ intervals.db ◀─ mvmeter serve ──┤  GET /v1/intervals?after=<seq>
                                                  ▼
                              mvmeter fleet pull ─▶ fleet.db ─▶ fleet cost
                                                              ─▶ fleet reconcile
                                                              ─▶ cost / idle / export / serve
```

## Transport: pull with a cursor

The aggregator pulls. Each node's SQLite ledger already numbers its rows
with a `seq` that only grows, so it is its own outbox: the aggregator
remembers the last `seq` it stored per node ledger and asks for the rows
after it.

- **Nothing to lose on the node.** If the aggregator is down for a day, the
  rows wait in the node's ledger and the next pull catches up (`--max-pages`
  per round, so one node far behind doesn't starve the rest). If the nodes
  prune their ledgers (`--retain`), the period must exceed the longest time the
  aggregator can be down.
- **Nothing counted twice.** `interval_id` is unique in the fleet store and
  a page is stored in the same transaction as the cursor that follows it.
  Re-pulling, restarting mid-page or replaying a node's ledger adds nothing.
- **Replaced ledgers.** Every SQLite ledger gets a random `ledger_id` when
  it is created. Cursors are keyed by it, so a node whose disk was wiped
  starts again from the top instead of skipping the new file's first rows.
- **The agent stays simple.** No outbox, retry queue or aggregator address
  on the nodes. `mvmeter serve` already runs there for `/metrics`.

## Node side: `mvmeter serve`

With a SQLite ledger, `serve` answers two more paths next to `/metrics`:

| Path | Returns |
| --- | --- |
| `/v1/node` | `node`, `ledger_id`, `max_seq`, host `vcpus`, `mem_bytes`, `boot_ms`, `instance_id` if known, and `open`: the intervals still open, as if they ended now |
| `/v1/intervals?after=<seq>&limit=<n>` | Up to `n` intervals (default 5,000, max 50,000) after `seq`, with `next` (the cursor for the next page) and `max` |

```bash
mvmeter --ledger /var/lib/mvmeter/intervals.db serve \
  --listen 0.0.0.0:9464 --node "$NODE_NAME" \
  --tls-cert /etc/mvmeter/tls/tls.crt --tls-key /etc/mvmeter/tls/tls.key \
  --tls-client-ca /etc/mvmeter/tls/ca.crt
```

- `--node` (or `NODE_NAME`) must match the agent's, since intervals carry
  the agent's node name. It defaults to the hostname, which in a pod is the
  pod name: pass `spec.nodeName` through the downward API, as for the agent.
- Capacity and boot time come from `/sys/devices/system/cpu/online`,
  `/proc/meminfo` and `btime` in `/proc/stat`. None of these are namespaced
  by a container, so they describe the host, not the pod.
- `instance_id` is read from `/sys/devices/virtual/dmi/id/board_asset_tag`
  on AWS Nitro instances. Elsewhere, pass `--instance-id` (or
  `MVMETER_INSTANCE_ID`). It is only used to match bill lines.
- What is still open comes from the agent's checkpoint, `<ledger>.open.json`.
  If the agent runs with another `--checkpoint`, pass the same to `serve`.
- The intervals carry tenant, session and task IDs. Serve them over mutual
  TLS (`--tls-client-ca`) and give the aggregator a client certificate. The
  API is on by default only then, or when `--listen` is a loopback address.
  Elsewhere `serve` answers 404 on both paths unless you pass `--fleet-api`.
  `--no-fleet-api` turns it off everywhere.

## Aggregator: `mvmeter fleet pull`

```bash
mvmeter fleet --store /var/lib/mvmeter/fleet.db pull \
  --targets-dns https://mvmeter-nodes.metering.svc:9464 \
  --ca-cert /etc/mvmeter/tls/ca.crt \
  --client-cert /etc/mvmeter/tls/client.crt --client-key /etc/mvmeter/tls/client.key \
  --every 30
```

Targets come from any mix of:

- `--target https://node-1:9464`, repeatable;
- `--targets-file nodes.txt`, one URL per line, re-read every round (a
  ConfigMap or a discovery sidecar can keep it current);
- `--targets-dns https://svc:9464`, every address the name resolves to, every
  round. A headless Service over the DaemonSet gives one address per node.
  Targets are then IPs, so the nodes' serving certificates need IP SANs, or
  use `--targets-file` with DNS names instead.

Each round pulls up to `--parallel` nodes at a time (default 16). A failed
node is logged and retried on the next round; `--every 0` pulls once and
exits non-zero if any node failed, for cron jobs and tests.

Each successful `/v1/node` call is also an uptime heartbeat: the store keeps
one row per node boot (`node`, `boot_ms`) with its capacity and the last
time it answered. A node is counted as up from `boot_ms` to its last answer,
so an aggregator restart or a few failed pulls don't lose uptime; a node
that dies for good loses at most one pull period.

The fleet store is a normal SQLite ledger with three extra tables
(`fleet_cursors`, `fleet_nodes`, `fleet_open`), so every other command works on it:

```bash
mvmeter --ledger /var/lib/mvmeter/fleet.db cost --by session --since 7d
mvmeter --ledger /var/lib/mvmeter/fleet.db serve --listen 127.0.0.1:9465   # fleet-wide /metrics and cost page
```

Sessions that span sandboxes on different nodes (pause, snapshot, restore
elsewhere) come together here, since grouping is by `identity.session`.

## Fleet cost and allocation: `mvmeter fleet cost`

```bash
mvmeter --rates price-model.json fleet cost --from 2026-11-01 --to 2026-12-01
mvmeter --rates price-model.json fleet cost --since 24h --by label:team --json
```

Fleet cost is what running the fleet cost, not what a customer is charged:
each interval is priced with its node's rate card for the exact seconds it
overlaps the window. Rounding, minimums and `adjustments` from the price
model are not applied here (they still apply to `cost`, `export` and
`serve`).

Each owner (`group_by`, default `tenant`) pays its sandboxes' **direct**
cost: allocated vCPUs and memory, pod overhead, storage, snapshots and
egress. Three
kinds of shared cost are then spread by policy, configured in an
`allocation` section of the same price model file:

```json
{
  "default": { "node_type": "m7i.2xlarge", "vcpu_second": 0.00000933, "gib_second": 0.00000117,
               "gb_month_stored": 0.08, "gb_egress": 0.09 },
  "allocation": {
    "group_by": "tenant",
    "vmm_overhead": { "cpu_millis": 50, "mem_bytes": 33554432 },
    "warm_pool": { "match": { "labels": { "pool": "warm" } },
                   "policy": { "kind": "by_allocated" } },
    "idle_capacity": { "kind": "to_owner", "owner": "platform" }
  }
}
```

| Pool | What it is | Default |
| --- | --- | --- |
| `vmm_overhead` | A fixed reservation per sandbox for the VMM process (raw Firecracker, Cloud Hypervisor), priced like pod overhead: CPU while running, memory while running or paused | `0`; each sandbox's owner pays its own (set `policy` to spread it instead) |
| `warm_pool` | Sandboxes booted ahead of demand, matched by `match` (tenant, node, runtime, labels). `null` turns it off | label `pool=warm`, shown as owner `(warm pool)` |
| `idle_capacity` | Per node: its vCPUs and memory for the time it was up, minus everything that ran on it (sandboxes, pod overhead, VMM, warm pool) | shown as owner `(idle capacity)` |

Policies are the core `AllocationPolicy`:

- `{"kind": "by_allocated"}`: in proportion to each owner's allocated vCPU
  and memory cost.
- `{"kind": "by_used"}`: in proportion to CPU time actually used plus peak
  memory held, at the same rates.
- `{"kind": "to_owner", "owner": "platform"}`: to one owner.

The defaults hide nothing inside a tenant's number: the pools appear as
their own rows until you choose to charge them out. Whatever the policies,
the TOTAL row equals node capacity plus storage and egress (for nodes that
report capacity), so allocation moves cost between owners and never creates
or drops any. A node whose sandboxes hold more than it has is reported as
overcommitted rather than given negative idle cost. Nodes that sent
intervals but never answered `/v1/node` are listed, since their idle
capacity is unknown.

A sandbox reaches the ledger when its interval closes: at a lifecycle event, or
at the agent's `--rollover` (1 hour by default). What is still running is not in
it yet, so with every pull a node also reports its open intervals, up to that
moment. `fleet cost` adds them, for the time no closed interval covers, and the
next pull replaces them. They are not in the fleet ledger: `cost`, `export` and
`serve` on `fleet.db` count closed intervals only.

Figures for the last hour still move a little, as open intervals close with their
final counters. If a node cannot say what is open (`mvmeter` before 0.4, or an
agent with `--checkpoint none`), `fleet cost` names it: up to an hour of what runs
there then counts as idle capacity.

Pools are spread fleet-wide over the window. Per-node spreading (a tenant
pays only for idle capacity on nodes it ran on) is a possible next step.

## Reconciliation: `mvmeter fleet reconcile`

The M2 exit test is the fleet total matching the cloud bill within 5%.
The meter's side is **node capacity**: each node's vCPUs and memory, for the
time it was up, at its rate card. That number does not depend on what ran
on the node, so a match checks three things at once:

1. the rate card splits the instance price correctly between vCPU and memory;
2. every billed instance runs a node that the aggregator pulls (otherwise it
   shows as `not metered`);
3. node uptime is tracked (a node that stopped answering shows a shortfall).

```bash
mvmeter --rates price-model.json fleet reconcile \
  --from 2026-11-01 --to 2026-12-01 \
  --bill ec2-november.csv \
  --bill-node-column lineItem/ResourceId --bill-cost-column lineItem/UnblendedCost
```

For example, with two metered nodes and one instance nobody installed the
agent on:

```
NODE                         STATUS        UP HOURS      METERED       BILLED     DIFF
i-0f00dfeed0000beef          not metered        0.0       0.0000     290.3040  -100.0%
ip-10-0-1-7.ec2.internal     ok               720.0     289.9000     290.3040    -0.1%
ip-10-0-2-9.ec2.internal     ok               719.5     289.7000     290.1024    -0.1%
TOTAL                        FAIL                       579.6000     870.7104   -33.4%
```

It exits non-zero when the fleet total is off by more than `--tolerance`
(default 5), so it can gate a CI job or a monthly check.

The bill is CSV with a header row. Rows are matched to nodes by node name or
instance ID, and rows with the same key are summed, so a raw Cost and Usage
Report export works once it is filtered to instance usage. With CUR in
Athena, something like this gives one row per instance (amortized, so
Savings Plans and Reserved Instances count at their effective cost):

```sql
SELECT line_item_resource_id AS node,
       SUM(CASE line_item_line_item_type
             WHEN 'SavingsPlanCoveredUsage' THEN savings_plan_savings_plan_effective_cost
             WHEN 'DiscountedUsage'         THEN reservation_effective_cost
             ELSE line_item_unblended_cost END) AS cost
FROM cur
WHERE line_item_product_code = 'AmazonEC2'
  AND (line_item_usage_type LIKE '%BoxUsage%' OR line_item_usage_type LIKE '%SpotUsage%')
  AND line_item_usage_start_date >= TIMESTAMP '2026-11-01 00:00:00'
  AND line_item_usage_start_date <  TIMESTAMP '2026-12-01 00:00:00'
GROUP BY 1
```

Storage (EBS, snapshots) and data transfer are separate bill lines and are
not part of this check. A simulated month in `crates/mvmeter-fleet/tests`
(nodes scaling in and out, 30 s pulls) lands within 0.1% of the bill it was
built from. The real gate needs a real month of a real cluster.

## Limits

- The fleet store is one SQLite file with one writer at a time. That is
  fine for tens of nodes and millions of intervals; Postgres or ClickHouse
  is the path for bigger fleets.
- Pull needs the aggregator to reach every node. Nodes behind NAT would need
  a push path, which is not built.
- Only SQLite node ledgers serve `/v1/intervals`. A JSONL ledger can be
  moved over with `mvmeter import`.
