//! Usage intervals as CloudEvents 1.0, in JSON structured mode.
//!
//! One event per priced interval, for billing and metering systems that take
//! raw usage events rather than metrics (OpenMeter, or anything that reads
//! CloudEvents). The event `id` is the interval's `interval_id` and the
//! `source` names the node, so a receiver that deduplicates on
//! `(source, id)` can be sent the same interval again safely.
//!
//! The schema is documented in `docs/cloudevents.md`; keep the two in step.

use mvmeter_core::{CostRecord, TokenCost, TokenUsage, UsageInterval};
use serde_json::{json, Map, Value};

/// CloudEvents `type` of a usage interval event. The trailing version
/// changes only on a breaking change to `data`; new fields are additive.
pub const EVENT_TYPE: &str = "mvmeter.sandbox.usage.v1";

/// CloudEvents `type` of a model call's token usage.
pub const TOKEN_EVENT_TYPE: &str = "mvmeter.model.usage.v1";

/// `Content-Type` for one structured event.
pub const CONTENT_TYPE: &str = "application/cloudevents+json";

/// `Content-Type` for a JSON array of structured events.
pub const BATCH_CONTENT_TYPE: &str = "application/cloudevents-batch+json";

/// How to address the events.
pub struct Options<'a> {
    /// Prefix of the `source` attribute; the node name is appended, so
    /// `mvmeter` becomes `mvmeter/node-a`.
    pub source: &'a str,
    /// Currency of the cost figures, from the price model.
    pub currency: &'a str,
    /// Picks the `subject` (the billable entity, e.g. a tenant) for an
    /// interval. `None` falls back to [`UNATTRIBUTED`].
    pub subject: &'a dyn Fn(&UsageInterval) -> Option<String>,
}

/// `subject` of an interval that carries no value for the chosen field.
/// Receivers such as OpenMeter require a subject on every event.
pub const UNATTRIBUTED: &str = "unattributed";

/// Build one CloudEvent for a priced interval.
pub fn event(i: &UsageInterval, c: &CostRecord, opts: &Options) -> Value {
    let subject = (opts.subject)(i)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| UNATTRIBUTED.to_string());
    json!({
        "specversion": "1.0",
        "type": EVENT_TYPE,
        "source": format!("{}/{}", opts.source.trim_end_matches('/'), uri_segment(&i.node)),
        "id": i.interval_id,
        "subject": subject,
        "time": rfc3339(i.end_ms),
        "datacontenttype": "application/json",
        "data": data(i, c, opts.currency),
    })
}

/// Events for a batch; `intervals` and `costs` line up as returned by
/// `PriceModel::price_all`.
pub fn events(intervals: &[UsageInterval], costs: &[CostRecord], opts: &Options) -> Vec<Value> {
    intervals
        .iter()
        .zip(costs)
        .map(|(i, c)| event(i, c, opts))
        .collect()
}

/// Build one CloudEvent for a priced model call (see
/// `mvmeter_export::genai`). The `source` is `<source>/tokens` and the `id`
/// is `<trace_id>/<span_id>`, so a receiver that deduplicates on
/// `(source, id)` counts each call once.
pub fn token_event(
    u: &TokenUsage,
    c: &TokenCost,
    source: &str,
    currency: &str,
    subject: Option<String>,
) -> Value {
    let subject = subject
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| UNATTRIBUTED.to_string());
    json!({
        "specversion": "1.0",
        "type": TOKEN_EVENT_TYPE,
        "source": format!("{}/tokens", source.trim_end_matches('/')),
        "id": u.id,
        "subject": subject,
        "time": rfc3339(u.end_ms),
        "datacontenttype": "application/json",
        "data": {
            "identity": u.identity,
            "provider": u.provider,
            "model": u.model,
            "end": rfc3339(u.end_ms),
            "tokens": {
                "input": u.input_tokens,
                "uncached_input": u.uncached_input_tokens(),
                "cache_read": u.cache_read_tokens,
                "cache_write": u.cache_write_tokens,
                "output": u.output_tokens,
            },
            "cost": {
                "currency": currency,
                "priced": c.priced,
                "input": c.input,
                "cache_read": c.cache_read,
                "cache_write": c.cache_write,
                "output": c.output,
                "total": c.total(),
            },
        },
    })
}

/// The `data` payload: the interval as stored (same field names as
/// `spec/usage-interval.schema.json`), plus RFC 3339 `start`/`end`, derived
/// `usage` quantities and the priced `cost`.
fn data(i: &UsageInterval, c: &CostRecord, currency: &str) -> Value {
    let mut d = match serde_json::to_value(i) {
        Ok(Value::Object(m)) => m,
        _ => Map::new(),
    };
    d.insert("start".into(), rfc3339(i.start_ms).into());
    d.insert("end".into(), rfc3339(i.end_ms).into());

    let secs = i.duration_secs();
    let r = &i.resources;
    let running = i.state == mvmeter_core::SandboxState::Running;
    let cpu_alloc = if running {
        r.vcpu_alloc as f64 * secs
    } else {
        0.0
    };
    // The memory of a snapshotted sandbox is on disk, not allocated.
    let mem_alloc = if i.state == mvmeter_core::SandboxState::Snapshotted {
        0.0
    } else {
        r.mem_alloc_bytes as f64 / GIB * secs
    };
    let cpu_used = r.cpu_usage_usec as f64 / 1e6;
    d.insert(
        "usage".into(),
        json!({
            "duration_seconds": secs,
            "cpu_allocated_seconds": cpu_alloc,
            "cpu_used_seconds": cpu_used,
            "cpu_idle_seconds": (cpu_alloc - cpu_used).max(0.0),
            "memory_allocated_gib_seconds": mem_alloc,
            "net_egress_bytes": r.net_tx_bytes,
            "active_ratio": i.active_ratio(),
        }),
    );
    d.insert(
        "cost".into(),
        json!({
            "currency": currency,
            "compute": c.compute,
            "memory": c.memory,
            "storage": c.storage,
            "egress": c.egress,
            "overhead": c.overhead,
            "snapshot": c.snapshot,
            "idle_compute": c.idle_compute,
            "total": c.total(),
        }),
    );
    Value::Object(d)
}

const GIB: f64 = 1024.0 * 1024.0 * 1024.0;

/// Percent-encode anything outside RFC 3986 unreserved characters, so a
/// node name is always a valid URI path segment.
fn uri_segment(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// Unix epoch milliseconds as an RFC 3339 UTC timestamp with milliseconds.
pub fn rfc3339(ms: u64) -> String {
    let secs = ms / 1000;
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let (y, m, d) = civil_from_days(days);
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}.{:03}Z",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60,
        ms % 1000
    )
}

/// Days since 1970-01-01 to a proleptic Gregorian (year, month, day).
/// Howard Hinnant's `civil_from_days`.
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let y = yoe + era * 400 + i64::from(m <= 2);
    (y, m, d)
}

#[cfg(test)]
mod tests {
    use super::*;
    use mvmeter_core::{Identity, PriceModel, Resources, SandboxState};

    fn interval(tenant: Option<&str>) -> UsageInterval {
        UsageInterval {
            interval_id: "vm-1-1734700000000-0".into(),
            sandbox_id: "vm-1".into(),
            node: "node a/1".into(),
            runtime: "firecracker".into(),
            state: SandboxState::Running,
            start_ms: 1_734_700_000_000,
            end_ms: 1_734_700_010_500,
            identity: Identity {
                tenant: tenant.map(Into::into),
                session: Some("s-1".into()),
                ..Default::default()
            },
            resources: Resources {
                vcpu_alloc: 2,
                cpu_usage_usec: 5_250_000,
                mem_alloc_bytes: 1 << 30,
                net_tx_bytes: 42,
                ..Default::default()
            },
            flags: vec![],
            run_start_ms: None,
        }
    }

    fn tenant(i: &UsageInterval) -> Option<String> {
        i.identity.tenant.clone()
    }

    #[test]
    fn formats_rfc3339() {
        assert_eq!(rfc3339(0), "1970-01-01T00:00:00.000Z");
        assert_eq!(rfc3339(951_782_400_123), "2000-02-29T00:00:00.123Z");
        assert_eq!(rfc3339(1_734_700_010_500), "2024-12-20T13:06:50.500Z");
        assert_eq!(rfc3339(4_107_542_399_999), "2100-02-28T23:59:59.999Z");
    }

    #[test]
    fn builds_a_structured_event() {
        let i = interval(Some("acme"));
        let model = PriceModel::default();
        let c = model.price(&i, true);
        let opts = Options {
            source: "mvmeter/",
            currency: "USD",
            subject: &tenant,
        };
        let e = event(&i, &c, &opts);
        assert_eq!(e["specversion"], "1.0");
        assert_eq!(e["type"], EVENT_TYPE);
        assert_eq!(e["id"], "vm-1-1734700000000-0");
        assert_eq!(e["source"], "mvmeter/node%20a%2F1");
        assert_eq!(e["subject"], "acme");
        assert_eq!(e["time"], "2024-12-20T13:06:50.500Z");
        let d = &e["data"];
        assert_eq!(d["start"], "2024-12-20T13:06:40.000Z");
        assert_eq!(d["state"], "running");
        assert_eq!(d["identity"]["session"], "s-1");
        assert_eq!(d["resources"]["vcpu_alloc"], 2);
        assert_eq!(d["usage"]["duration_seconds"], 10.5);
        assert_eq!(d["usage"]["cpu_allocated_seconds"], 21.0);
        assert_eq!(d["usage"]["cpu_used_seconds"], 5.25);
        assert_eq!(d["usage"]["cpu_idle_seconds"], 15.75);
        assert_eq!(d["usage"]["memory_allocated_gib_seconds"], 10.5);
        assert_eq!(d["usage"]["net_egress_bytes"], 42);
        assert_eq!(d["cost"]["currency"], "USD");
        assert!((d["cost"]["total"].as_f64().unwrap() - c.total()).abs() < 1e-12);
    }

    #[test]
    fn snapshotted_sandboxes_allocate_no_memory() {
        let mut i = interval(None);
        i.state = SandboxState::Snapshotted;
        let c = PriceModel::default().price(&i, true);
        let d = data(&i, &c, "USD");
        assert_eq!(d["usage"]["memory_allocated_gib_seconds"], 0.0);
        assert_eq!(d["usage"]["cpu_allocated_seconds"], 0.0);
    }

    #[test]
    fn falls_back_to_unattributed_subject() {
        let i = interval(None);
        let c = PriceModel::default().price(&i, true);
        let opts = Options {
            source: "mvmeter",
            currency: "USD",
            subject: &tenant,
        };
        assert_eq!(event(&i, &c, &opts)["subject"], UNATTRIBUTED);
    }

    #[test]
    fn token_event_shape() {
        let u = TokenUsage {
            id: "abc/def".into(),
            end_ms: 1_000,
            model: Some("big".into()),
            input_tokens: 10,
            cache_read_tokens: 4,
            output_tokens: 2,
            ..Default::default()
        };
        let c = TokenCost {
            input: 0.5,
            output: 0.25,
            priced: true,
            ..Default::default()
        };
        let e = token_event(&u, &c, "mvmeter/", "USD", None);
        assert_eq!(e["type"], TOKEN_EVENT_TYPE);
        assert_eq!(e["source"], "mvmeter/tokens");
        assert_eq!(e["id"], "abc/def");
        assert_eq!(e["subject"], UNATTRIBUTED);
        assert_eq!(e["data"]["tokens"]["uncached_input"], 6);
        assert_eq!(e["data"]["cost"]["total"], 0.75);
    }
}
