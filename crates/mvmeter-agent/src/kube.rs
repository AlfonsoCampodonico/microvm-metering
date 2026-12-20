//! A minimal Kubernetes API client: list and watch the pods on this node,
//! and look up RuntimeClass handlers. Nothing else.
//!
//! In a pod it uses the service account (`KUBERNETES_SERVICE_HOST`, the
//! mounted token and CA). The token is read again for every request, since
//! bound service account tokens rotate. `--kube-api http://127.0.0.1:8001`
//! (e.g. `kubectl proxy`) works too, which is what the tests use.
//!
//! Needs RBAC: `list` and `watch` on `pods`, and optionally `get` on
//! `runtimeclasses.node.k8s.io` (see docs/kubernetes.md).

use std::{
    cell::RefCell,
    collections::HashMap,
    io::{BufRead, BufReader},
    path::PathBuf,
    time::Duration,
};

use anyhow::{bail, Context};
use serde::Deserialize;

use crate::pod::Pod;

pub const SA_DIR: &str = "/var/run/secrets/kubernetes.io/serviceaccount";

/// Seconds the API server keeps one watch open before ending it cleanly.
const WATCH_SECS: u64 = 290;

#[derive(Debug, Clone)]
pub struct KubeConfig {
    /// `https://host:port` or `http://...`, without a trailing slash.
    pub base_url: String,
    /// Bearer token file, read for every request.
    pub token_file: Option<PathBuf>,
    /// CA bundle for the API server's certificate.
    pub ca_file: Option<PathBuf>,
}

impl KubeConfig {
    /// The in-cluster config, from the service account mount.
    pub fn in_cluster() -> anyhow::Result<Self> {
        let host = std::env::var("KUBERNETES_SERVICE_HOST")
            .context("KUBERNETES_SERVICE_HOST is not set (not in a pod? pass --kube-api)")?;
        let port = std::env::var("KUBERNETES_SERVICE_PORT").unwrap_or_else(|_| "443".into());
        let host = if host.contains(':') {
            format!("[{host}]")
        } else {
            host
        };
        let sa = PathBuf::from(SA_DIR);
        Ok(Self {
            base_url: format!("https://{host}:{port}"),
            token_file: Some(sa.join("token")),
            ca_file: Some(sa.join("ca.crt")),
        })
    }

    /// An explicit API URL, e.g. a `kubectl proxy`.
    pub fn url(url: &str) -> Self {
        Self {
            base_url: url.trim_end_matches('/').to_string(),
            token_file: None,
            ca_file: None,
        }
    }
}

/// One change from a pod watch.
#[derive(Debug)]
pub enum WatchEvent {
    Upsert(Box<Pod>),
    Deleted(Box<Pod>),
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ListMeta {
    #[serde(default)]
    resource_version: String,
}

#[derive(Deserialize)]
struct PodList {
    metadata: ListMeta,
    #[serde(default)]
    items: Vec<Pod>,
}

#[derive(Deserialize)]
struct RawEvent {
    #[serde(rename = "type")]
    kind: String,
    object: serde_json::Value,
}

/// Why a watch ended.
#[derive(Debug, PartialEq, Eq)]
pub enum WatchEnd {
    /// The server closed it (timeout); resume from the returned version.
    Closed(String),
    /// The version is too old (410 Gone); list again.
    Expired,
}

pub struct Client {
    cfg: KubeConfig,
    agent: ureq::Agent,
    /// RuntimeClass name to handler; `None` if it could not be read.
    handlers: RefCell<HashMap<String, Option<String>>>,
}

impl Client {
    pub fn new(cfg: KubeConfig) -> anyhow::Result<Self> {
        use ureq::tls::{parse_pem, PemItem, RootCerts, TlsConfig};
        let mut tls = TlsConfig::builder();
        if let Some(path) = &cfg.ca_file {
            let pem = std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
            let certs = parse_pem(&pem)
                .filter_map(|item| match item {
                    Ok(PemItem::Certificate(c)) => Some(Ok(c)),
                    Ok(_) => None,
                    Err(e) => Some(Err(e)),
                })
                .collect::<Result<Vec<_>, _>>()
                .with_context(|| format!("parsing {}", path.display()))?;
            if certs.is_empty() {
                bail!("no certificates in {}", path.display());
            }
            tls = tls.root_certs(RootCerts::new_with_certs(&certs));
        }
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .tls_config(tls.build())
            .timeout_connect(Some(Duration::from_secs(10)))
            // A watch is quiet for long stretches; the server ends it after
            // WATCH_SECS, so a read that hangs much longer is a dead peer.
            .timeout_per_read(Some(Duration::from_secs(WATCH_SECS + 60)))
            .http_status_as_error(false)
            .build()
            .into();
        Ok(Self {
            cfg,
            agent,
            handlers: RefCell::new(HashMap::new()),
        })
    }

    fn get(&self, path_and_query: &str) -> anyhow::Result<ureq::http::Response<ureq::Body>> {
        let url = format!("{}{}", self.cfg.base_url, path_and_query);
        let mut req = self.agent.get(&url).header("Accept", "application/json");
        if let Some(f) = &self.cfg.token_file {
            let token =
                std::fs::read_to_string(f).with_context(|| format!("reading {}", f.display()))?;
            req = req.header("Authorization", format!("Bearer {}", token.trim()));
        }
        req.call().with_context(|| format!("GET {url}"))
    }

    fn pods_path(node: &str) -> String {
        format!("/api/v1/pods?fieldSelector=spec.nodeName%3D{node}")
    }

    /// Every pod on `node`, and the version to watch from.
    pub fn list_pods(&self, node: &str) -> anyhow::Result<(Vec<Pod>, String)> {
        let resp = self.get(&Self::pods_path(node))?;
        let status = resp.status().as_u16();
        let body = BufReader::new(resp.into_body().into_reader());
        if status != 200 {
            bail!("listing pods: HTTP {status}{}", status_hint(status));
        }
        let list: PodList = serde_json::from_reader(body).context("parsing pod list")?;
        Ok((list.items, list.metadata.resource_version))
    }

    /// Watch pods on `node` from `version`, calling `on_event` for each
    /// change, until the server ends the watch.
    pub fn watch_pods(
        &self,
        node: &str,
        version: &str,
        on_event: &mut dyn FnMut(WatchEvent),
    ) -> anyhow::Result<WatchEnd> {
        let path = format!(
            "{}&watch=1&allowWatchBookmarks=true&timeoutSeconds={WATCH_SECS}&resourceVersion={version}",
            Self::pods_path(node)
        );
        let resp = self.get(&path)?;
        let status = resp.status().as_u16();
        if status == 410 {
            return Ok(WatchEnd::Expired);
        }
        if status != 200 {
            bail!("watching pods: HTTP {status}{}", status_hint(status));
        }
        let mut version = version.to_string();
        let reader = BufReader::new(resp.into_body().into_reader());
        for line in reader.lines() {
            let line = line.context("reading pod watch")?;
            if line.trim().is_empty() {
                continue;
            }
            let ev: RawEvent = serde_json::from_str(&line).context("parsing watch event")?;
            if ev.kind == "ERROR" {
                let code = ev.object.get("code").and_then(|c| c.as_u64());
                if code == Some(410) {
                    return Ok(WatchEnd::Expired);
                }
                bail!("pod watch error: {}", ev.object);
            }
            if let Some(v) = ev
                .object
                .pointer("/metadata/resourceVersion")
                .and_then(|v| v.as_str())
            {
                version = v.to_string();
            }
            match ev.kind.as_str() {
                "ADDED" | "MODIFIED" => on_event(WatchEvent::Upsert(Box::new(
                    serde_json::from_value(ev.object)?,
                ))),
                "DELETED" => on_event(WatchEvent::Deleted(Box::new(serde_json::from_value(
                    ev.object,
                )?))),
                _ => {} // BOOKMARK: only the version matters.
            }
        }
        Ok(WatchEnd::Closed(version))
    }

    /// The handler of RuntimeClass `name`, cached. `None` if it does not
    /// exist or the agent may not read it.
    pub fn handler_of(&self, name: &str) -> Option<String> {
        if let Some(h) = self.handlers.borrow().get(name) {
            return h.clone();
        }
        #[derive(Deserialize)]
        struct RuntimeClass {
            handler: String,
        }
        let h = match self.get(&format!("/apis/node.k8s.io/v1/runtimeclasses/{name}")) {
            Ok(resp) if resp.status().as_u16() == 200 => {
                serde_json::from_reader::<_, RuntimeClass>(BufReader::new(
                    resp.into_body().into_reader(),
                ))
                .ok()
                .map(|rc| rc.handler)
            }
            Ok(resp) => {
                let s = resp.status().as_u16();
                eprintln!(
                    "mvmeter-agent: RuntimeClass {name}: HTTP {s}{}",
                    status_hint(s)
                );
                None
            }
            Err(e) => {
                // Transient: do not cache, try again next time.
                eprintln!("mvmeter-agent: RuntimeClass {name}: {e:#}");
                return None;
            }
        };
        self.handlers
            .borrow_mut()
            .insert(name.to_string(), h.clone());
        h
    }
}

fn status_hint(status: u16) -> &'static str {
    match status {
        401 => " (service account token rejected)",
        403 => " (missing RBAC; see docs/kubernetes.md)",
        _ => "",
    }
}
