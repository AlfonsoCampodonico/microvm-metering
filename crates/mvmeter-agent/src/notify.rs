//! Event socket: lifecycle events pushed by the orchestrator.
//!
//! Some transitions are invisible on the host. Firecracker pauses, resumes,
//! snapshots and restores over its API socket (`PATCH /vm`,
//! `PUT /snapshot/create`, `PUT /snapshot/load`) without touching cgroups and
//! without emitting any event. Whatever makes that API call sends one JSON
//! line here right after it succeeds:
//!
//! ```json
//! {"sandbox_id": "vm-1", "event": "pause"}
//! ```
//!
//! Optional fields: `runtime` (default `firecracker`), `at_ms` (Unix epoch
//! milliseconds; default: when the agent read the line) and `cgroup` (default
//! `<runtime cgroup root>/<sandbox_id>`). `event` is one of `start`, `pause`,
//! `resume`, `snapshot`, `restore`, `stop` or `discard`. The agent answers each line with
//! `ok` or `error: <reason>`. `mvmeter-agent notify` sends one from a shell.
//!
//! A `snapshot` line should say where the snapshot is, so its storage is
//! metered until it is restored or deleted (see [`crate::snapshot`]):
//! `snapshot_paths` (files or directories on the node) and/or
//! `snapshot_object_bytes` (what the sandbox's snapshots take in object
//! storage such as S3; send another `snapshot` line when that changes, e.g.
//! after an upload, and 0 once the uploaded copy is deleted). A sandbox ID
//! with nothing running (a checkpoint kept to fork from) is metered on its
//! own. `discard` says all of a snapshot is gone.
//!
//! Start and stop normally come from the cgroup watcher; send them here only
//! for runtimes the agent cannot watch.

use std::{
    collections::HashMap,
    fs,
    io::{self, BufRead, BufReader, Write},
    os::unix::{
        fs::PermissionsExt,
        net::{UnixListener, UnixStream},
    },
    path::{Path, PathBuf},
    sync::mpsc::Sender,
    thread,
};

use serde::{Deserialize, Serialize};

use crate::{
    adapter::{Feed, LifecycleEvent, LifecycleKind},
    now_ms,
    snapshot::SnapshotRef,
};

pub const DEFAULT_SOCKET: &str = "/run/mvmeter/events.sock";

/// One line on the event socket.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct Notification {
    pub sandbox_id: String,
    pub event: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cgroup: Option<PathBuf>,
    /// On `snapshot`: files or directories the snapshot was written to.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub snapshot_paths: Vec<PathBuf>,
    /// On `snapshot`: bytes the sandbox's snapshots take in object storage
    /// now (replaces the last report; 0 = the uploaded copy is gone).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot_object_bytes: Option<u64>,
}

pub fn parse_kind(s: &str) -> Option<LifecycleKind> {
    use LifecycleKind::*;
    Some(match s {
        "start" => Start,
        "pause" => Pause,
        "resume" => Resume,
        "snapshot" => Snapshot,
        "restore" => Restore,
        "stop" => Stop,
        "discard" => Discard,
        _ => return None,
    })
}

/// Turns notifications into events for known runtimes.
#[derive(Debug, Clone)]
pub struct Router {
    /// Runtime name → cgroup root holding `<sandbox_id>` children.
    roots: HashMap<&'static str, PathBuf>,
    default_runtime: &'static str,
}

impl Router {
    pub fn new(default_runtime: &'static str, default_root: impl Into<PathBuf>) -> Self {
        let mut roots = HashMap::new();
        roots.insert(default_runtime, default_root.into());
        Self {
            roots,
            default_runtime,
        }
    }

    pub fn with_runtime(mut self, runtime: &'static str, root: impl Into<PathBuf>) -> Self {
        self.roots.insert(runtime, root.into());
        self
    }

    /// Parse and validate one line.
    pub fn route(&self, line: &str) -> Result<(&'static str, LifecycleEvent), String> {
        let n: Notification = serde_json::from_str(line).map_err(|e| e.to_string())?;
        if n.sandbox_id.is_empty() || n.sandbox_id.contains('/') {
            return Err("invalid sandbox_id".into());
        }
        let kind = parse_kind(&n.event).ok_or_else(|| format!("unknown event {:?}", n.event))?;
        let snapshot = SnapshotRef {
            paths: n.snapshot_paths,
            bytes: n.snapshot_object_bytes,
        };
        if !snapshot.is_empty() && kind != LifecycleKind::Snapshot {
            return Err("snapshot_paths and snapshot_object_bytes go with a snapshot event".into());
        }
        if snapshot.paths.iter().any(|p| !p.is_absolute()) {
            return Err("snapshot_paths must be absolute".into());
        }
        let wanted = n.runtime.as_deref().unwrap_or(self.default_runtime);
        let (&runtime, root) = self
            .roots
            .get_key_value(wanted)
            .ok_or_else(|| format!("unknown runtime {wanted:?}"))?;
        Ok((
            runtime,
            LifecycleEvent {
                cgroup_path: n.cgroup.unwrap_or_else(|| root.join(&n.sandbox_id)),
                sandbox_id: n.sandbox_id,
                kind,
                at_ms: n.at_ms.unwrap_or_else(now_ms),
                partial_start: false,
                missed_start: false,
                meta: None,
                snapshot: (!snapshot.is_empty()).then_some(snapshot),
            },
        ))
    }
}

/// Bind `path` (replacing a stale socket) and forward every valid line to
/// `tx` from a background thread. Only the socket's owner and group can write.
pub fn serve(path: &Path, router: Router, tx: Sender<Feed>) -> io::Result<thread::JoinHandle<()>> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    match fs::remove_file(path) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    let listener = UnixListener::bind(path)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o660))?;
    Ok(thread::spawn(move || {
        for conn in listener.incoming() {
            let Ok(conn) = conn else { continue };
            let router = router.clone();
            let tx = tx.clone();
            thread::spawn(move || {
                if let Err(e) = handle(conn, &router, &tx) {
                    eprintln!("mvmeter-agent: event socket: {e}");
                }
            });
        }
    }))
}

fn handle(conn: UnixStream, router: &Router, tx: &Sender<Feed>) -> io::Result<()> {
    let mut out = conn.try_clone()?;
    for line in BufReader::new(conn).lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let reply = match router.route(&line) {
            Ok((runtime, ev)) => {
                if tx.send(Feed::Event(runtime, ev)).is_err() {
                    return Ok(());
                }
                "ok".to_string()
            }
            Err(e) => format!("error: {e}"),
        };
        writeln!(out, "{reply}")?;
    }
    Ok(())
}

/// Send one notification and wait for the agent's answer.
pub fn send(path: &Path, n: &Notification) -> io::Result<()> {
    let mut conn = UnixStream::connect(path)?;
    let mut line = serde_json::to_string(n)?;
    line.push('\n');
    conn.write_all(line.as_bytes())?;
    conn.shutdown(std::net::Shutdown::Write)?;
    let mut reply = String::new();
    BufReader::new(conn).read_line(&mut reply)?;
    match reply.trim() {
        "ok" => Ok(()),
        "" => Err(io::Error::other(
            "agent closed the socket without answering",
        )),
        other => Err(io::Error::other(other.to_string())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn router() -> Router {
        Router::new("firecracker", "/sys/fs/cgroup/firecracker")
            .with_runtime("cloud-hypervisor", "/sys/fs/cgroup/ch")
    }

    #[test]
    fn routes_with_defaults() {
        let (rt, ev) = router()
            .route(r#"{"sandbox_id":"vm-1","event":"pause","at_ms":42}"#)
            .unwrap();
        assert_eq!(rt, "firecracker");
        assert_eq!(ev.kind, LifecycleKind::Pause);
        assert_eq!(ev.at_ms, 42);
        assert_eq!(
            ev.cgroup_path,
            PathBuf::from("/sys/fs/cgroup/firecracker/vm-1")
        );
    }

    #[test]
    fn routes_other_runtimes_and_rejects_bad_input() {
        let (rt, ev) = router()
            .route(r#"{"sandbox_id":"a","event":"resume","runtime":"cloud-hypervisor"}"#)
            .unwrap();
        assert_eq!(rt, "cloud-hypervisor");
        assert_eq!(ev.cgroup_path, PathBuf::from("/sys/fs/cgroup/ch/a"));
        assert!(router()
            .route(r#"{"sandbox_id":"a","event":"explode"}"#)
            .is_err());
        assert!(router()
            .route(r#"{"sandbox_id":"../x","event":"pause"}"#)
            .is_err());
        assert!(router()
            .route(r#"{"sandbox_id":"a","event":"pause","runtime":"qemu"}"#)
            .is_err());
    }

    #[test]
    fn snapshot_carries_its_location_and_discard_routes() {
        let (_, ev) = router()
            .route(
                r#"{"sandbox_id":"a","event":"snapshot",
                    "snapshot_paths":["/srv/snap/a"],"snapshot_object_bytes":10}"#,
            )
            .unwrap();
        let s = ev.snapshot.unwrap();
        assert_eq!(s.paths, vec![PathBuf::from("/srv/snap/a")]);
        assert_eq!(s.bytes, Some(10));
        let (_, ev) = router()
            .route(r#"{"sandbox_id":"a","event":"discard"}"#)
            .unwrap();
        assert_eq!(ev.kind, LifecycleKind::Discard);
        assert!(ev.snapshot.is_none());
        assert!(router()
            .route(r#"{"sandbox_id":"a","event":"pause","snapshot_object_bytes":1}"#)
            .is_err());
        assert!(router()
            .route(r#"{"sandbox_id":"a","event":"snapshot","snapshot_paths":["rel"]}"#)
            .is_err());
    }

    #[test]
    fn round_trips_over_a_real_socket() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("events.sock");
        let (tx, rx) = std::sync::mpsc::channel();
        serve(&sock, router(), tx).unwrap();
        send(
            &sock,
            &Notification {
                sandbox_id: "vm-9".into(),
                event: "snapshot".into(),
                runtime: None,
                at_ms: Some(7),
                cgroup: None,
                ..Default::default()
            },
        )
        .unwrap();
        let Ok(Feed::Event(rt, ev)) = rx.recv() else {
            panic!("expected an event");
        };
        assert_eq!(
            (rt, ev.kind, ev.at_ms),
            ("firecracker", LifecycleKind::Snapshot, 7)
        );
        let err = send(
            &sock,
            &Notification {
                sandbox_id: "vm-9".into(),
                event: "nope".into(),
                runtime: None,
                at_ms: None,
                cgroup: None,
                ..Default::default()
            },
        )
        .unwrap_err();
        assert!(err.to_string().contains("unknown event"));
    }
}
