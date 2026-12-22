//! The published schema must list every flag the agent can set and every
//! field it can write, so other producers and consumers can rely on it.

use std::collections::BTreeSet;
use std::path::Path;

use mvmeter_core::{Identity, IdleStretches, Resources, SandboxState, UsageInterval};
use serde_json::Value;

fn root() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
}

fn schema() -> Value {
    let text = std::fs::read_to_string(root().join("spec/usage-interval.schema.json")).unwrap();
    serde_json::from_str(&text).unwrap()
}

fn keys(v: &Value) -> BTreeSet<String> {
    v.as_object().unwrap().keys().cloned().collect()
}

/// String literals the agent's sources hand to `flags.push(..)` or
/// `gap_interval(.., "flag")`.
fn agent_flags() -> BTreeSet<String> {
    let src = root().join("crates/mvmeter-agent/src");
    let mut out = BTreeSet::new();
    for entry in std::fs::read_dir(src).unwrap() {
        let text = std::fs::read_to_string(entry.unwrap().path()).unwrap();
        for line in text.lines() {
            let line = line.trim();
            if line.starts_with("//") || line.starts_with("assert") {
                continue;
            }
            let start = if let Some(i) = line.find("flags.push(\"") {
                i + "flags.push(\"".len()
            } else if line.contains("gap_interval(") {
                match line.rfind(", \"") {
                    Some(i) => i + 3,
                    None => continue,
                }
            } else {
                continue;
            };
            let rest = &line[start..];
            out.insert(rest[..rest.find('"').unwrap()].to_string());
        }
    }
    out
}

#[test]
fn schema_lists_every_agent_flag() {
    let s = schema();
    let listed: BTreeSet<String> = s["properties"]["flags"]["items"]["enum"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_string())
        .collect();
    let used = agent_flags();
    assert!(used.len() >= 8, "flag scan found too little: {used:?}");
    let missing: Vec<_> = used.difference(&listed).collect();
    assert!(
        missing.is_empty(),
        "flags missing from the schema: {missing:?}"
    );
}

#[test]
fn schema_lists_every_interval_field() {
    let s = schema();
    let mut i = UsageInterval {
        interval_id: "i".into(),
        sandbox_id: "s".into(),
        node: "n".into(),
        runtime: "firecracker".into(),
        state: SandboxState::Running,
        start_ms: 1,
        end_ms: 2,
        identity: Identity {
            tenant: Some("t".into()),
            session: Some("s".into()),
            task: Some("k".into()),
            labels: [("a".to_string(), "b".to_string())].into(),
        },
        // Every optional field set, so none is skipped on serialization.
        resources: serde_json::from_value(
            schema()["properties"]["resources"]["properties"]
                .as_object()
                .unwrap()
                .keys()
                .filter(|k| *k != "idle")
                .map(|k| (k.clone(), Value::from(1)))
                .collect::<serde_json::Map<_, _>>()
                .into(),
        )
        .unwrap(),
        flags: vec!["partial_start".into()],
        run_start_ms: Some(1),
    };
    i.resources.idle = Some(IdleStretches {
        starts_idle: true,
        ends_idle: true,
        ..IdleStretches::default()
    });
    let v = serde_json::to_value(&i).unwrap();
    let p = &s["properties"];
    assert_eq!(keys(&v), keys(p), "interval fields");
    assert_eq!(keys(&v["identity"]), keys(&p["identity"]["properties"]));
    assert_eq!(keys(&v["resources"]), keys(&p["resources"]["properties"]));
    assert_eq!(
        keys(&v["resources"]["idle"]),
        keys(&p["resources"]["properties"]["idle"]["properties"])
    );
    // Resources rejects nothing, so also check the other way round.
    let all: Resources = serde_json::from_value(v["resources"].clone()).unwrap();
    assert_eq!(serde_json::to_value(&all).unwrap(), v["resources"]);
}
