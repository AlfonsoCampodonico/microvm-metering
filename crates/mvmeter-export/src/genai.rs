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

use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    fs::File,
    io::{self, Read, Seek, SeekFrom},
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};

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

/// One span, parsed. Opaque: build with [`parse`], use with [`resolve`].
#[derive(Debug, Clone)]
pub struct Span {
    trace: String,
    id: String,
    parent: Option<String>,
    end_ms: u64,
    attrs: BTreeMap<String, Value>,
    resource: Arc<BTreeMap<String, Value>>,
}

impl Span {
    /// The trace this span belongs to (hex trace id).
    pub fn trace(&self) -> &str {
        &self.trace
    }

    /// `<trace_id>/<span_id>`.
    pub fn id(&self) -> &str {
        &self.id
    }

    /// A root span has no parent.
    pub fn is_root(&self) -> bool {
        self.parent.is_none()
    }

    /// Whether the span reports token usage.
    pub fn has_usage(&self) -> bool {
        usage(&self.attrs).is_some()
    }
}

/// Parse OTLP/JSON trace data into spans, in input order.
pub fn parse(input: &str) -> Result<Vec<Span>, String> {
    let mut spans = vec![];
    for (n, doc) in serde_json::Deserializer::from_str(input)
        .into_iter::<Value>()
        .enumerate()
    {
        let doc = doc.map_err(|e| format!("document {}: {e}", n + 1))?;
        for rs in arr(&doc, "resourceSpans") {
            let resource = Arc::new(attrs(rs.get("resource").unwrap_or(&Value::Null)));
            let scopes = arr(rs, "scopeSpans").chain(arr(rs, "instrumentationLibrarySpans"));
            for s in scopes.flat_map(|ss| arr(ss, "spans")) {
                let trace = str_field(s, "traceId");
                let id = format!("{trace}/{}", str_field(s, "spanId"));
                let parent = Some(str_field(s, "parentSpanId"))
                    .filter(|p| !p.is_empty())
                    .map(|p| format!("{trace}/{p}"));
                spans.push(Span {
                    trace,
                    id,
                    parent,
                    end_ms: int(s.get("endTimeUnixNano")).unwrap_or(0) / 1_000_000,
                    attrs: attrs(s),
                    resource: resource.clone(),
                });
            }
        }
    }
    Ok(spans)
}

/// Parse OTLP/JSON trace data and return one record per model call, in
/// input order. Records ending before `since_ms` are dropped.
pub fn read(input: &str, keys: &Keys, since_ms: u64) -> Result<(Vec<TokenUsage>, Stats), String> {
    Ok(resolve(&parse(input)?, keys, since_ms))
}

/// Turn spans into model calls: drop duplicates and parent totals, and
/// find each call's identity. The spans of a trace should all be here, or
/// identity set on spans that are missing is not found.
pub fn resolve(input: &[Span], keys: &Keys, since_ms: u64) -> (Vec<TokenUsage>, Stats) {
    let mut seen = BTreeSet::new();
    let mut stats = Stats {
        spans: input.len() as u64,
        ..Default::default()
    };
    let spans: Vec<&Span> = input
        .iter()
        .filter(|s| {
            let fresh = seen.insert(s.id.as_str());
            stats.duplicates += !fresh as u64;
            fresh
        })
        .collect();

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
    let has_usage: Vec<bool> = spans.iter().map(|s| s.has_usage()).collect();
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
        let s = spans[n];
        if s.end_ms < since_ms {
            continue;
        }
        let chain: Vec<&BTreeMap<String, Value>> = std::iter::once(&s.attrs)
            .chain(ancestors(n).into_iter().map(|a| &spans[a].attrs))
            .chain(std::iter::once(s.resource.as_ref()))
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
    (out, stats)
}

/// Fill in the tenant and task a model call lacks from the sandbox
/// intervals of its session.
pub fn join_identity(usage: &mut [TokenUsage], sessions: &SessionIndex) {
    for u in usage {
        sessions.fill(&mut u.identity);
    }
}

/// Session id to the tenant and task its sandboxes carry (first seen wins).
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct SessionIndex(HashMap<String, (Option<String>, Option<String>)>);

impl SessionIndex {
    pub fn add(&mut self, intervals: &[mvmeter_core::UsageInterval]) {
        for i in intervals {
            if let Some(s) = &i.identity.session {
                self.0
                    .entry(s.clone())
                    .or_insert_with(|| (i.identity.tenant.clone(), i.identity.task.clone()));
            }
        }
    }

    pub fn fill(&self, id: &mut Identity) {
        let Some((tenant, task)) = id.session.as_deref().and_then(|s| self.0.get(s)) else {
            return;
        };
        if id.tenant.is_none() {
            id.tenant = tenant.clone();
        }
        if id.task.is_none() {
            id.task = task.clone();
        }
    }
}

/// A trace being collected by a [`Follower`].
struct Trace {
    spans: Vec<Span>,
    ids: BTreeSet<String>,
    root_seen: bool,
    last_seen: Instant,
    /// Model calls already handed out.
    counted: BTreeSet<String>,
}

/// Follows growing span files (JSON lines, one OTLP request per line, as
/// the Collector's `file` exporter writes them) for a long-running server.
///
/// Identity often sits on the root span, which ends (and is written) after
/// the model calls under it. So the calls of a trace are held back until its
/// root span arrives, or until the trace has been quiet for `idle`. Spans
/// that arrive later still count, resolved against what is kept of the
/// trace; a trace is forgotten after `retain` of quiet.
pub struct Follower {
    files: Vec<FileTail>,
    keys: Keys,
    idle: Duration,
    retain: Duration,
    traces: HashMap<String, Trace>,
}

struct FileTail {
    path: PathBuf,
    offset: u64,
    id: Option<(u64, u64)>,
}

impl Follower {
    pub fn new(paths: &[PathBuf], keys: Keys, idle: Duration) -> Self {
        Follower {
            files: paths
                .iter()
                .map(|p| FileTail {
                    path: p.clone(),
                    offset: 0,
                    id: None,
                })
                .collect(),
            keys,
            idle,
            retain: Duration::from_secs(3600).max(idle * 2),
            traces: HashMap::new(),
        }
    }

    /// Read what was appended since the last poll and return the model calls
    /// that are now ready. A missing file counts as empty. A file that
    /// shrank or was replaced is read again from the top. A line that is not
    /// valid trace JSON, or a file that can't be read, is reported and
    /// skipped; the rest still counts.
    pub fn poll(&mut self, now: Instant) -> Vec<TokenUsage> {
        let mut new = vec![];
        for f in &mut self.files {
            let path = f.path.clone();
            let mut bad = 0;
            let r = f.read_new(|line| {
                let spans = std::str::from_utf8(line)
                    .map_err(|e| e.to_string())
                    .and_then(parse);
                match spans {
                    Ok(s) => new.extend(s),
                    Err(e) => {
                        bad += 1;
                        if bad == 1 {
                            eprintln!("mvmeter: {}: skipping a line: {e}", path.display());
                        }
                    }
                }
            });
            if bad > 1 {
                eprintln!("mvmeter: {}: skipped {bad} bad lines", path.display());
            }
            if let Err(e) = r {
                eprintln!("mvmeter: reading {}: {e}", path.display());
            }
        }
        self.push(new, now)
    }

    /// Add parsed spans and return the model calls that are now ready.
    pub fn push(&mut self, spans: Vec<Span>, now: Instant) -> Vec<TokenUsage> {
        for s in spans {
            let t = self.traces.entry(s.trace.clone()).or_insert_with(|| Trace {
                spans: vec![],
                ids: BTreeSet::new(),
                root_seen: false,
                last_seen: now,
                counted: BTreeSet::new(),
            });
            if !t.ids.insert(s.id.clone()) {
                continue;
            }
            t.root_seen |= s.is_root();
            t.last_seen = now;
            t.spans.push(s);
        }
        let mut out = vec![];
        let (idle, retain) = (self.idle, self.retain);
        self.traces.retain(|_, t| {
            let quiet = now.saturating_duration_since(t.last_seen);
            if t.root_seen || quiet >= idle {
                let pending = t
                    .spans
                    .iter()
                    .any(|s| s.has_usage() && !t.counted.contains(&s.id));
                if pending {
                    let (calls, _) = resolve(&t.spans, &self.keys, 0);
                    for c in calls {
                        if t.counted.insert(c.id.clone()) {
                            out.push(c);
                        }
                    }
                    // A parent total skipped now must stay skipped later.
                    for s in &t.spans {
                        if s.has_usage() {
                            t.counted.insert(s.id.clone());
                        }
                    }
                }
            }
            quiet < retain
        });
        out
    }

    /// Traces held in memory, for diagnostics.
    pub fn traces(&self) -> usize {
        self.traces.len()
    }
}

impl FileTail {
    fn read_new(&mut self, mut line: impl FnMut(&[u8])) -> io::Result<()> {
        let mut f = match File::open(&self.path) {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e),
        };
        let meta = f.metadata()?;
        let id = file_id(&meta);
        if meta.len() < self.offset || (self.id.is_some() && id != self.id) {
            self.offset = 0;
        }
        self.id = id;
        f.seek(SeekFrom::Start(self.offset))?;
        let mut buf = Vec::new();
        f.read_to_end(&mut buf)?;
        // Only whole lines: the writer may be mid-line.
        let Some(end) = buf.iter().rposition(|b| *b == b'\n') else {
            return Ok(());
        };
        self.offset += end as u64 + 1;
        buf[..end].split(|b| *b == b'\n').for_each(&mut line);
        Ok(())
    }
}

#[cfg(unix)]
fn file_id(m: &std::fs::Metadata) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    Some((m.dev(), m.ino()))
}

#[cfg(not(unix))]
fn file_id(_: &std::fs::Metadata) -> Option<(u64, u64)> {
    None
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

    #[test]
    fn follower_holds_calls_until_the_root_span_brings_the_session() {
        let mut f = Follower::new(&[], Keys::default(), Duration::from_secs(60));
        let t0 = Instant::now();
        let calls = parse(&doc(vec![], vec![call("c1", "root", 100, 10)])).unwrap();
        assert!(f.push(calls, t0).is_empty());
        let root = span(
            "root",
            "",
            vec![kv("session.id", json!({"stringValue": "s1"}))],
        );
        let out = f.push(parse(&doc(vec![], vec![root])).unwrap(), t0);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].identity.session.as_deref(), Some("s1"));
        // A late call in the same trace counts once, with the session.
        let late = parse(&doc(vec![], vec![call("c2", "root", 5, 5)])).unwrap();
        let out = f.push(late.clone(), t0);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].identity.session.as_deref(), Some("s1"));
        assert!(f.push(late, t0).is_empty());
    }

    #[test]
    fn follower_releases_rootless_traces_when_quiet() {
        let mut f = Follower::new(&[], Keys::default(), Duration::from_secs(60));
        let t0 = Instant::now();
        let calls = parse(&doc(vec![], vec![call("c1", "gone", 100, 10)])).unwrap();
        assert!(f.push(calls, t0).is_empty());
        assert_eq!(f.push(vec![], t0 + Duration::from_secs(61)).len(), 1);
        assert_eq!(f.traces(), 1);
        assert!(f.push(vec![], t0 + Duration::from_secs(7200)).is_empty());
        assert_eq!(f.traces(), 0);
    }

    #[test]
    fn follower_tails_a_file_line_by_line() {
        use std::io::Write;
        let dir = std::env::temp_dir().join(format!("mvmeter-genai-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("spans.jsonl");
        let _ = std::fs::remove_file(&path);
        let mut f = Follower::new(
            std::slice::from_ref(&path),
            Keys::default(),
            Duration::from_secs(60),
        );
        let t0 = Instant::now();
        assert!(f.poll(t0).is_empty()); // missing file
        let line = doc(vec![], vec![call("c1", "", 1, 1)]);
        let mut w = std::fs::File::create(&path).unwrap();
        // Half a line is left for the next poll.
        let (a, b) = line.split_at(20);
        w.write_all(a.as_bytes()).unwrap();
        assert!(f.poll(t0).is_empty());
        writeln!(w, "{b}").unwrap();
        assert_eq!(f.poll(t0).len(), 1);
        assert!(f.poll(t0).is_empty());

        // One bad line costs only itself.
        let next = doc(vec![], vec![call("c2", "", 1, 1)]);
        w.write_all(format!("{{oops\n\u{fffd}\n{next}\n").as_bytes())
            .unwrap();
        w.flush().unwrap();
        assert_eq!(f.poll(t0).len(), 1);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
