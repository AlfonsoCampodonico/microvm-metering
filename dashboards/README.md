# Grafana dashboards

`mvmeter-cost.json` charts what `mvmeter serve` exposes to Prometheus
(see [docs/metrics.md](../docs/metrics.md)). It needs Grafana 10.4 or later
and a Prometheus data source that scrapes `mvmeter serve`.

## Panels

- **Overview**: total spend, idle compute spend, idle share of compute,
  vCPU utilization, sandbox hours and ledger lag over the selected range.
- **Cost**: spend per hour by tenant, component (compute, memory, storage,
  egress, overhead, snapshot), node and state; idle against busy compute; idle share
  per tenant; a table of tenants ranked by spend.
- **Usage per tenant**: vCPUs used, vCPU utilization, memory allocated,
  running sandboxes, network transmit and receive.
- **Ledger health**: seconds since the newest interval per scraped
  instance, and intervals closed per minute per node.
- **Model tokens**: token spend, sandbox plus token spend, model calls and
  tokens over the selected range; token spend per hour by model and by
  token type. Empty unless `serve` runs with `--spans` (see
  [docs/tokens.md](../docs/tokens.md)). Token series have no `node`, so the
  node variable does not filter them, and token spend is not part of
  **Total spend**.

Variables: data source, currency, tenant and node. Cost panels filter on
one currency so spend in different currencies is never summed.

## Import

In Grafana, go to **Dashboards → New → Import**, upload `mvmeter-cost.json`
and pick your Prometheus data source. The dashboard uid is `mvmeter-cost`.

With the Grafana Helm chart's dashboard sidecar, put the file in a
ConfigMap labelled `grafana_dashboard: "1"`:

```bash
kubectl create configmap mvmeter-dashboard \
  --from-file=mvmeter-cost.json=dashboards/mvmeter-cost.json
kubectl label configmap mvmeter-dashboard grafana_dashboard=1
```

The data source is a dashboard variable, so the sidecar needs no
`__inputs` rewriting.

## What it assumes

- `serve` runs with the default `--labels tenant,node,state`. With fewer
  labels the panels still work; the missing label shows as an empty legend.
  Don't add `session`, `task` or `sandbox` to a long-lived scrape just for
  this dashboard (see [cardinality](../docs/metrics.md#labels-and-cardinality)).
- Rates are per hour (`rate(...) * 3600`) so spend reads as a cost rate.
  Counters only move when intervals close, so short ranges look spiky.
- Changing the price model re-prices history and makes cost counters jump
  once; `increase()` treats a drop as a reset.
- Ledger lag uses the `instance` label Prometheus adds. Above 15 minutes
  (red) usually means the agent on that node stopped writing intervals.
  No data in that panel means no `mvmeter serve` target is being scraped.
