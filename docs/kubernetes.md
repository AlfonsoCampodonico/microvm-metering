# Kubernetes

The Helm chart in `deploy/helm/mvmeter` runs `mvmeter-agent` as a DaemonSet on
the nodes that host microVMs, with `mvmeter serve` beside it exposing
`/metrics` for Prometheus.

```bash
docker build -f deploy/Dockerfile -t ghcr.io/<you>/mvmeter:dev .
helm install mvmeter deploy/helm/mvmeter -n mvmeter --create-namespace \
  --set image.repository=ghcr.io/<you>/mvmeter --set image.tag=dev \
  --set nodeSelector."node\.kubernetes\.io/kvm"=true \
  --set serviceMonitor.enabled=true
```

Tagging `v*` builds and pushes `ghcr.io/<owner>/mvmeter` (workflow `image`).

## What runs on each node

| Container | Command | Runs as |
| --- | --- | --- |
| `agent` | `mvmeter-agent` | root, privileged (configurable) |
| `exporter` | `mvmeter serve` on `:9464` | root uid, no capabilities, read-only rootfs |

The VMMs themselves stay outside Kubernetes (or in whatever runs them); the
agent only needs to see their cgroups and `/proc` entries. The pod uses:

| Host path | Why | Value |
| --- | --- | --- |
| `/sys/fs/cgroup/firecracker` | jailer's per-VM cgroups (created empty if missing, mounted at `/host/sys/fs/cgroup/firecracker`) | `agent.firecracker.cgroupRoot` |
| `/sys/fs/cgroup/cloud-hypervisor` | per-VMM cgroups | `agent.cloudHypervisor.cgroupRoot` |
| `/run/mvmeter` | event socket, identity sidecars, Cloud Hypervisor event files | `agent.runDir` |
| `/var/lib/mvmeter` | SQLite ledger (+ `-wal`/`-shm`), shared by both containers | `agent.dataDir` |
| `/sys/fs/cgroup/kubepods.slice` | Kata pods' cgroups (must exist; `kubepods` on cgroupfs-driver nodes) | `agent.kata.cgroupRoot` |
| each of `agent.snapshotDirs` (none by default) | snapshot files to measure, read-only | `agent.snapshotDirs` |
| `/var/run/netns` | taps in per-VM network namespaces (`HostToContainer` propagation) | `agent.mountNetns` |

`hostPID` is on because `cgroup.procs` lists host pids, and tap discovery
reads their `/proc/<pid>/fdinfo`. `hostNetwork` (default on) lets the agent
read taps in the host namespace from `/sys/class/net`, and puts `/metrics` on
`<node IP>:9464`; pick another `exporter.port` if that clashes.

Paths the orchestrator uses (socket, identity dir, events dir) are the same on
the host and in the container. Cgroup roots are not: an explicit `cgroup` in a
`notify` message must use the container path (`/host/sys/fs/cgroup/...`) or be
left out so the agent derives it from the sandbox ID.

If snapshots are written on the node, list their directories, e.g.
`agent.snapshotDirs: [/srv/snap]`. The agent measures the paths it is told
about and can only do so if it sees them; without this, node snapshot storage
is flagged `snapshot_size_unknown` and costs 0.

The ledger lives on the node. Deleting or upgrading the pod keeps it, and a
restarted agent carries on with the VMs that were running, metering the time
it was down. `agent.rollover` (default `1h`) writes long-lived sandboxes to the
ledger while they run, and `agent.retain` (default off) deletes old ones; see
[ledger.md](ledger.md#retention). The exporter keeps its counters in
`serve.state.json` next to the ledger (`exporter.keepState`).

## Kata pods

`agent.runtimes: [kata]` (alone or with the others) meters pods under a Kata
RuntimeClass; see [kata.md](kata.md). The chart then mounts the pod cgroup
root, automounts the service account token, and creates a ClusterRole and
binding for `pods` (list, watch) and `runtimeclasses` (get); `rbac.create:
false` leaves RBAC to you. Class and handler patterns and the identity keys
are under `agent.kata`. Where namespaces belong to customers, set
`agent.kata.tenantNamespaceOnly: true`, since pod authors choose their own
annotations.

## Prometheus

- prometheus-operator: `serviceMonitor.enabled=true`. Scrapes each pod through
  the headless Service, sets `instance` to the node name and keeps the
  ledger's own `node` label (`honorLabels`).
- Annotation-based scrape configs: `podScrapeAnnotations=true`.
- Labels on the series: `exporter.labels` (default `tenant,node,state`; see
  [metrics.md](metrics.md) on cardinality).
- Prices: put a price model under `exporter.priceModel` (rendered to a
  ConfigMap) or point `exporter.existingPriceModelConfigMap` at one with a
  `price-model.json` key.
- Other `serve` flags: `exporter.extraArgs`, e.g.
  `--spans=/var/lib/mvmeter/spans.jsonl` for token metrics
  ([tokens.md](tokens.md)); the file must be under `agent.dataDir`, the only
  host path the exporter mounts. `agent.extraArgs` does the same for
  `mvmeter-agent` (e.g. `--idle-sample=off`).

Each node reports only its own ledger, so sum across instances in queries:

```promql
sum by (tenant) (increase(mvmeter_cost_total[1d]))
```

## Cost page

The operator's [cost page](ui.md) lists every tenant and has no login, so in
the chart it only listens on a pod's `127.0.0.1`, is not on a Service, and is
off by default. Open it with `kubectl port-forward`. The names below are for a
release called `mvmeter` in the namespace `mvmeter`.

**All nodes**, if you run the [fleet aggregator](#tls-and-the-fleet-aggregator):
set `fleet.ui.enabled=true`. The page runs beside the aggregator, reads its
`fleet.db` and uses the exporter's price model:

```bash
kubectl -n mvmeter port-forward deploy/mvmeter-fleet 9465   # then open http://127.0.0.1:9465
```

**One node**, with nothing else to set up: set `exporter.ui.enabled=true` and
pick the pod on the node you want to see:

```bash
kubectl -n mvmeter get pod -o wide -l app.kubernetes.io/component=agent
kubectl -n mvmeter port-forward pod/<pod> 9465   # then open http://127.0.0.1:9465
```

With `hostNetwork` (the default) the agent pod's `127.0.0.1` is the node's, so
other processes and `hostNetwork` pods on that node can open the page too.
`exporter.ui.port` changes the port if 9465 is taken on the node. The
aggregator's pod has a network of its own, so `fleet.ui` doesn't have this
problem.

## TLS and the fleet aggregator

The exporter starts with `--no-fleet-api` unless `exporter.fleetApi.enabled`
is set, because `/v1/intervals` returns tenant and session IDs. Turning it on
requires `exporter.tls.enabled` with a client CA:

```yaml
exporter:
  tls:
    enabled: true
    secretName: mvmeter-node-tls      # tls.crt, tls.key, ca.crt
    requireClientCert: true
  fleetApi:
    enabled: true
fleet:
  enabled: true
  clientCertSecretName: mvmeter-fleet-client   # tls.crt, tls.key, ca.crt
serviceMonitor:
  scheme: https
  tlsConfig: {}   # ca + client cert for Prometheus
```

`fleet.enabled` adds a single-replica Deployment running `mvmeter fleet
pull --targets-dns https://<release>.<namespace>.svc:<port>` with `fleet.db`
on a PVC (see [fleet.md](fleet.md)). The headless Service resolves to pod
IPs, which are node IPs with `hostNetwork`, so the exporters' serving
certificates must carry those IPs as SANs. With TLS on, the probes switch to
TCP checks since kubelet has no client certificate.

The exporter sets `NODE_NAME` from `spec.nodeName` so `/v1/node` matches the
agent, and `exporter.instanceId` sets `MVMETER_INSTANCE_ID` where the DMI asset
tag (AWS Nitro) isn't available.

## Grafana

`grafana.dashboard.enabled=true` ships `dashboards/mvmeter-cost.json` as a
ConfigMap labelled `grafana_dashboard: "1"` for the Grafana chart's sidecar
(`grafana.dashboard.namespace` if the sidecar only watches its own
namespace). The chart links the file rather than copying it.

## Hardening

`agent.securityContext` defaults to `privileged: true`: the agent `setns`es
into VM network namespaces, resets `memory.peak` in VM cgroups, and reads
`/proc` of processes owned by the jailer's uid. If you don't need network
accounting inside VM namespaces, this is a starting point (not yet covered by
the e2e test):

```yaml
agent:
  securityContext:
    privileged: false
    capabilities: {drop: [ALL], add: [SYS_PTRACE, DAC_READ_SEARCH, DAC_OVERRIDE]}
```

## End-to-end test

`deploy/e2e/kind-e2e.sh` builds the image, starts a kind cluster, installs the
chart (with the ServiceMonitor CRD), and on the kind node creates sandbox
cgroups with plain processes in them, since kind has no KVM. It checks that
the ledger and `/metrics` show them, that a pod under a `kata-fake`
RuntimeClass (handler `runc`, with overhead) is metered by pod UID with its
tenant annotation and an `overhead` cost while a plain pod is not, that a pause sent with
`mvmeter-agent notify` over the host event socket splits the interval, and
that the ledger survives a pod restart. It needs a cgroup v2 host. It is not part
of regular CI: run it by hand, or start the `kubernetes` workflow from the
Actions tab.

```bash
deploy/e2e/kind-e2e.sh          # KEEP=1 leaves the cluster up
```
