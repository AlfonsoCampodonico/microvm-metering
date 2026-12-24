# Kata Containers on Kubernetes

`mvmeter-agent --runtimes kata` meters pods that run under a Kata
RuntimeClass: one sandbox per pod, one microVM per sandbox. It can run next
to the other runtimes (`--runtimes kata,firecracker`).

## How it works

- **Timing** comes from the pod's cgroup, the same way as for Firecracker.
  kubelet creates one cgroup v2 per pod; `populated` in its `cgroup.events`
  flips when the sandbox starts and when it ends, and inotify reports both at
  once. Nothing is polled.
- **Which pods** comes from the Kubernetes API. The agent lists the pods on
  its node (`fieldSelector=spec.nodeName=<node>`), then watches them. A pod is
  metered when its `runtimeClassName` matches `--kata-runtime-classes`
  (default `kata*`), or when that RuntimeClass's `handler` matches
  `--kata-handlers` (default `kata*`), so a class named `secure` backed by the
  `kata-clh` handler counts too. Pods under runc or any other class are
  ignored.
- **Counters** are read from the pod cgroup, which holds the shim, the VMM,
  virtiofsd and the guest's vCPU threads, so they cover the whole microVM.
  The agent sees the cgroup being created, so its first reading is zero even
  if the pod's metadata arrives after the VM has started booting.

The sandbox ID in the ledger is the pod UID; `runtime` is `kata`.

Layouts it understands (the UID's dashes are underscores under systemd):

```text
systemd:  /sys/fs/cgroup/kubepods.slice/[kubepods-<qos>.slice/]kubepods[-<qos>]-pod<uid>.slice
cgroupfs: /sys/fs/cgroup/kubepods/[<qos>/]pod<uid>
```

`--kube-cgroup-root` overrides the root; by default it is whichever of the two
exists. If kubelet's `cgroupRoot` is set, the pods are further down and the
root has to be given (`agent.kata.cgroupRoot` in the chart). kind, for example,
sets it to `/kubelet`:

```text
systemd:  /sys/fs/cgroup/kubelet.slice/kubelet-kubepods.slice
cgroupfs: /sys/fs/cgroup/kubelet/kubepods
```

### Kata configuration

Set `sandbox_cgroup_only = true` in the Kata configuration (`[runtime]`
section). Otherwise Kata moves the VMM and its helpers into a separate
`kata_overhead` cgroup outside the pod, and the agent sees only the
container processes' share.

## Identity

Each of tenant, session and task is read from a list of keys, first match
wins, looking at the pod's annotations and then its labels:

| Field | Flag | Default key |
| --- | --- | --- |
| tenant | `--tenant-keys` | `mvmeter.io/tenant` |
| session | `--session-keys` | `mvmeter.io/session` |
| task | `--task-keys` | `mvmeter.io/task` |

```yaml
metadata:
  annotations:
    mvmeter.io/tenant: acme
    mvmeter.io/session: sess-9k2
  labels:
    mvmeter.io/task: build-4411
```

Every interval also gets the labels `k8s.namespace`, `k8s.pod` and
`k8s.runtime_class`, plus any keys listed in `--pod-labels`.
`--tenant-from-namespace` uses the namespace as the tenant when no tenant key
is set. Intervals with no tenant carry the `identity_missing` flag.

**Whoever creates a pod chooses its annotations and labels**, so a tenant key
is only as trustworthy as they are. Where namespaces belong to customers, use
`--tenant-namespace-only`: the tenant is always the namespace, and tenant keys
are ignored.

Identity is taken when the sandbox starts; later label changes do not move
usage that is already metered.

## Allocation and pod overhead

- `vcpu_alloc` and `mem_alloc_bytes` are the workload's size, the way Kata
  sizes the guest: the sum of container limits when every container sets
  one, otherwise requests. Init and sidecar containers follow the
  scheduler's rule (the larger of the long-running containers and the
  biggest init container). vCPUs are rounded up to whole cores.
- `overhead_cpu_millis` and `overhead_mem_bytes` come from the pod's
  `spec.overhead`, which the RuntimeClass admission controller copies from
  the RuntimeClass's `overhead.podFixed`. They are not part of the
  allocation above.

Pod overhead is priced at the same vCPU and GiB rates as the workload but
reported as its own `overhead` cost component (see
[data-model.md](data-model.md#pricing-rules-current)). Set
`"billing": {"exclude_overhead": true}` in the price model to leave it out.

Kata boots each guest with `default_vcpus` and `default_memory` on top of
what the containers ask for. If you want that charged, include it in the
RuntimeClass overhead:

```yaml
apiVersion: node.k8s.io/v1
kind: RuntimeClass
metadata:
  name: kata-fc
handler: kata-fc
overhead:
  podFixed:
    cpu: 250m
    memory: 160Mi
```

## What the agent needs

| Need | Why |
| --- | --- |
| `list` and `watch` on `pods` (cluster-wide, filtered to its node) | which pods are Kata, identity, allocation, overhead |
| `get` on `runtimeclasses.node.k8s.io` (optional) | match by handler; without it only class names match. Turn the lookup off with `--kata-handlers ''`. |
| the host's pod cgroup root, read-write | timing and counters (write: per-interval `memory.peak` reset) |
| `NODE_NAME` from the downward API (`spec.nodeName`) | which node's pods to list |
| a service account token (in-cluster) or `--kube-api` | API access; the token is re-read on every request |

RBAC:

```yaml
apiVersion: rbac.authorization.k8s.io/v1
kind: ClusterRole
metadata:
  name: mvmeter-agent
rules:
  - apiGroups: [""]
    resources: [pods]
    verbs: [list, watch]
  - apiGroups: [node.k8s.io]
    resources: [runtimeclasses]
    verbs: [get]
```

Every flag also reads an environment variable: `MVMETER_KUBE_CGROUP_ROOT`,
`MVMETER_KUBE_API`, `MVMETER_KATA_RUNTIME_CLASSES`, `MVMETER_KATA_HANDLERS`,
`MVMETER_TENANT_KEYS`, `MVMETER_SESSION_KEYS`, `MVMETER_TASK_KEYS`,
`MVMETER_POD_LABELS`, `MVMETER_TENANT_FROM_NAMESPACE`,
`MVMETER_TENANT_NAMESPACE_ONLY`.

Outside a cluster, `kubectl proxy` and `--kube-api http://127.0.0.1:8001`
work for trying it on one node.

## Edge cases

- **Agent restarts.** The agent lists pods before it looks at cgroups, so
  running Kata pods are reported at once as partial starts, and the gap
  since the last run is metered from the checkpoint.
- **Metadata late.** A pod cgroup that fills before its pod shows up in the
  watch waits for it, keeping the cgroup's start time, with one warning after
  60 seconds. If the pod stops first, its usage is kept for an hour and written
  once the metadata arrives.
- **API outages.** The watch resumes from its last version, lists again when
  that version has expired (HTTP 410), and backs off up to 30 seconds on
  errors. Cgroup timing does not depend on the API: pods that start during an
  outage are metered from their real start once it is over. A RuntimeClass
  lookup that fails is retried, not taken as "not Kata".
- **Recreated sandboxes.** When kubelet starts a new sandbox in the same pod
  cgroup, each run counts only the CPU and IO it used itself.
- **Short pods.** A pod that starts and stops between two looks is still
  metered (`missed_start`), as for Firecracker.
