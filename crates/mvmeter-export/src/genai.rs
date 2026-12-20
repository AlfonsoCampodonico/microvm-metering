//! Read model token usage from OpenTelemetry GenAI spans.
//!
//! Input is OTLP/JSON trace data (`ExportTraceServiceRequest`): one
//! document per line, as the OpenTelemetry Collector's `file` exporter
//! writes it, or one or more documents back to back. Spans that carry
//! `gen_ai.usage.input_tokens` or `gen_ai.usage.output_tokens` (or the older
//! `prompt_tokens` / `completion_tokens`) become [`TokenUsage`] records.
//!
//! Identity comes from span attributes, then the span's ancestors in the
//! same input, then resource attributes; the closest level that has one of
//! the keys wins. So a session id set once on an agent's root span, or on
//! the process resource, covers every model call under it.
//!
//! Some agent frameworks put the summed usage of a run on its parent span
//! (`invoke_agent`) as well as on each model call. A usage span with a
//! usage span below it is skipped so tokens are counted once.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use mvmeter_core::{Identity, TokenUsage};
use serde_json::Value;

/// Which attributes hold identity. Each list is tried in order.
#[derive(Debug, Clone)]
pub struct Keys {
    pub tenant: Vec<String>,
    pub session: Vec<String>,
    pub task: Vec<String>,
}

impl Default for Keys {
    fn default() -> Self {
        let v = |ks: &[&str]| ks.iter().map(|k| k.to_string()).collect();
        Keys {
            tenant: v(&["mvmeter.tenant", "tenant.id"]),
            session: v(&["mvmeter.session", "session.id", "gen_ai.conversation.id"]),
            task: v(&["mvmeter.task"]),
        }
    }
}

/// What a read saw, for a one-line summary.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Stats {
    pub spans: u64,
    /// Spans with token usage, kept.
    pub calls: u64,
    /// Usage spans skipped because a span below them has usage too.
    pub rolled_up: u64,
    /// Spans seen twice (same trace and span id).
    pub duplicates: u64,
    /// Kept calls with no session.
    pub no_session: u64,
}

struct Span {
    id: String,
    parent: Option<String>,
    end_ms: u64,
    attrs: BTreeMap<String, Value>,
    resource: usize,
}

/// Parse OTLP/JSON trace data and return one record per model call, in
/// input order. Records ending before `since_ms` are dropped.
pub fn read(input: &str, keys: &Keys, since_ms: u64) -> Result<(Vec<TokenUsage>, Stats), String> {
    let mut resources: Vec<BTreeMap<String, Value>> = vec![];
    let mut spans: Vec<Span> = vec![];
    let mut seen = BTreeSet::new();
    let mut stats = Stats::default();

    for (n, doc) in serde_json::Deserializer::from_str(input)
        .into_iter::<Value>()
        .enumerate()
    {
        let doc = doc.map_err(|e| format!("document {}: {e}", n + 1))?;
        for rs in arr(&doc, "resourceSpans") {
            resources.push(attrs(rs.get("resource").unwrap_or(&Value::Null)));
            let r = resources.len() - 1;
            let scopes = arr(rs, "scopeSpans").chain(arr(rs, "instrumentationLibrarySpans"));
            for s in scopes.flat_map(|ss| arr(ss, "spans")) {
                stats.spans += 1;
                let trace = str_field(s, "traceId");
                let id = format!("{trace}/{}", str_field(s, "spanId"));
                if !seen.insert(id.clone()) {
                    stats.duplicates += 1;
                    continue;
                }
                let parent = Some(str_field(s, "parentSpanId"))
                    .filter(|p| !p.is_empty())
                    .map(|p| format!("{trace}/{p}"));
                spans.push(Span {
                    id,
                    parent,
                    end_ms: int(s.get("endTimeUnixNano")).unwrap_or(0) / 1_000_000,
                    attrs: attrs(s),
                    resource: r,
                });
            }
        }
    }

    let by_id: HashMap<&str, usize> = spans
        .iter()
        .enumerate()
        .map(|(n, s)| (s.id.as_str(), n))
        .collect();
    let ancestors = |n: usize| {
        let mut out = vec![];
        let mut cur = spans[n].parent.as_deref();
        // Bounded in case of a cycle in bad input.
        while let Some(p) = cur.and_then(|p| by_id.get(p)) {
            if out.len() > spans.len() {
                break;
            }
            out.push(*p);
            cur = spans[*p].parent.as_deref();
        }
        out
    };
    let has_usage: Vec<bool> = spans.iter().map(|s| usage(&s.attrs).is_some()).collect();
    let mut covered = vec![false; spans.len()];
    for n in (0..spans.len()).filter(|n| has_usage[*n]) {
        for a in ancestors(n) {
            covered[a] = true;
        }
    }

    let mut out = vec![];
    for n in 0..spans.len() {
        if !has_usage[n] {
            continue;
        }
        if covered[n] {
            stats.rolled_up += 1;
            continue;
        }
        let s = &spans[n];
        if s.end_ms < since_ms {
            continue;
        }
        let chain: Vec<&BTreeMap<String, Value>> = std::iter::once(&s.attrs)
            .chain(ancestors(n).into_iter().map(|a| &spans[a].attrs))
            .chain(std::iter::once(&resources[s.resource]))
            .collect();
        let find = |ks: &[String]| {
            chain
                .iter()
                .find_map(|level| ks.iter().find_map(|k| level.get(k).and_then(text)))
        };
        let (input_tokens, output_tokens) = usage(&s.attrs).unwrap_or_default();
        let get = |k: &str| s.attrs.get(k).and_then(|v| int(Some(v))).unwrap_or(0);
        let u = TokenUsage {
            id: s.id.clone(),
            end_ms: s.end_ms,
            identity: Identity {
                tenant: find(&keys.tenant),
                session: find(&keys.session),
                task: find(&keys.task),
                labels: BTreeMap::new(),
            },
            provider: find(&["gen_ai.provider.name".into(), "gen_ai.system".into()]),
            model: ["gen_ai.response.model", "gen_ai.request.model"]
                .iter()
                .find_map(|k| s.attrs.get(*k).and_then(text)),
            input_tokens,
            output_tokens,
            cache_read_tokens: get("gen_ai.usage.cache_read.input_tokens"),
            cache_write_tokens: get("gen_ai.usage.cache_creation.input_tokens"),
        };
        stats.calls += 1;
        stats.no_session += u.identity.session.is_none() as u64;
        out.push(u);
    }
    Ok((out, stats))
}

/// Input and output tokens, if the span reports either.
fn usage(a: &BTreeMap<String, Value>) -> Option<(u64, u64)> {
    let first = |ks: &[&str]| ks.iter().find_map(|k| a.get(*k).and_then(|v| int(Some(v))));
    let i = first(&["gen_ai.usage.input_tokens", "gen_ai.usage.prompt_tokens"]);
    let o = first(&[
        "gen_ai.usage.output_tokens",
        "gen_ai.usage.completion_tokens",
    ]);
    (i.is_some() || o.is_some()).then(|| (i.unwrap_or(0), o.unwrap_or(0)))
}

fn arr<'a>(v: &'a Value, k: &str) -> impl Iterator<Item = &'a Value> {
    v.get(k).and_then(Value::as_array).into_iter().flatten()
}

fn str_field(v: &Value, k: &str) -> String {
    v.get(k).and_then(Value::as_str).unwrap_or("").to_string()
}

/// OTLP/JSON `KeyValue` list to a map of `AnyValue`s.
fn attrs(v: &Value) -> BTreeMap<String, Value> {
    arr(v, "attributes")
        .filter_map(|kv| {
            let k = kv.get("key")?.as_str()?;
            Some((k.to_string(), kv.get("value")?.clone()))
        })
        .collect()
}

/// An `AnyValue` (or a bare JSON value) as an integer. OTLP/JSON writes
/// 64-bit integers as strings.
fn int(v: Option<&Value>) -> Option<u64> {
    let v = v?;
    let v = v
        .get("intValue")
        .or_else(|| v.get("doubleValue"))
        .unwrap_or(v);
    match v {
        Value::String(s) => s.parse().ok(),
        Value::Number(n) => n.as_u64().or_else(|| n.as_f64().map(|f| f.max(0.0) as u64)),
        _ => None,
    }
}

/// An `AnyValue` as text: strings as they are, numbers printed.
fn text(v: &Value) -> Option<String> {
    let v = v
        .get("stringValue")
        .or_else(|| v.get("intValue"))
        .unwrap_or(v);
    match v {
        Value::String(s) if !s.is_empty() => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn kv(k: &str, v: Value) -> Value {
        json!({ "key": k, "value": v })
    }

    fn span(id: &str, parent: &str, attrs: Vec<Value>) -> Value {
        json!({
            "traceId": "t1", "spanId": id, "parentSpanId": parent,
            "name": id, "endTimeUnixNano": "1797778509387000000",
            "attributes": attrs
        })
    }

    fn doc(resource: Vec<Value>, spans: Vec<Value>) -> String {
        json!({ "resourceSpans": [{
            "resource": { "attributes": resource },
            "scopeSpans": [{ "spans": spans }]
        }]})
        .to_string()
    }

    fn call(id: &str, parent: &str, input: u64, output: u64) -> Value {
        span(
            id,
            parent,
            vec![
                kv("gen_ai.operation.name", json!({"stringValue": "chat"})),
                kv("gen_ai.request.model", json!({"stringValue": "big"})),
                kv("gen_ai.response.model", json!({"stringValue": "big-0613"})),
                kv(
                    "gen_ai.usage.input_tokens",
                    json!({"intValue": input.to_string()}),
                ),
                kv("gen_ai.usage.output_tokens", json!({"intValue": output})),
                kv(
                    "gen_ai.usage.cache_read.input_tokens",
                    json!({"intValue": "40"}),
                ),
            ],
        )
    }

    #[test]
    fn session_from_root_span_and_tenant_from_resource() {
        let input = doc(
            vec![
                kv("mvmeter.tenant", json!({"stringValue": "acme"})),
                kv("gen_ai.provider.name", json!({"stringValue": "acme-ai"})),
            ],
            vec![
                span(
                    "root",
                    "",
                    vec![kv("session.id", json!({"stringValue": "sess-1"}))],
                ),
                span("tool", "root", vec![]),
                call("c1", "tool", 100, 10),
                call("c2", "root", 200, 20),
            ],
        );
        let (us, st) = read(&input, &Keys::default(), 0).unwrap();
        assert_eq!(us.len(), 2);
        assert_eq!(st.spans, 4);
        let u = &us[0];
        assert_eq!(u.id, "t1/c1");
        assert_eq!(u.identity.session.as_deref(), Some("sess-1"));
        assert_eq!(u.identity.tenant.as_deref(), Some("acme"));
        assert_eq!(u.provider.as_deref(), Some("acme-ai"));
        assert_eq!(u.model.as_deref(), Some("big-0613"));
        assert_eq!(
            (u.input_tokens, u.output_tokens, u.cache_read_tokens),
            (100, 10, 40)
        );
        assert_eq!(u.end_ms, 1797778509387);
    }

    #[test]
    fn closer_session_wins_and_conversation_id_counts() {
        let input = doc(
            vec![kv("session.id", json!({"stringValue": "from-resource"}))],
            vec![{
                let mut c = call("c1", "", 1, 1);
                c["attributes"].as_array_mut().unwrap().push(kv(
                    "gen_ai.conversation.id",
                    json!({"stringValue": "conv-9"}),
                ));
                c
            }],
        );
        let (us, _) = read(&input, &Keys::default(), 0).unwrap();
        assert_eq!(us[0].identity.session.as_deref(), Some("conv-9"));
    }

    #[test]
    fn agent_span_totals_are_not_counted_twice() {
        let mut agent = call("agent", "", 300, 30);
        agent["attributes"][0] = kv(
            "gen_ai.operation.name",
            json!({"stringValue": "invoke_agent"}),
        );
        let input = doc(
            vec![],
            vec![
                agent,
                call("c1", "agent", 100, 10),
                call("c2", "agent", 200, 20),
            ],
        );
        let (us, st) = read(&input, &Keys::default(), 0).unwrap();
        assert_eq!(us.iter().map(|u| u.input_tokens).sum::<u64>(), 300);
        assert_eq!(st.rolled_up, 1);
        assert_eq!(st.no_session, 2);
    }

    #[test]
    fn json_lines_duplicates_and_legacy_names() {
        let legacy = span(
            "old",
            "",
            vec![
                kv("gen_ai.system", json!({"stringValue": "acme-ai"})),
                kv("gen_ai.usage.prompt_tokens", json!({"intValue": 7})),
                kv("gen_ai.usage.completion_tokens", json!({"intValue": 3})),
            ],
        );
        let line = doc(vec![], vec![legacy]);
        let input = format!("{line}\n{line}\n");
        let (us, st) = read(&input, &Keys::default(), 0).unwrap();
        assert_eq!(us.len(), 1);
        assert_eq!(st.duplicates, 1);
        assert_eq!((us[0].input_tokens, us[0].output_tokens), (7, 3));
        assert_eq!(us[0].provider.as_deref(), Some("acme-ai"));
    }

    #[test]
    fn since_drops_older_calls_and_bad_json_errors() {
        let input = doc(vec![], vec![call("c1", "", 1, 1)]);
        assert!(read(&input, &Keys::default(), u64::MAX)
            .unwrap()
            .0
            .is_empty());
        assert!(read("{not json", &Keys::default(), 0).is_err());
    }
}
