//! Firecracker adapter: watches the jailer's cgroup v2 tree with inotify.
//!
//! With `--cgroup-version 2` the jailer creates one cgroup per microVM at
//! `/sys/fs/cgroup/<parent-cgroup>/<id>` (the parent defaults to the
//! executable name, `firecracker`). The kernel flips `populated` in that
//! cgroup's `cgroup.events` when the first process enters and when the last
//! one leaves, and raises an inotify modify event each time. That gives exact
//! start and stop times without polling, and the cgroup directory is still
//! there at stop time, so the final `cpu.stat` read is complete.
//!
//! Pausing through the cgroup freezer (`echo 1 > cgroup.freeze`) flips
//! `frozen` in the same file, so it is reported as `Pause` and `Resume` too.
//! Pausing through the Firecracker API socket (`PATCH /vm`) leaves cgroups
//! untouched and needs a separate event source.

use std::{
    collections::{HashMap, VecDeque},
    ffi::OsStr,
    fs, io,
    path::{Path, PathBuf},
};

use inotify::{EventMask, Inotify, WatchDescriptor, WatchMask};

use crate::{
    adapter::{LifecycleEvent, LifecycleKind, RuntimeAdapter},
    cgroup,
    checkpoint::{inode, Counters},
    now_ms,
};

pub const DEFAULT_CGROUP_ROOT: &str = "/sys/fs/cgroup/firecracker";

struct Watched {
    id: String,
    path: PathBuf,
    /// Tells a cgroup recreated under the same name from this one.
    ino: Option<u64>,
    running: bool,
    /// The cgroup freezer has stopped every task (reported as a pause).
    frozen: bool,
    /// Counters already accounted for by a closed interval.
    metered: Counters,
}

pub struct CgroupWatcher {
    root: PathBuf,
    inotify: Inotify,
    root_wd: WatchDescriptor,
    sandboxes: HashMap<WatchDescriptor, Watched>,
    by_id: HashMap<String, WatchDescriptor>,
    pending: VecDeque<LifecycleEvent>,
    buf: Vec<u8>,
}

impl CgroupWatcher {
    /// Start watching `root`. Sandboxes already running are reported as
    /// `Start` events with `partial_start` set.
    pub fn new(root: impl Into<PathBuf>) -> io::Result<Self> {
        let root = root.into();
        let inotify = Inotify::init()?;
        let root_wd = inotify.watches().add(
            &root,
            WatchMask::CREATE | WatchMask::DELETE | WatchMask::ONLYDIR,
        )?;
        let mut w = Self {
            root,
            inotify,
            root_wd,
            sandboxes: HashMap::new(),
            by_id: HashMap::new(),
            pending: VecDeque::new(),
            buf: vec![0; 64 * 1024],
        };
        for id in w.children()? {
            w.track(&id, true)?;
        }
        Ok(w)
    }

    fn children(&self) -> io::Result<Vec<String>> {
        let mut out: Vec<String> = fs::read_dir(&self.root)?
            .filter_map(|e| e.ok())
            .filter(|e| e.file_type().map(|t| t.is_dir()).unwrap_or(false))
            .filter_map(|e| e.file_name().to_str().map(String::from))
            .collect();
        out.sort();
        Ok(out)
    }

    /// The kernel dropped events (its queue was full): compare everything
    /// with what is there now.
    pub fn rescan(&mut self) -> io::Result<()> {
        eprintln!("mvmeter-agent: firecracker: inotify queue overflowed; rescanning");
        let gone: Vec<String> = self
            .sandboxes
            .values()
            .filter(|w| inode(&w.path).is_none() || inode(&w.path) != w.ino)
            .map(|w| w.id.clone())
            .collect();
        for id in gone {
            // Closed first, so a recreated one starts after it.
            self.untrack(&id);
        }
        let known: Vec<WatchDescriptor> = self.sandboxes.keys().cloned().collect();
        for wd in known {
            self.refresh(&wd, false);
        }
        for id in self.children()? {
            let seen = self.pending.len();
            self.track(&id, false)?;
            // One that is running began some time before now.
            for ev in self.pending.iter_mut().skip(seen) {
                ev.partial_start |= ev.kind == LifecycleKind::Start && !ev.missed_start;
            }
        }
        Ok(())
    }

    /// Watch a sandbox cgroup and emit `Start` if it is already populated.
    fn track(&mut self, id: &str, partial: bool) -> io::Result<()> {
        if self.by_id.contains_key(id) {
            return Ok(());
        }
        let path = self.root.join(id);
        // Watching the directory (not the file) also covers runtimes, and
        // tests, where cgroup.events appears a moment after the directory.
        let wd = match self.inotify.watches().add(
            &path,
            WatchMask::MODIFY | WatchMask::CREATE | WatchMask::ONLYDIR,
        ) {
            Ok(wd) => wd,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e),
        };
        self.by_id.insert(id.to_string(), wd.clone());
        self.sandboxes.insert(
            wd.clone(),
            Watched {
                id: id.to_string(),
                ino: inode(&path),
                path,
                running: false,
                frozen: false,
                metered: Counters::default(),
            },
        );
        self.refresh(&wd, partial);
        Ok(())
    }

    /// Re-read `populated` and queue a start or stop on change.
    ///
    /// `initial_scan` is true for cgroups that existed before the agent
    /// started: a running one becomes a partial start, and an empty one is
    /// treated as already metered so restarts never double count.
    fn refresh(&mut self, wd: &WatchDescriptor, initial_scan: bool) {
        let Some(w) = self.sandboxes.get_mut(wd) else {
            return;
        };
        let Ok(populated) = cgroup::populated(&w.path) else {
            return;
        };
        let frozen = populated && cgroup::frozen(&w.path).unwrap_or(false);
        let event = |kind, partial_start, missed_start| LifecycleEvent {
            sandbox_id: w.id.clone(),
            kind,
            at_ms: now_ms(),
            cgroup_path: w.path.clone(),
            partial_start,
            missed_start,
            meta: None,
            snapshot: None,
            counted: None,
        };
        match (w.running, populated) {
            (false, true) => {
                self.pending
                    .push_back(event(LifecycleKind::Start, initial_scan, false));
                if frozen {
                    self.pending
                        .push_back(event(LifecycleKind::Pause, false, false));
                }
                w.running = true;
                w.frozen = frozen;
            }
            (true, false) => {
                self.pending
                    .push_back(event(LifecycleKind::Stop, false, false));
                w.running = false;
                w.frozen = false;
                w.metered = Counters::of_cgroup(&w.path).unwrap_or(w.metered);
            }
            (false, false) => {
                // A run that started and ended between two looks (or before
                // the watch existed). Meter it rather than drop it.
                let usage = Counters::of_cgroup(&w.path).unwrap_or_default();
                if usage.cpu_usage_usec > w.metered.cpu_usage_usec {
                    if !initial_scan {
                        self.pending.push_back(LifecycleEvent {
                            counted: Some(Box::new(w.metered)),
                            ..event(LifecycleKind::Start, false, true)
                        });
                        self.pending
                            .push_back(event(LifecycleKind::Stop, false, false));
                    }
                    w.metered = usage;
                }
            }
            (true, true) => {
                if frozen != w.frozen {
                    let kind = if frozen {
                        LifecycleKind::Pause
                    } else {
                        LifecycleKind::Resume
                    };
                    self.pending.push_back(event(kind, false, false));
                    w.frozen = frozen;
                }
            }
        }
    }

    fn untrack(&mut self, id: &str) {
        let Some(wd) = self.by_id.remove(id) else {
            return;
        };
        // The kernel drops the watch itself when the directory goes away.
        let _ = self.inotify.watches().remove(wd.clone());
        if let Some(w) = self.sandboxes.remove(&wd) {
            if w.running {
                self.pending.push_back(LifecycleEvent {
                    sandbox_id: w.id,
                    kind: LifecycleKind::Stop,
                    at_ms: now_ms(),
                    cgroup_path: w.path,
                    partial_start: false,
                    missed_start: false,
                    meta: None,
                    snapshot: None,
                    counted: None,
                });
            }
        }
    }

    fn pump(&mut self) -> io::Result<()> {
        let mut buf = std::mem::take(&mut self.buf);
        let events: Vec<(WatchDescriptor, EventMask, Option<String>)> = self
            .inotify
            .read_events_blocking(&mut buf)?
            .map(|e| {
                (
                    e.wd,
                    e.mask,
                    e.name.and_then(OsStr::to_str).map(String::from),
                )
            })
            .collect();
        self.buf = buf;
        for (wd, mask, name) in events {
            if mask.contains(EventMask::Q_OVERFLOW) {
                self.rescan()?;
                continue;
            }
            if wd == self.root_wd {
                let Some(name) = name else { continue };
                if !mask.contains(EventMask::ISDIR) {
                    continue;
                }
                if mask.contains(EventMask::CREATE) {
                    self.track(&name, false)?;
                } else if mask.contains(EventMask::DELETE) {
                    self.untrack(&name);
                }
            } else if name.as_deref() == Some("cgroup.events") {
                self.refresh(&wd, false);
            }
        }
        Ok(())
    }

    pub fn root(&self) -> &Path {
        &self.root
    }
}

impl RuntimeAdapter for CgroupWatcher {
    fn name(&self) -> &'static str {
        "firecracker"
    }

    fn next_event(&mut self) -> io::Result<Option<LifecycleEvent>> {
        while self.pending.is_empty() {
            self.pump()?;
        }
        Ok(self.pending.pop_front())
    }
}
