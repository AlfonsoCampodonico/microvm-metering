//! Kata Containers on Kubernetes: one sandbox per pod.
//!
//! Timing comes from the pod's cgroup, exactly as for Firecracker: kubelet
//! creates one cgroup v2 per pod, and with Kata's `sandbox_cgroup_only =
//! true` the shim, the VMM, virtiofsd and every guest vCPU thread run
//! inside it. `populated` in its `cgroup.events` flips when the
//! sandbox starts and when it ends, and the pod cgroup's counters cover the
//! whole microVM, overhead included.
//!
//! Which pods are Kata, and who they belong to, comes from the Kubernetes
//! API ([`crate::kube`], [`crate::pod`]). Pods under other runtimes (runc)
//! are watched but never reported. A pod whose cgroup fills before its
//! metadata arrives waits for it (up to [`WAIT_MS`]); its start time and
//! zero CPU baseline are kept from the cgroup, so the wait costs nothing.
//!
//! Layouts (the UID's dashes become underscores under systemd):
//!
//! ```text
//! systemd:  kubepods.slice/[kubepods-<qos>.slice/]kubepods[-<qos>]-pod<uid>.slice
//! cgroupfs: kubepods/[<qos>/]pod<uid>
//! ```

use std::{
    collections::{HashMap, VecDeque},
    ffi::OsStr,
    fs, io,
    path::{Path, PathBuf},
    sync::mpsc::{self, Receiver, RecvTimeoutError, Sender},
    time::Duration,
};

use inotify::{EventMask, Inotify, WatchDescriptor, WatchMask, Watches};

use crate::{
    adapter::{LifecycleEvent, LifecycleKind, RuntimeAdapter, SandboxMeta},
    cgroup,
    kube::{Client, WatchEnd, WatchEvent},
    now_ms,
    pod::{PodInfo, PodPolicy},
};

/// Where kubelet puts pod cgroups, systemd driver first.
pub const DEFAULT_CGROUP_ROOTS: [&str; 2] =
    ["/sys/fs/cgroup/kubepods.slice", "/sys/fs/cgroup/kubepods"];

/// How long a populated pod cgroup waits for its pod's metadata before it
/// is dropped as unknown.
pub const WAIT_MS: u64 = 60_000;

/// The first of [`DEFAULT_CGROUP_ROOTS`] that exists.
pub fn detect_cgroup_root() -> Option<PathBuf> {
    DEFAULT_CGROUP_ROOTS
        .iter()
        .map(PathBuf::from)
        .find(|p| p.is_dir())
}

/// The pod UID in a pod cgroup's directory name, or `None` if the name is
/// not a pod cgroup.
pub fn pod_uid(dir_name: &str) -> Option<String> {
    let base = dir_name.strip_suffix(".slice").unwrap_or(dir_name);
    let raw = match base.rfind("-pod") {
        Some(i) if base.starts_with("kubepods") => &base[i + 4..],
        _ => base.strip_prefix("pod")?,
    };
    let uid = raw.replace('_', "-");
    let ok = uid.len() == 36
        && uid.chars().enumerate().all(|(i, c)| match i {
            8 | 13 | 18 | 23 => c == '-',
            _ => c.is_ascii_hexdigit(),
        });
    ok.then_some(uid)
}

fn is_qos_dir(name: &str) -> bool {
    matches!(
        name,
        "burstable" | "besteffort" | "kubepods-burstable.slice" | "kubepods-besteffort.slice"
    )
}

/// A change to the pods the watcher knows about.
#[derive(Debug, Clone)]
pub enum PodUpdate {
    Upsert(Box<PodInfo>),
    Deleted(String),
}

enum Input {
    Fs(Vec<(WatchDescriptor, EventMask, Option<String>)>),
    Pod(PodUpdate),
    Failed(io::Error),
}

/// Feeds pod metadata to a [`KataWatcher`] from another thread.
#[derive(Clone)]
pub struct PodSender(Sender<Input>);

impl PodSender {
    /// `false` once the watcher is gone.
    pub fn send(&self, u: PodUpdate) -> bool {
        self.0.send(Input::Pod(u)).is_ok()
    }
}

/// A populated pod cgroup still waiting for its pod's metadata.
struct Waiting {
    start_ms: u64,
    partial: bool,
    missed: bool,
    stop_ms: Option<u64>,
}

struct Watched {
    uid: String,
    path: PathBuf,
    running: bool,
    /// Created while the agent was watching: every counter began at zero.
    fresh: bool,
    /// A `Start` was reported and no `Stop` yet.
    started: bool,
    waiting: Option<Waiting>,
    metered_usec: u64,
}

pub struct KataWatcher {
    root: PathBuf,
    watches: Watches,
    tx: Sender<Input>,
    rx: Receiver<Input>,
    /// Directories whose children are pod cgroups: the root and QoS dirs.
    parents: HashMap<WatchDescriptor, PathBuf>,
    pods: HashMap<WatchDescriptor, Watched>,
    by_path: HashMap<PathBuf, WatchDescriptor>,
    infos: HashMap<String, PodInfo>,
    /// Pod cgroups removed while still waiting for metadata.
    orphans: Vec<Watched>,
    pending: VecDeque<LifecycleEvent>,
}

impl KataWatcher {
    /// Watch the pod cgroups under `root`, knowing `pods` already (list
    /// them first so pods running now are classified at once). Pods already
    /// running are reported with `partial_start`.
    pub fn new(root: impl Into<PathBuf>, pods: Vec<PodInfo>) -> io::Result<Self> {
        let root = root.into();
        let mut inotify = Inotify::init()?;
        let watches = inotify.watches();
        let (tx, rx) = mpsc::channel();
        let mut w = Self {
            root: root.clone(),
            watches,
            tx: tx.clone(),
            rx,
            parents: HashMap::new(),
            pods: HashMap::new(),
            by_path: HashMap::new(),
            infos: pods.into_iter().map(|p| (p.uid.clone(), p)).collect(),
            orphans: Vec::new(),
            pending: VecDeque::new(),
        };
        w.add_parent(&root, true)?;
        std::thread::spawn(move || {
            let mut buf = vec![0u8; 64 * 1024];
            loop {
                let batch = match inotify.read_events_blocking(&mut buf) {
                    Ok(evs) => evs
                        .map(|e| {
                            (
                                e.wd,
                                e.mask,
                                e.name.and_then(OsStr::to_str).map(String::from),
                            )
                        })
                        .collect(),
                    Err(e) => {
                        let _ = tx.send(Input::Failed(e));
                        return;
                    }
                };
                if tx.send(Input::Fs(batch)).is_err() {
                    return;
                }
            }
        });
        Ok(w)
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// A handle for feeding pod metadata from another thread.
    pub fn pod_sender(&self) -> PodSender {
        PodSender(self.tx.clone())
    }

    fn add_parent(&mut self, dir: &Path, initial: bool) -> io::Result<()> {
        let wd = match self.watches.add(
            dir,
            WatchMask::CREATE | WatchMask::DELETE | WatchMask::ONLYDIR,
        ) {
            Ok(wd) => wd,
            Err(e) if e.kind() == io::ErrorKind::NotFound && !initial => return Ok(()),
            Err(e) => return Err(e),
        };
        self.parents.insert(wd, dir.to_path_buf());
        let mut names: Vec<String> = fs::read_dir(dir)?
            .filter_map(|e| e.ok())
            .filter(|e| e.file_type().map(|t| t.is_dir()).unwrap_or(false))
            .filter_map(|e| e.file_name().to_str().map(String::from))
            .collect();
        names.sort();
        for name in names {
            self.child_created(dir, &name, initial)?;
        }
        Ok(())
    }

    fn child_created(&mut self, parent: &Path, name: &str, initial: bool) -> io::Result<()> {
        let path = parent.join(name);
        if is_qos_dir(name) && parent == self.root {
            if !self.parents.values().any(|p| p == &path) {
                self.add_parent(&path, initial)?;
            }
        } else if let Some(uid) = pod_uid(name) {
            self.track(path, uid, initial)?;
        }
        Ok(())
    }

    fn track(&mut self, path: PathBuf, uid: String, initial: bool) -> io::Result<()> {
        if self.by_path.contains_key(&path) {
            return Ok(());
        }
        let wd = match self.watches.add(
            &path,
            WatchMask::MODIFY | WatchMask::CREATE | WatchMask::ONLYDIR,
        ) {
            Ok(wd) => wd,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e),
        };
        self.by_path.insert(path.clone(), wd.clone());
        self.pods.insert(
            wd.clone(),
            Watched {
                uid,
                path,
                running: false,
                fresh: !initial,
                started: false,
                waiting: None,
                metered_usec: 0,
            },
        );
        self.refresh(&wd, initial);
        Ok(())
    }

    fn untrack(&mut self, path: &Path) {
        let Some(wd) = self.by_path.remove(path) else {
            return;
        };
        let _ = self.watches.remove(wd.clone());
        if let Some(mut w) = self.pods.remove(&wd) {
            let now = now_ms();
            if w.started {
                self.push(&w, LifecycleKind::Stop, now, false, false);
            } else if let Some(wait) = &mut w.waiting {
                // Gone before its metadata came: keep waiting on the
                // metadata alone, with the cgroup's times.
                wait.stop_ms.get_or_insert(now);
                self.orphans.push(w);
                return;
            }
            self.infos.remove(&w.uid);
        }
    }

    fn push(&mut self, w: &Watched, kind: LifecycleKind, at_ms: u64, partial: bool, missed: bool) {
        let meta = (kind == LifecycleKind::Start)
            .then(|| self.infos.get(&w.uid))
            .flatten()
            .map(|i| {
                Box::new(SandboxMeta {
                    cgroup_fresh: w.fresh,
                    ..i.meta.clone()
                })
            });
        self.pending.push_back(LifecycleEvent {
            sandbox_id: w.uid.clone(),
            kind,
            at_ms,
            cgroup_path: w.path.clone(),
            partial_start: partial,
            missed_start: missed,
            meta,
            snapshot: None,
        });
    }

    /// Re-read `populated` and act on a change.
    fn refresh(&mut self, wd: &WatchDescriptor, initial: bool) {
        let Some(w) = self.pods.get(wd) else {
            return;
        };
        let Ok(populated) = cgroup::populated(&w.path) else {
            return;
        };
        let now = now_ms();
        let mut w = self.pods.remove(wd).expect("present");
        match (w.running, populated) {
            (false, true) => {
                w.running = true;
                w.waiting = Some(Waiting {
                    start_ms: now,
                    partial: initial,
                    missed: false,
                    stop_ms: None,
                });
                self.resolve(&mut w);
            }
            (true, false) => {
                w.running = false;
                w.metered_usec = cgroup::cpu_usage_usec(&w.path).unwrap_or(w.metered_usec);
                if w.started {
                    self.push(&w, LifecycleKind::Stop, now, false, false);
                    w.started = false;
                } else if let Some(wait) = &mut w.waiting {
                    wait.stop_ms = Some(now);
                }
            }
            (false, false) => {
                // A run that began and ended between two looks.
                let usage = cgroup::cpu_usage_usec(&w.path).unwrap_or(0);
                if usage > w.metered_usec {
                    if !initial {
                        w.waiting = Some(Waiting {
                            start_ms: now,
                            partial: false,
                            missed: true,
                            stop_ms: Some(now),
                        });
                        self.resolve(&mut w);
                    }
                    w.metered_usec = usage;
                }
            }
            (true, true) => {}
        }
        self.pods.insert(wd.clone(), w);
    }

    /// Report a waiting start if the pod is now known. Returns whether it
    /// stopped waiting.
    fn resolve(&mut self, w: &mut Watched) -> bool {
        if w.waiting.is_none() {
            return true;
        }
        let Some(info) = self.infos.get(&w.uid) else {
            return false;
        };
        let wait = w.waiting.take().expect("checked");
        if !info.metered {
            return true;
        }
        self.push(
            w,
            LifecycleKind::Start,
            wait.start_ms,
            wait.partial,
            wait.missed,
        );
        match wait.stop_ms {
            Some(at) => self.push(w, LifecycleKind::Stop, at, false, false),
            None => w.started = true,
        }
        true
    }

    fn resolve_all(&mut self) {
        let wds: Vec<WatchDescriptor> = self
            .pods
            .iter()
            .filter(|(_, w)| w.waiting.is_some())
            .map(|(wd, _)| wd.clone())
            .collect();
        for wd in wds {
            let mut w = self.pods.remove(&wd).expect("present");
            self.resolve(&mut w);
            self.pods.insert(wd, w);
        }
        let mut orphans = std::mem::take(&mut self.orphans);
        orphans.retain_mut(|w| {
            let done = self.resolve(w);
            if done {
                self.infos.remove(&w.uid);
            }
            !done
        });
        self.orphans = orphans;
    }

    /// Drop starts that waited too long for metadata.
    fn expire(&mut self, now: u64) {
        let late = |w: &Watched| {
            w.waiting
                .as_ref()
                .is_some_and(|x| now.saturating_sub(x.start_ms) > WAIT_MS)
        };
        for w in self.pods.values_mut().filter(|w| late(w)) {
            eprintln!(
                "mvmeter-agent: kata: no pod metadata for {} after {}s; not metering it",
                w.uid,
                WAIT_MS / 1000
            );
            w.waiting = None;
        }
        self.orphans.retain(|w| !late(w));
    }

    fn waiting(&self) -> bool {
        !self.orphans.is_empty() || self.pods.values().any(|w| w.waiting.is_some())
    }

    fn apply(&mut self, input: Input) -> io::Result<()> {
        match input {
            Input::Failed(e) => return Err(e),
            Input::Pod(PodUpdate::Upsert(info)) => {
                self.infos.insert(info.uid.clone(), *info);
                self.resolve_all();
            }
            Input::Pod(PodUpdate::Deleted(uid)) => {
                // Keep it while its cgroup is around; untrack drops it.
                if !self.pods.values().any(|w| w.uid == uid) {
                    self.infos.remove(&uid);
                }
            }
            Input::Fs(batch) => {
                for (wd, mask, name) in batch {
                    if let Some(parent) = self.parents.get(&wd).cloned() {
                        let Some(name) = name else { continue };
                        if !mask.contains(EventMask::ISDIR) {
                            continue;
                        }
                        if mask.contains(EventMask::CREATE) {
                            self.child_created(&parent, &name, false)?;
                        } else if mask.contains(EventMask::DELETE) {
                            let path = parent.join(&name);
                            self.untrack(&path);
                            if let Some(pwd) = self
                                .parents
                                .iter()
                                .find(|(_, p)| **p == path)
                                .map(|(wd, _)| wd.clone())
                            {
                                self.parents.remove(&pwd);
                            }
                        }
                    } else if mask.contains(EventMask::IGNORED) {
                        self.parents.remove(&wd);
                    } else if name.as_deref() == Some("cgroup.events") {
                        self.refresh(&wd, false);
                    }
                }
            }
        }
        Ok(())
    }
}

impl RuntimeAdapter for KataWatcher {
    fn name(&self) -> &'static str {
        "kata"
    }

    fn next_event(&mut self) -> io::Result<Option<LifecycleEvent>> {
        while self.pending.is_empty() {
            let input = if self.waiting() {
                match self.rx.recv_timeout(Duration::from_secs(1)) {
                    Ok(i) => Some(i),
                    Err(RecvTimeoutError::Timeout) => None,
                    Err(RecvTimeoutError::Disconnected) => return Ok(None),
                }
            } else {
                match self.rx.recv() {
                    Ok(i) => Some(i),
                    Err(_) => return Ok(None),
                }
            };
            if let Some(i) = input {
                self.apply(i)?;
            }
            self.expire(now_ms());
        }
        Ok(self.pending.pop_front())
    }
}

/// List the pods on `node`, classified by `policy`. Returns them with the
/// version to watch from.
pub fn list_pods(
    client: &Client,
    node: &str,
    policy: &PodPolicy,
) -> anyhow::Result<(Vec<PodInfo>, String)> {
    let (pods, version) = client.list_pods(node)?;
    let infos = pods
        .iter()
        .map(|p| policy.info(p, &mut |c| client.handler_of(c)))
        .collect();
    Ok((infos, version))
}

/// Keep `to` up to date with the pods on `node`, from `version` on: watch,
/// resume after the server's timeout, and list again when the version
/// expires or the connection fails. Returns when the watcher is gone.
pub fn spawn_pod_watch(
    client: Client,
    node: String,
    policy: PodPolicy,
    mut version: String,
    to: PodSender,
) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let mut backoff = Duration::from_secs(1);
        let mut alive = true;
        while alive {
            if version.is_empty() {
                match list_pods(&client, &node, &policy) {
                    Ok((infos, v)) => {
                        for i in infos {
                            alive &= to.send(PodUpdate::Upsert(Box::new(i)));
                        }
                        version = v;
                        backoff = Duration::from_secs(1);
                    }
                    Err(e) => {
                        eprintln!("mvmeter-agent: kata: {e:#}; retrying in {backoff:?}");
                        std::thread::sleep(backoff);
                        backoff = (backoff * 2).min(Duration::from_secs(30));
                        continue;
                    }
                }
            }
            let mut on_event = |ev: WatchEvent| {
                let u = match ev {
                    WatchEvent::Upsert(p) => {
                        PodUpdate::Upsert(Box::new(policy.info(&p, &mut |c| client.handler_of(c))))
                    }
                    WatchEvent::Deleted(p) => PodUpdate::Deleted(p.metadata.uid),
                };
                alive &= to.send(u);
            };
            match client.watch_pods(&node, &version, &mut on_event) {
                Ok(WatchEnd::Closed(v)) => version = v,
                Ok(WatchEnd::Expired) => version.clear(),
                Err(e) => {
                    eprintln!("mvmeter-agent: kata: pod watch: {e:#}; listing again");
                    std::thread::sleep(backoff);
                    backoff = (backoff * 2).min(Duration::from_secs(30));
                    version.clear();
                }
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pod_uids_from_cgroup_names() {
        let uid = "0f3c5a52-1c7e-4d0e-9a8e-3f1b2c4d5e6f";
        let us = uid.replace('-', "_");
        assert_eq!(
            pod_uid(&format!("kubepods-burstable-pod{us}.slice")).as_deref(),
            Some(uid)
        );
        assert_eq!(
            pod_uid(&format!("kubepods-besteffort-pod{us}.slice")).as_deref(),
            Some(uid)
        );
        assert_eq!(
            pod_uid(&format!("kubepods-pod{us}.slice")).as_deref(),
            Some(uid)
        );
        assert_eq!(pod_uid(&format!("pod{uid}")).as_deref(), Some(uid));
        assert_eq!(pod_uid("kubepods-burstable.slice"), None);
        assert_eq!(pod_uid("burstable"), None);
        assert_eq!(pod_uid("cri-containerd-abc.scope"), None);
        assert_eq!(pod_uid("podnotauid"), None);
    }
}
