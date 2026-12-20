//! Prometheus text exposition format (version 0.0.4).

use std::fmt::Write;

use std::collections::BTreeMap;

use crate::{
    otlp::{token_label_names, MetricDef, METRICS, TOKEN_METRICS},
    Snapshot,
};

/// Render a snapshot as Prometheus text. Cost series carry `currency` and
/// `component` labels; everything else carries only the grouping labels.
pub fn render(s: &Snapshot) -> String {
    let mut out = String::new();
    family(&mut out, METRICS, &s.label_names, &s.points, &s.currency);
    if !s.tokens.is_empty() {
        let names = token_label_names(s);
        family(&mut out, TOKEN_METRICS, &names, &s.tokens, &s.currency);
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

fn family<P>(
    out: &mut String,
    defs: &[MetricDef<P>],
    names: &[String],
    points: &BTreeMap<Vec<String>, P>,
    currency: &str,
) {
    for m in defs {
        let name = format!("mvmeter_{}", m.prom_name);
        let _ = writeln!(out, "# HELP {name} {}", m.help);
        let _ = writeln!(out, "# TYPE {name} counter");
        for (key, p) in points {
            for (extra, v) in (m.values)(p) {
                let mut labels: Vec<(&str, &str)> = names
                    .iter()
                    .map(String::as_str)
                    .zip(key.iter().map(String::as_str))
                    .collect();
                if m.is_cost {
                    labels.push(("currency", currency));
                }
                if let Some((k, val)) = extra {
                    labels.push((k, val));
                }
                let _ = writeln!(out, "{name}{} {}", fmt_labels(&labels), fmt_value(v));
            }
        }
    }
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
    fn token_series_carry_model_and_type() {
        let (is, cs) = sample();
        let mut s = aggregate(&is, &cs, &[Dimension::Tenant, Dimension::Node], "USD");
        let u = mvmeter_core::TokenUsage {
            id: "t/1".into(),
            identity: mvmeter_core::Identity {
                tenant: Some("acme".into()),
                ..Default::default()
            },
            model: Some("big".into()),
            input_tokens: 1_000_000,
            cache_read_tokens: 400_000,
            output_tokens: 10,
            ..Default::default()
        };
        let p = mvmeter_core::TokenPrice {
            model: "*".into(),
            provider: None,
            input_per_mtok: 2.0,
            output_per_mtok: 0.0,
            cache_read_per_mtok: Some(1.0),
            cache_write_per_mtok: None,
        };
        s.add_tokens(
            std::slice::from_ref(&u),
            &[p.price(&u)],
            &[Dimension::Tenant, Dimension::Node],
        );
        let text = render(&s);
        assert!(text.contains(
            r#"mvmeter_token_cost_total{tenant="acme",node="",model="big",currency="USD",type="input"} 1.2"#
        ), "{text}");
        assert!(text.contains(
            r#"mvmeter_tokens_total{tenant="acme",node="",model="big",type="cache_read"} 400000"#
        ));
        assert!(text.contains(r#"mvmeter_model_calls_total{tenant="acme",node="",model="big"} 1"#));
        // No token families without token data.
        let plain = render(&aggregate(&is, &cs, &[Dimension::Tenant], "USD"));
        assert!(!plain.contains("mvmeter_tokens_total"));
    }

    #[test]
    fn escapes_label_values() {
        assert_eq!(escape("a\"b\\c\nd"), r#"a\"b\\c\nd"#);
    }
}
