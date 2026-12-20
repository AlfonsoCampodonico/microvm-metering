//! OpenTelemetry metrics as OTLP/HTTP JSON (`ExportMetricsServiceRequest`).
//!
//! The JSON can be written to a file or POSTed to a collector's
//! `/v1/metrics` endpoint with `Content-Type: application/json`.

use serde_json::{json, Value};

use crate::{Point, Snapshot};

type Extra = Option<(&'static str, &'static str)>;

/// One exported metric: how to name it and how to read it off a [`Point`].
pub(crate) struct MetricDef {
    /// Prometheus name without the `mvmeter_` prefix.
    pub prom_name: &'static str,
    /// OpenTelemetry name.
    pub otel_name: &'static str,
    pub unit: &'static str,
    pub help: &'static str,
    pub is_cost: bool,
    pub is_int: bool,
    pub values: fn(&Point) -> Vec<(Extra, f64)>,
}

pub(crate) const METRICS: &[MetricDef] = &[
    MetricDef {
        prom_name: "cost_total",
        otel_name: "mvmeter.cost",
        unit: "{currency}",
        help: "Derived cost of sandbox usage, by cost component.",
        is_cost: true,
        is_int: false,
        values: |p| {
            vec![
                (Some(("component", "compute")), p.cost_compute),
                (Some(("component", "memory")), p.cost_memory),
                (Some(("component", "storage")), p.cost_storage),
                (Some(("component", "egress")), p.cost_egress),
                (Some(("component", "overhead")), p.cost_overhead),
                (Some(("component", "snapshot")), p.cost_snapshot),
            ]
        },
    },
    MetricDef {
        prom_name: "idle_compute_cost_total",
        otel_name: "mvmeter.cost.idle_compute",
        unit: "{currency}",
        help: "Share of compute cost spent on allocated but unused vCPU time.",
        is_cost: true,
        is_int: false,
        values: |p| vec![(None, p.cost_idle_compute)],
    },
    MetricDef {
        prom_name: "sandbox_seconds_total",
        otel_name: "mvmeter.sandbox.time",
        unit: "s",
        help: "Wall-clock sandbox time covered by usage intervals.",
        is_cost: false,
        is_int: false,
        values: |p| vec![(None, p.wall_secs)],
    },
    MetricDef {
        prom_name: "cpu_allocated_seconds_total",
        otel_name: "mvmeter.cpu.allocated",
        unit: "s",
        help: "vCPU-seconds allocated to running sandboxes.",
        is_cost: false,
        is_int: false,
        values: |p| vec![(None, p.cpu_alloc_secs)],
    },
    MetricDef {
        prom_name: "cpu_used_seconds_total",
        otel_name: "mvmeter.cpu.used",
        unit: "s",
        help: "CPU-seconds consumed by sandboxes.",
        is_cost: false,
        is_int: false,
        values: |p| vec![(None, p.cpu_used_secs)],
    },
    MetricDef {
        prom_name: "memory_allocated_gib_seconds_total",
        otel_name: "mvmeter.memory.allocated",
        unit: "GiBy.s",
        help: "GiB-seconds of memory held by running and paused sandboxes.",
        is_cost: false,
        is_int: false,
        values: |p| vec![(None, p.mem_alloc_gib_secs)],
    },
    MetricDef {
        prom_name: "snapshot_gb_seconds_total",
        otel_name: "mvmeter.snapshot.stored",
        unit: "GBy.s",
        help: "GB-seconds of snapshot storage held (1 GB = 10^9 bytes).",
        is_cost: false,
        is_int: false,
        values: |p| vec![(None, p.snapshot_gb_secs)],
    },
    MetricDef {
        prom_name: "network_transmit_bytes_total",
        otel_name: "mvmeter.network.transmit",
        unit: "By",
        help: "Bytes sent by sandboxes.",
        is_cost: false,
        is_int: true,
        values: |p| vec![(None, p.net_tx_bytes as f64)],
    },
    MetricDef {
        prom_name: "network_receive_bytes_total",
        otel_name: "mvmeter.network.receive",
        unit: "By",
        help: "Bytes received by sandboxes.",
        is_cost: false,
        is_int: true,
        values: |p| vec![(None, p.net_rx_bytes as f64)],
    },
    MetricDef {
        prom_name: "intervals_total",
        otel_name: "mvmeter.intervals",
        unit: "{interval}",
        help: "Usage intervals recorded.",
        is_cost: false,
        is_int: true,
        values: |p| vec![(None, p.intervals as f64)],
    },
];

/// Build an OTLP JSON request. `now_ms` is the observation time; counters
/// start at the earliest interval in the snapshot.
pub fn request(s: &Snapshot, now_ms: u64, service_name: &str) -> Value {
    let start = &ns(s.first_start_ms);
    let now = &ns(now_ms);
    let mut metrics: Vec<Value> = METRICS
        .iter()
        .map(|m| {
            let points: Vec<Value> = s
                .points
                .iter()
                .flat_map(|(key, p)| {
                    (m.values)(p).into_iter().map(move |(extra, v)| {
                        let mut attrs: Vec<Value> = s
                            .label_names
                            .iter()
                            .zip(key)
                            .map(|(k, v)| attr(k, v))
                            .collect();
                        if m.is_cost {
                            attrs.push(attr("currency", &s.currency));
                        }
                        if let Some((k, val)) = extra {
                            attrs.push(attr(k, val));
                        }
                        let mut dp = json!({
                            "attributes": attrs,
                            "startTimeUnixNano": start,
                            "timeUnixNano": now,
                        });
                        if m.is_int {
                            // OTLP JSON encodes int64 as a string.
                            dp["asInt"] = json!((v as u64).to_string());
                        } else {
                            dp["asDouble"] = json!(v);
                        }
                        dp
                    })
                })
                .collect();
            json!({
                "name": m.otel_name,
                "unit": m.unit,
                "description": m.help,
                "sum": {
                    "dataPoints": points,
                    // AGGREGATION_TEMPORALITY_CUMULATIVE
                    "aggregationTemporality": 2,
                    "isMonotonic": true,
                },
            })
        })
        .collect();
    metrics.push(json!({
        "name": "mvmeter.ledger.last_interval_end",
        "unit": "s",
        "description": "End time of the newest interval in the ledger.",
        "gauge": { "dataPoints": [{
            "timeUnixNano": now,
            "asDouble": s.last_end_ms as f64 / 1000.0,
        }]},
    }));
    json!({
        "resourceMetrics": [{
            "resource": { "attributes": [attr("service.name", service_name)] },
            "scopeMetrics": [{
                "scope": { "name": "mvmeter", "version": env!("CARGO_PKG_VERSION") },
                "metrics": metrics,
            }],
        }],
    })
}

fn attr(k: &str, v: &str) -> Value {
    json!({ "key": k, "value": { "stringValue": v } })
}

fn ns(ms: u64) -> String {
    (ms as u128 * 1_000_000).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{aggregate, aggregate::tests::sample, Dimension};

    #[test]
    fn builds_cumulative_sums() {
        let (is, cs) = sample();
        let s = aggregate(&is, &cs, &[Dimension::Tenant], "EUR");
        let r = request(&s, 30_000, "mvmeter");
        let metrics = &r["resourceMetrics"][0]["scopeMetrics"][0]["metrics"];
        let cost = &metrics[0];
        assert_eq!(cost["name"], "mvmeter.cost");
        assert_eq!(cost["sum"]["aggregationTemporality"], 2);
        let dp = &cost["sum"]["dataPoints"][0];
        assert_eq!(dp["startTimeUnixNano"], "1000000000");
        assert_eq!(dp["timeUnixNano"], "30000000000");
        let attrs = dp["attributes"].as_array().unwrap();
        assert!(attrs.contains(&attr("currency", "EUR")));
        assert!(attrs.contains(&attr("component", "compute")));
        let intervals = metrics
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["name"] == "mvmeter.intervals")
            .unwrap();
        assert!(intervals["sum"]["dataPoints"][0]["asInt"].is_string());
    }
}
