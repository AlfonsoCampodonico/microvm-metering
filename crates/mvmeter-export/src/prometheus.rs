//! Prometheus text exposition format (version 0.0.4).

use std::fmt::Write;

use crate::{otlp::METRICS, Snapshot};

/// Render a snapshot as Prometheus text. Cost series carry `currency` and
/// `component` labels; everything else carries only the grouping labels.
pub fn render(s: &Snapshot) -> String {
    let mut out = String::new();
    for m in METRICS {
        let name = format!("mvmeter_{}", m.prom_name);
        let _ = writeln!(out, "# HELP {name} {}", m.help);
        let _ = writeln!(out, "# TYPE {name} counter");
        for (key, p) in &s.points {
            for (extra, v) in (m.values)(p) {
                let mut labels: Vec<(&str, &str)> = s
                    .label_names
                    .iter()
                    .map(String::as_str)
                    .zip(key.iter().map(String::as_str))
                    .collect();
                if m.is_cost {
                    labels.push(("currency", &s.currency));
                }
                if let Some((k, val)) = extra {
                    labels.push((k, val));
                }
                let _ = writeln!(out, "{name}{} {}", fmt_labels(&labels), fmt_value(v));
            }
        }
    }
    let name = "mvmeter_ledger_last_interval_end_timestamp_seconds";
    let _ = writeln!(
        out,
        "# HELP {name} End time of the newest interval in the ledger."
    );
    let _ = writeln!(out, "# TYPE {name} gauge");
    let _ = writeln!(out, "{name} {}", fmt_value(s.last_end_ms as f64 / 1000.0));
    out
}

fn fmt_labels(labels: &[(&str, &str)]) -> String {
    if labels.is_empty() {
        return String::new();
    }
    let body: Vec<String> = labels
        .iter()
        .map(|(k, v)| format!("{k}=\"{}\"", escape(v)))
        .collect();
    format!("{{{}}}", body.join(","))
}

fn escape(v: &str) -> String {
    v.replace('\\', r"\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
}

fn fmt_value(v: f64) -> String {
    if v.is_finite() && v.fract() == 0.0 && v.abs() < 1e15 {
        format!("{}", v as i64)
    } else {
        format!("{v}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{aggregate, aggregate::tests::sample, Dimension};

    #[test]
    fn renders_counters_with_labels() {
        let (is, cs) = sample();
        let s = aggregate(&is, &cs, &[Dimension::Tenant, Dimension::State], "USD");
        let text = render(&s);
        assert!(text.contains("# TYPE mvmeter_cost_total counter"));
        assert!(text.contains(
            r#"mvmeter_cost_total{tenant="acme",state="running",currency="USD",component="compute"} 20"#
        ));
        assert!(text.contains(r#"mvmeter_intervals_total{tenant="",state="running"} 1"#));
        assert!(text.contains("mvmeter_ledger_last_interval_end_timestamp_seconds 21"));
    }

    #[test]
    fn snapshot_storage_is_a_cost_component_and_a_usage_counter() {
        let (mut is, _) = sample();
        is[0].resources.snapshot_bytes = 2_000_000_000;
        let card = mvmeter_core::RateCard {
            snapshot_gb_month: Some(30.0 * 86_400.0), // $1 per GB-second
            ..Default::default()
        };
        let m = mvmeter_core::PriceModel::from(card);
        let cs = m.price_all(&is);
        let s = aggregate(&is, &cs, &[Dimension::Sandbox], "USD");
        let text = render(&s);
        let secs = is[0].duration_secs();
        let want = format!(
            r#"mvmeter_cost_total{{sandbox="{}",currency="USD",component="snapshot"}} {}"#,
            is[0].sandbox_id,
            fmt_value(2.0 * secs)
        );
        assert!(text.contains(&want), "{text}");
        assert!(text.contains(&format!(
            r#"mvmeter_snapshot_gb_seconds_total{{sandbox="{}"}} {}"#,
            is[0].sandbox_id,
            fmt_value(2.0 * secs)
        )));
    }

    #[test]
    fn escapes_label_values() {
        assert_eq!(escape("a\"b\\c\nd"), r#"a\"b\\c\nd"#);
    }
}
