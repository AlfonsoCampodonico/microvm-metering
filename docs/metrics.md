# Metrics export

> For billing systems that take raw usage records rather than metrics, see
> [cloudevents.md](cloudevents.md): one CloudEvent per interval.

`mvmeter` turns the interval ledger into metrics for Prometheus or any
OpenTelemetry backend. It reads the ledger, prices it with the price model
(`--rates`), groups it by the labels you choose, and emits cumulative
counters. `serve` keeps running totals and reads only intervals added since
the last scrape (see [ledger.md](ledger.md#how-serve-reads)). A restart
rebuilds them from the ledger, or from `--state` if old intervals are pruned.

## Prometheus

```bash
# Long-running endpoint; each scrape reads only new intervals
mvmeter --ledger /var/lib/mvmeter/intervals.db --rates prices.json \
  serve --listen 0.0.0.0:9464 --labels tenant,node,state

# One-shot, e.g. for node_exporter's textfile collector
mvmeter export --format prometheus > /var/lib/node_exporter/mvmeter.prom.$$ \
  && mv /var/lib/node_exporter/mvmeter.prom.$$ /var/lib/node_exporter/mvmeter.prom
```

`serve` answers `GET /metrics` and `GET /healthz`, over plain HTTP by
default. On a loopback address it also serves a [cost page](ui.md) at `/`. For HTTPS, and optionally mutual TLS:

```bash
mvmeter serve --listen 0.0.0.0:9464 \
  --tls-cert /etc/mvmeter/tls/tls.crt --tls-key /etc/mvmeter/tls/tls.key \
  --tls-client-ca /etc/mvmeter/tls/ca.crt   # optional: require client certs
```

The certificate files are re-read when they change, so a cert-manager
Secret mounted as a volume rotates without a restart. If a rotation is
half-written (new cert, old key), the previous certificate keeps serving
until both files match. The matching Prometheus scrape config:

```yaml
scheme: https
tls_config:
  ca_file: /etc/prometheus/mvmeter-ca.crt
  cert_file: /etc/prometheus/client.crt   # only with --tls-client-ca
  key_file: /etc/prometheus/client.key
```

## OpenTelemetry

```bash
# Print an OTLP/HTTP JSON ExportMetricsServiceRequest
mvmeter export --format otlp-json

# Push it to a collector over http or https
mvmeter export --endpoint https://otel-collector:4318/v1/metrics --service-name mvmeter

# Private CA, mutual TLS and auth headers
mvmeter export --endpoint https://otel-collector.observability:4318/v1/metrics \
  --ca-cert /etc/mvmeter/ca.pem \
  --client-cert /etc/mvmeter/tls.crt --client-key /etc/mvmeter/tls.key \
  --headers "authorization=Bearer%20$TOKEN"
```

The push options also read the standard OpenTelemetry variables, so a
Kubernetes CronJob can be configured with env vars and a mounted Secret:

| Flag | Environment variable |
| --- | --- |
| `--endpoint` | `OTEL_EXPORTER_OTLP_METRICS_ENDPOINT` |
| `--headers` | `OTEL_EXPORTER_OTLP_HEADERS` (`k=v,k2=v2`, values percent-encoded) |
| `--ca-cert` | `OTEL_EXPORTER_OTLP_CERTIFICATE` |
| `--client-cert` / `--client-key` | `OTEL_EXPORTER_OTLP_CLIENT_CERTIFICATE` / `OTEL_EXPORTER_OTLP_CLIENT_KEY` |

Without `--ca-cert`, https trusts the bundled Mozilla web PKI roots, not the
system store. `HTTPS_PROXY`, `HTTP_PROXY` and `NO_PROXY` are honored. When an
endpoint is set, by flag or by env var, `export` pushes rather than prints.

Run the push from cron or a Kubernetes CronJob. Counters are cumulative
(`aggregationTemporality: 2`) with `startTimeUnixNano` at the first interval
in the ledger, so pushing more or less often doesn't change the totals.

## Post-quantum TLS

Both TLS paths (`serve` and the OTLP push) use rustls with the aws-lc-rs
backend. They offer the hybrid post-quantum key exchange **X25519MLKEM768**
first and fall back to classical X25519/ECDHE for peers that lack it.
Prometheus built with Go 1.24 or later, and recent OpenTelemetry Collector
builds, negotiate X25519MLKEM768 by default.

To refuse anything else, pass `--require-post-quantum` to `serve` or
`export`. Only X25519MLKEM768 over TLS 1.3 is then accepted, so older
scrapers or collectors fail the handshake (`NoKxGroupsInCommon` in the log).

Certificates and signatures are still classical (RSA/ECDSA), which is the
current state of the web PKI. The key exchange is what protects recorded
traffic from later decryption.

Building aws-lc-rs needs a C compiler (and CMake on some targets).

## Metrics

| Prometheus | OpenTelemetry | Unit | Extra labels |
| --- | --- | --- | --- |
| `mvmeter_cost_total` | `mvmeter.cost` | currency | `currency`, `component` (compute, memory, storage, egress, overhead, snapshot) |
| `mvmeter_idle_compute_cost_total` | `mvmeter.cost.idle_compute` | currency | `currency` |
| `mvmeter_sandbox_seconds_total` | `mvmeter.sandbox.time` | s | |
| `mvmeter_cpu_allocated_seconds_total` | `mvmeter.cpu.allocated` | s | |
| `mvmeter_cpu_used_seconds_total` | `mvmeter.cpu.used` | s | |
| `mvmeter_memory_allocated_gib_seconds_total` | `mvmeter.memory.allocated` | GiB·s | |
| `mvmeter_snapshot_gb_seconds_total` | `mvmeter.snapshot.stored` | GB·s | |
| `mvmeter_network_transmit_bytes_total` | `mvmeter.network.transmit` | bytes | |
| `mvmeter_network_receive_bytes_total` | `mvmeter.network.receive` | bytes | |
| `mvmeter_intervals_total` | `mvmeter.intervals` | intervals | |
| `mvmeter_ledger_last_interval_end_timestamp_seconds` (gauge) | `mvmeter.ledger.last_interval_end` | s | none |

Every series also carries the grouping labels from `--labels`.

With `--spans`, `mvmeter_token_cost_total`, `mvmeter_tokens_total` and
`mvmeter_model_calls_total` are added for model calls; see
[tokens.md](tokens.md#metrics-and-cloudevents).

## Labels and cardinality

`--labels` takes a comma-separated list of `tenant`, `session`, `task`,
`sandbox`, `node`, `runtime`, `state` and `label:<key>` (a key from
`identity.labels`, exported as `label_<key>`). The default is
`tenant,node,state`.

`session`, `task` and `sandbox` create one series per value and never go
away, because the ledger keeps every interval. Use them for one-off exports,
not for a long-lived scrape. For per-session cost, use `mvmeter cost --by
session` against the ledger instead.

## Useful queries

A ready-made Grafana board built on these metrics is in
[dashboards/](../dashboards/README.md).

```promql
# Spend per tenant over the last day
sum by (tenant) (increase(mvmeter_cost_total[1d]))

# Share of compute spend that was idle
sum(rate(mvmeter_idle_compute_cost_total[1h]))
  / sum(rate(mvmeter_cost_total{component="compute"}[1h]))

# Fleet CPU utilization of allocated vCPUs
sum(rate(mvmeter_cpu_used_seconds_total[5m]))
  / sum(rate(mvmeter_cpu_allocated_seconds_total[5m]))

# Alert when the ledger stops growing
time() - mvmeter_ledger_last_interval_end_timestamp_seconds > 900
```

## Caveats

- Counters come from closed intervals, so a sandbox shows up when its
  interval ends: at the next lifecycle event, or after the agent's
  `--rollover` (1 hour by default) while it keeps running.
- Changing the price model re-prices history: cost counters jump up or down
  once. `increase()` treats a drop as a reset.
- `--since` is refused by `serve`, because a sliding window would make
  counters go down.
