//! Kubernetes pods: which ones to meter, who they belong to, and what they
//! were given.
//!
//! Only the fields the agent needs are parsed. Everything here is pure, so
//! it is tested without a cluster; [`crate::kube`] fetches the pods and
//! [`crate::kata`] joins them with their cgroups.

use std::collections::BTreeMap;

use mvmeter_core::Identity;
use serde::Deserialize;

use crate::adapter::SandboxMeta;

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Pod {
    #[serde(default)]
    pub metadata: ObjectMeta,
    #[serde(default)]
    pub spec: PodSpec,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ObjectMeta {
    #[serde(default)]
    pub uid: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub namespace: String,
    #[serde(default)]
    pub labels: BTreeMap<String, String>,
    #[serde(default)]
    pub annotations: BTreeMap<String, String>,
    #[serde(default)]
    pub resource_version: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PodSpec {
    #[serde(default)]
    pub node_name: Option<String>,
    #[serde(default)]
    pub runtime_class_name: Option<String>,
    /// Filled in by the RuntimeClass admission controller from the
    /// RuntimeClass's `overhead.podFixed`.
    #[serde(default)]
    pub overhead: BTreeMap<String, String>,
    #[serde(default)]
    pub containers: Vec<Container>,
    #[serde(default)]
    pub init_containers: Vec<Container>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Container {
    #[serde(default)]
    pub resources: ResourceRequirements,
    /// `Always` on an init container makes it a sidecar.
    #[serde(default)]
    pub restart_policy: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct ResourceRequirements {
    #[serde(default)]
    pub requests: BTreeMap<String, String>,
    #[serde(default)]
    pub limits: BTreeMap<String, String>,
}

/// Parse a Kubernetes quantity (`250m`, `1.5`, `512Mi`, `2G`, `1e3`) into
/// base units (cores or bytes).
pub fn parse_quantity(q: &str) -> Option<f64> {
    let q = q.trim();
    let split = q
        .find(|c: char| c.is_ascii_alphabetic() && c != 'e' && c != 'E')
        .unwrap_or(q.len());
    let (num, suffix) = q.split_at(split);
    // `1E` is exa, not an exponent with no digits.
    let (num, suffix) = match num.strip_suffix(['e', 'E']) {
        Some(n) if suffix.is_empty() => (n, &q[n.len()..]),
        _ => (num, suffix),
    };
    let n: f64 = num.parse().ok()?;
    let mul = match suffix {
        "" => 1.0,
        "n" => 1e-9,
        "u" => 1e-6,
        "m" => 1e-3,
        "k" => 1e3,
        "M" => 1e6,
        "G" => 1e9,
        "T" => 1e12,
        "P" => 1e15,
        "E" => 1e18,
        "Ki" => 1024.0,
        "Mi" => 1024f64.powi(2),
        "Gi" => 1024f64.powi(3),
        "Ti" => 1024f64.powi(4),
        "Pi" => 1024f64.powi(5),
        "Ei" => 1024f64.powi(6),
        _ => return None,
    };
    let v = n * mul;
    (v.is_finite() && v >= 0.0).then_some(v)
}

fn cpu_millis(q: &str) -> Option<u64> {
    parse_quantity(q).map(|v| (v * 1000.0).ceil() as u64)
}

fn bytes(q: &str) -> Option<u64> {
    parse_quantity(q).map(|v| v.ceil() as u64)
}

/// A shell-style pattern with `*` wildcards, e.g. `kata*`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pattern(String);

impl Pattern {
    pub fn new(p: impl Into<String>) -> Self {
        Self(p.into())
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn matches(&self, s: &str) -> bool {
        fn go(p: &[u8], s: &[u8]) -> bool {
            match p.split_first() {
                None => s.is_empty(),
                Some((b'*', rest)) => (0..=s.len()).any(|i| go(rest, &s[i..])),
                Some((c, rest)) => s.first() == Some(c) && go(rest, &s[1..]),
            }
        }
        go(self.0.as_bytes(), s.as_bytes())
    }
}

impl std::str::FromStr for Pattern {
    type Err = std::convert::Infallible;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Ok(Self::new(s))
    }
}

/// Which pods to meter and where their identity comes from.
#[derive(Debug, Clone)]
pub struct PodPolicy {
    /// RuntimeClass names to meter, e.g. `kata*`.
    pub runtime_classes: Vec<Pattern>,
    /// RuntimeClass handlers to meter, for classes with other names.
    pub handlers: Vec<Pattern>,
    /// Annotation or label keys for the tenant, first match wins.
    pub tenant_keys: Vec<String>,
    pub session_keys: Vec<String>,
    pub task_keys: Vec<String>,
    /// Annotation or label keys copied into `identity.labels` as-is.
    pub copy_keys: Vec<String>,
    /// Use the namespace as the tenant when no tenant key is set.
    pub tenant_from_namespace: bool,
    /// The tenant is always the namespace: annotations and labels, which
    /// whoever creates the pod can set, don't count.
    pub tenant_namespace_only: bool,
}

impl Default for PodPolicy {
    fn default() -> Self {
        Self {
            runtime_classes: vec![Pattern::new("kata*")],
            handlers: vec![Pattern::new("kata*")],
            tenant_keys: vec!["mvmeter.io/tenant".into()],
            session_keys: vec!["mvmeter.io/session".into()],
            task_keys: vec!["mvmeter.io/task".into()],
            copy_keys: vec![],
            tenant_from_namespace: false,
            tenant_namespace_only: false,
        }
    }
}

/// What the agent keeps about one pod.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PodInfo {
    pub uid: String,
    /// Runs under a metered RuntimeClass.
    pub metered: bool,
    pub meta: SandboxMeta,
}

/// Labels the agent always sets on Kubernetes sandboxes.
pub const LABEL_NAMESPACE: &str = "k8s.namespace";
pub const LABEL_POD: &str = "k8s.pod";
pub const LABEL_RUNTIME_CLASS: &str = "k8s.runtime_class";

impl PodPolicy {
    /// Should this pod be metered? `handler_of` looks up a RuntimeClass's
    /// handler (`None` if unknown or not allowed to look).
    pub fn metered(&self, pod: &Pod, handler_of: &mut dyn FnMut(&str) -> Option<String>) -> bool {
        let Some(class) = pod.spec.runtime_class_name.as_deref() else {
            return false;
        };
        if self.runtime_classes.iter().any(|p| p.matches(class)) {
            return true;
        }
        if self.handlers.is_empty() {
            return false;
        }
        handler_of(class).is_some_and(|h| self.handlers.iter().any(|p| p.matches(&h)))
    }

    fn lookup(&self, pod: &Pod, keys: &[String]) -> Option<String> {
        keys.iter().find_map(|k| {
            pod.metadata
                .annotations
                .get(k)
                .or_else(|| pod.metadata.labels.get(k))
                .filter(|v| !v.is_empty())
                .cloned()
        })
    }

    /// Identity of a pod's usage.
    pub fn identity(&self, pod: &Pod) -> Identity {
        let m = &pod.metadata;
        let mut labels = BTreeMap::new();
        for k in &self.copy_keys {
            if let Some(v) = m.annotations.get(k).or_else(|| m.labels.get(k)) {
                labels.insert(k.clone(), v.clone());
            }
        }
        labels.insert(LABEL_NAMESPACE.into(), m.namespace.clone());
        labels.insert(LABEL_POD.into(), m.name.clone());
        if let Some(c) = &pod.spec.runtime_class_name {
            labels.insert(LABEL_RUNTIME_CLASS.into(), c.clone());
        }
        let namespace = || (!m.namespace.is_empty()).then(|| m.namespace.clone());
        let tenant = if self.tenant_namespace_only {
            namespace()
        } else {
            self.lookup(pod, &self.tenant_keys)
                .or_else(|| self.tenant_from_namespace.then(namespace).flatten())
        };
        Identity {
            tenant,
            session: self.lookup(pod, &self.session_keys),
            task: self.lookup(pod, &self.task_keys),
            labels,
        }
    }

    /// Everything the collector needs about a pod.
    pub fn info(&self, pod: &Pod, handler_of: &mut dyn FnMut(&str) -> Option<String>) -> PodInfo {
        let alloc = allocation(pod);
        let mut flags = Vec::new();
        let identity = self.identity(pod);
        if identity.tenant.is_none() {
            flags.push("identity_missing".into());
        }
        PodInfo {
            uid: pod.metadata.uid.clone(),
            metered: self.metered(pod, handler_of),
            meta: SandboxMeta {
                identity,
                vcpus: alloc.cpu_millis.map(|m| m.div_ceil(1000) as u32),
                mem_bytes: alloc.mem_bytes,
                overhead_cpu_millis: pod
                    .spec
                    .overhead
                    .get("cpu")
                    .and_then(|q| cpu_millis(q))
                    .unwrap_or(0),
                overhead_mem_bytes: pod
                    .spec
                    .overhead
                    .get("memory")
                    .and_then(|q| bytes(q))
                    .unwrap_or(0),
                flags,
                cgroup_fresh: false,
            },
        }
    }
}

/// A pod's workload allocation, before overhead.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Allocation {
    pub cpu_millis: Option<u64>,
    pub mem_bytes: Option<u64>,
}

/// The pod's effective workload size, the way Kata sizes the guest: limits
/// when every container sets one, else requests. Init containers follow the
/// scheduler's rule: the pod needs the larger of its long-running
/// containers (app plus sidecars) and its biggest init container (plus the
/// sidecars started before it).
pub fn allocation(pod: &Pod) -> Allocation {
    fn effective(pod: &Pod, resource: &str, parse: fn(&str) -> Option<u64>) -> Option<u64> {
        let all = || pod.spec.containers.iter().chain(&pod.spec.init_containers);
        let use_limits = !pod.spec.containers.is_empty()
            && all().all(|c| c.resources.limits.contains_key(resource));
        let of = |c: &Container| {
            let r = &c.resources;
            let q = if use_limits {
                r.limits.get(resource)
            } else {
                r.requests.get(resource).or(r.limits.get(resource))
            };
            q.and_then(|q| parse(q))
        };
        let mut any = false;
        let mut sum = 0u64;
        for c in &pod.spec.containers {
            if let Some(v) = of(c) {
                sum += v;
                any = true;
            }
        }
        let mut sidecars = 0u64;
        let mut init_peak = 0u64;
        for c in &pod.spec.init_containers {
            let v = of(c);
            any |= v.is_some();
            let v = v.unwrap_or(0);
            if c.restart_policy.as_deref() == Some("Always") {
                sidecars += v;
                init_peak = init_peak.max(sidecars);
            } else {
                init_peak = init_peak.max(sidecars + v);
            }
        }
        any.then(|| (sum + sidecars).max(init_peak))
    }
    Allocation {
        cpu_millis: effective(pod, "cpu", cpu_millis),
        mem_bytes: effective(pod, "memory", bytes),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pod(json: &str) -> Pod {
        serde_json::from_str(json).unwrap()
    }

    fn no_handlers(_: &str) -> Option<String> {
        None
    }

    const KATA_POD: &str = r#"{
      "metadata": {"uid": "0f3c5a52-1c7e-4d0e-9a8e-3f1b2c4d5e6f", "name": "sbx-1",
        "namespace": "team-a",
        "labels": {"app": "sandbox", "mvmeter.io/task": "build-7"},
        "annotations": {"mvmeter.io/tenant": "acme", "mvmeter.io/session": "sess-9"}},
      "spec": {"nodeName": "node-1", "runtimeClassName": "kata-fc",
        "overhead": {"cpu": "250m", "memory": "160Mi"},
        "containers": [
          {"resources": {"limits": {"cpu": "2", "memory": "2Gi"}}},
          {"resources": {"limits": {"cpu": "500m", "memory": "512Mi"}}}
        ]}
    }"#;

    #[test]
    fn quantities() {
        assert_eq!(parse_quantity("250m"), Some(0.25));
        assert_eq!(parse_quantity("2"), Some(2.0));
        assert_eq!(parse_quantity("1.5"), Some(1.5));
        assert_eq!(parse_quantity("160Mi"), Some(160.0 * 1024.0 * 1024.0));
        assert_eq!(parse_quantity("1G"), Some(1e9));
        assert_eq!(parse_quantity("1e3"), Some(1000.0));
        assert_eq!(parse_quantity("1E"), Some(1e18));
        assert_eq!(parse_quantity("12x"), None);
        assert_eq!(cpu_millis("100m"), Some(100));
        assert_eq!(cpu_millis("0.0001"), Some(1));
    }

    #[test]
    fn patterns() {
        let p = Pattern::new("kata*");
        assert!(p.matches("kata"));
        assert!(p.matches("kata-qemu"));
        assert!(!p.matches("runc"));
        assert!(Pattern::new("*-fc").matches("kata-fc"));
        assert!(Pattern::new("gvisor").matches("gvisor"));
    }

    #[test]
    fn kata_pod_gets_identity_allocation_and_overhead() {
        let info = PodPolicy::default().info(&pod(KATA_POD), &mut no_handlers);
        assert!(info.metered);
        let m = &info.meta;
        assert_eq!(m.identity.tenant.as_deref(), Some("acme"));
        assert_eq!(m.identity.session.as_deref(), Some("sess-9"));
        assert_eq!(m.identity.task.as_deref(), Some("build-7")); // from a label
        assert_eq!(m.identity.labels[LABEL_NAMESPACE], "team-a");
        assert_eq!(m.identity.labels[LABEL_POD], "sbx-1");
        assert_eq!(m.identity.labels[LABEL_RUNTIME_CLASS], "kata-fc");
        assert_eq!(m.vcpus, Some(3)); // 2.5 cores, rounded up
        assert_eq!(m.mem_bytes, Some((2048 + 512) * 1024 * 1024));
        assert_eq!(m.overhead_cpu_millis, 250);
        assert_eq!(m.overhead_mem_bytes, 160 * 1024 * 1024);
        assert!(m.flags.is_empty());
    }

    #[test]
    fn runc_pods_are_not_metered_unless_the_handler_matches() {
        let mut p = pod(KATA_POD);
        p.spec.runtime_class_name = Some("runc".into());
        let policy = PodPolicy::default();
        assert!(!policy.metered(&p, &mut no_handlers));
        p.spec.runtime_class_name = None;
        assert!(!policy.metered(&p, &mut |_| Some("kata".into())));

        // A class named for the team, backed by the Kata handler.
        p.spec.runtime_class_name = Some("secure".into());
        assert!(policy.metered(&p, &mut |c| (c == "secure").then(|| "kata-clh".into())));
    }

    #[test]
    fn namespace_can_stand_in_for_the_tenant() {
        let mut p = pod(KATA_POD);
        p.metadata.annotations.clear();
        let mut policy = PodPolicy::default();
        let info = policy.info(&p, &mut no_handlers);
        assert_eq!(info.meta.identity.tenant, None);
        assert_eq!(info.meta.flags, vec!["identity_missing".to_string()]);
        policy.tenant_from_namespace = true;
        assert_eq!(
            policy.identity(&p).tenant.as_deref(),
            Some("team-a"),
            "falls back to the namespace"
        );
    }

    #[test]
    fn a_pod_cannot_name_its_tenant_when_only_the_namespace_counts() {
        let policy = PodPolicy {
            tenant_namespace_only: true,
            ..Default::default()
        };
        let id = policy.identity(&pod(KATA_POD));
        assert_eq!(id.tenant.as_deref(), Some("team-a"));
    }

    #[test]
    fn copied_keys_land_in_labels() {
        let policy = PodPolicy {
            copy_keys: vec!["app".into(), "missing".into()],
            ..Default::default()
        };
        let id = policy.identity(&pod(KATA_POD));
        assert_eq!(id.labels["app"], "sandbox");
        assert!(!id.labels.contains_key("missing"));
    }

    #[test]
    fn requests_when_limits_are_incomplete_and_init_containers() {
        let p = pod(r#"{"spec": {
          "initContainers": [
            {"resources": {"requests": {"cpu": "4"}}},
            {"restartPolicy": "Always", "resources": {"requests": {"cpu": "500m", "memory": "64Mi"}}}
          ],
          "containers": [
            {"resources": {"requests": {"cpu": "1", "memory": "1Gi"}, "limits": {"cpu": "2"}}},
            {"resources": {"requests": {"cpu": "250m"}}}
          ]}}"#);
        let a = allocation(&p);
        // Long-running: 1 + 0.25 + 0.5 sidecar = 1.75; the 4-core init wins.
        assert_eq!(a.cpu_millis, Some(4000));
        assert_eq!(a.mem_bytes, Some(1024 * 1024 * 1024 + 64 * 1024 * 1024));
        assert_eq!(allocation(&Pod::default()), Allocation::default());
    }
}
