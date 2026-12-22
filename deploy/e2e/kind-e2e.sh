#!/usr/bin/env bash
# End-to-end test of the Helm chart on kind. kind nodes have no KVM, so each
# "sandbox" is a plain process placed in a child of the Firecracker cgroup
# root on the node, the same shape the jailer creates. Needs a cgroup v2 host
# (GitHub's ubuntu-24.04 runners are), docker, kind, kubectl and helm.
#
#   deploy/e2e/kind-e2e.sh            # build, create cluster, test, delete
#   KEEP=1 deploy/e2e/kind-e2e.sh     # leave the cluster up afterwards
#   SKIP_BUILD=1 IMAGE=mvmeter:dev deploy/e2e/kind-e2e.sh
set -euo pipefail

CLUSTER=${CLUSTER:-mvmeter-e2e}
IMAGE=${IMAGE:-mvmeter:e2e}
NS=${NS:-mvmeter}
RELEASE=mvmeter
NODE=$CLUSTER-control-plane
ROOT=/sys/fs/cgroup/firecracker
LEDGER=/var/lib/mvmeter/intervals.db
SM_CRD=https://raw.githubusercontent.com/prometheus-operator/prometheus-operator/v0.80.0/example/prometheus-operator-crd/monitoring.coreos.com_servicemonitors.yaml

cd "$(dirname "$0")/../.."

log() { printf '\n== %s\n' "$*"; }
fail() { printf 'FAIL: %s\n' "$*" >&2; exit 1; }
on_node() { docker exec "$NODE" "$@"; }
agent() { kubectl -n "$NS" exec "pod/$(pod)" -c agent -- "$@"; }
pod() {
  kubectl -n "$NS" get pod -l "app.kubernetes.io/instance=$RELEASE,app.kubernetes.io/component=agent" \
    --field-selector=status.phase=Running -o jsonpath='{.items[0].metadata.name}'
}
metrics() {
  kubectl get --raw "/api/v1/namespaces/$NS/pods/$(pod):9464/proxy/metrics"
}
# wait_for <seconds> <description> <command...>
wait_for() {
  local secs=$1 what=$2; shift 2
  for _ in $(seq "$secs"); do
    if "$@" >/dev/null 2>&1; then return 0; fi
    sleep 1
  done
  fail "timed out after ${secs}s waiting for $what"
}
has_metric() { metrics | grep -Eq "$1"; }
in_ledger() { agent mvmeter --ledger "$LEDGER" intervals | grep -Eq "$1"; }

dump() {
  log "diagnostics"
  kubectl -n "$NS" get pods -o wide || true
  kubectl -n "$NS" describe pods || true
  kubectl -n "$NS" logs -l "app.kubernetes.io/instance=$RELEASE,app.kubernetes.io/component=agent" --all-containers --tail=200 || true
  on_node ls -l /var/lib/mvmeter || true
}
cleanup() {
  local rc=$?
  [ $rc -ne 0 ] && dump
  if [ "${KEEP:-0}" != 1 ]; then kind delete cluster --name "$CLUSTER" >/dev/null 2>&1 || true; fi
  exit $rc
}
trap cleanup EXIT

if [ -z "${SKIP_BUILD:-}" ]; then
  log "build $IMAGE"
  docker build -f deploy/Dockerfile -t "$IMAGE" .
fi

log "cluster $CLUSTER"
kind get clusters 2>/dev/null | grep -qx "$CLUSTER" \
  || kind create cluster --name "$CLUSTER" --wait 120s
kind load docker-image "$IMAGE" --name "$CLUSTER"
[ "$(on_node stat -fc %T /sys/fs/cgroup)" = cgroup2fs ] \
  || fail "kind node is not on cgroup v2; the agent needs it"

log "ServiceMonitor CRD, fake Kata RuntimeClass"
kubectl apply --server-side -f "$SM_CRD"
# No KVM, so the "Kata" class runs plain runc; the agent only cares about the
# class name and the pod cgroup.
kubectl apply -f - <<'YAML'
apiVersion: node.k8s.io/v1
kind: RuntimeClass
metadata:
  name: kata-fake
handler: runc
overhead:
  podFixed:
    cpu: 250m
    memory: 64Mi
YAML
# kind sets kubelet's cgroupRoot to /kubelet.
KUBEPODS=
for dir in kubelet.slice/kubelet-kubepods.slice kubelet/kubepods kubepods.slice kubepods; do
  if on_node test -d "/sys/fs/cgroup/$dir"; then KUBEPODS=/sys/fs/cgroup/$dir; break; fi
done
if [ -z "$KUBEPODS" ]; then
  on_node find /sys/fs/cgroup -maxdepth 2 -type d
  fail "no pod cgroup root on the node"
fi
echo "pod cgroups: $KUBEPODS"

log "helm install"
helm lint deploy/helm/mvmeter
helm upgrade --install "$RELEASE" deploy/helm/mvmeter -n "$NS" --create-namespace \
  --set image.repository="${IMAGE%:*}" --set image.tag="${IMAGE##*:}" \
  --set image.pullPolicy=Never \
  --set serviceMonitor.enabled=true \
  --set 'agent.runtimes={firecracker,kata}' \
  --set agent.kata.cgroupRoot="$KUBEPODS" \
  --set grafana.dashboard.enabled=true \
  --set exporter.labels='tenant\,sandbox\,node\,state' \
  --set exporter.ui.enabled=true \
  --wait --timeout 3m
kubectl -n "$NS" rollout status ds/"$RELEASE" --timeout 2m
kubectl -n "$NS" get servicemonitor "$RELEASE" >/dev/null
kubectl -n "$NS" get configmap "$RELEASE-dashboard" -o jsonpath='{.data.mvmeter-cost\.json}' \
  | grep -q '"uid": "mvmeter-cost"' || fail "dashboard ConfigMap is missing the dashboard"
wait_for 30 "the exporter" metrics

log "identity sidecars"
for i in 1 2; do
  on_node sh -c "mkdir -p /run/mvmeter/identity && echo '{\"tenant\":\"e2e\",\"session\":\"s$i\",\"vcpus\":1,\"mem_mib\":128}' > /run/mvmeter/identity/e2e-$i.json"
done
# Per-VM cpu/memory/io files, as the jailer's --cgroup limits would enable.
on_node sh -c "echo '+cpu +memory +io' > $ROOT/cgroup.subtree_control" || true

log "sandbox e2e-1: runs 2s and exits"
on_node sh -c "mkdir -p $ROOT/e2e-1 && sh -c 'echo \$\$ > $ROOT/e2e-1/cgroup.procs; exec timeout 2 sh -c \"while :; do :; done\"' || true"
wait_for 30 "e2e-1 in the ledger" in_ledger '^e2e-1 +running'
wait_for 30 "e2e-1 in /metrics" has_metric 'mvmeter_sandbox_seconds_total\{[^}]*sandbox="e2e-1"[^}]*\} [1-9]'
metrics | grep -E 'mvmeter_cpu_used_seconds_total\{[^}]*sandbox="e2e-1"' \
  | grep -Eqv ' 0$' || fail "e2e-1 used no CPU"

log "sandbox e2e-2: paused and resumed over the event socket"
on_node sh -c "mkdir -p $ROOT/e2e-2"
docker exec -d "$NODE" sh -c "echo \$\$ > $ROOT/e2e-2/cgroup.procs; exec sleep 300"
wait_for 15 "e2e-2 to start" on_node grep -q '^populated 1' "$ROOT/e2e-2/cgroup.events"
sleep 1
agent mvmeter-agent notify e2e-2 pause
sleep 2
agent mvmeter-agent notify e2e-2 resume
sleep 1
on_node sh -c "echo 1 > $ROOT/e2e-2/cgroup.kill"
wait_for 30 "e2e-2 paused interval" in_ledger '^e2e-2 +paused'
wait_for 30 "e2e-2 in /metrics" has_metric 'mvmeter_intervals_total\{[^}]*sandbox="e2e-2"[^}]*state="paused"'

log "cost page over kubectl port-forward"
kubectl -n "$NS" port-forward "pod/$(pod)" 19465:9465 >/dev/null &
FORWARD=$!
page_shows_e2e() { curl -fsS "http://127.0.0.1:19465/ui/summary?since=all" | grep -q '"name":"e2e"'; }
wait_for 15 "the cost page to show tenant e2e" page_shows_e2e
curl -fsS http://127.0.0.1:19465/ | grep -q '<title>mvmeter</title>' || fail "no cost page at /"
kill "$FORWARD"

log "Kata pods: a kata-fake pod is metered, a runc pod is not"
kubectl create namespace e2e-pods --dry-run=client -o yaml | kubectl apply -f -
for kind in kata runc; do
  rc=""; [ $kind = kata ] && rc="runtimeClassName: kata-fake"
  kubectl -n e2e-pods apply -f - <<YAML
apiVersion: v1
kind: Pod
metadata:
  name: $kind-pod
  annotations:
    mvmeter.io/tenant: $kind-e2e
  labels:
    mvmeter.io/session: $kind-session
spec:
  $rc
  restartPolicy: Never
  terminationGracePeriodSeconds: 1
  containers:
    - name: work
      image: busybox:1.37
      command: [sh, -c, 'i=0; while [ \$i -lt 300000 ]; do i=\$((i+1)); done; sleep 2']
      resources:
        limits: {cpu: "1", memory: 64Mi}
YAML
done
kubectl -n e2e-pods wait pod/kata-pod pod/runc-pod --for=jsonpath='{.status.phase}'=Succeeded --timeout 3m
KATA_UID=$(kubectl -n e2e-pods get pod kata-pod -o jsonpath='{.metadata.uid}')
kubectl -n e2e-pods delete pod kata-pod runc-pod --wait
wait_for 60 "kata-pod ($KATA_UID) in the ledger" in_ledger "^$KATA_UID +running +kata-session"
wait_for 30 "kata-pod in /metrics" has_metric 'mvmeter_sandbox_seconds_total\{[^}]*tenant="kata-e2e"[^}]*sandbox="'"$KATA_UID"'"'
metrics | grep '^mvmeter_cost_total{' | grep 'tenant="kata-e2e"' | grep -q 'component="overhead"' \
  || fail "no overhead cost for the kata pod"
if metrics | grep -q 'tenant="runc-e2e"'; then fail "the runc pod was metered"; fi

log "ledger survives a pod restart"
old=$(pod)
kubectl -n "$NS" delete pod "$old" --wait
kubectl -n "$NS" rollout status ds/"$RELEASE" --timeout 2m
[ "$(pod)" != "$old" ] || fail "pod was not replaced"
wait_for 30 "e2e-1 in /metrics after restart" has_metric 'sandbox="e2e-1"'

log "metrics"
metrics | grep -E '^mvmeter_(sandbox_seconds|intervals|cost)_total'
log "PASS"
