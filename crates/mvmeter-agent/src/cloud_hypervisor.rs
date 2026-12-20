//! Cloud Hypervisor adapter: follows each VMM's `--event-monitor` file.
//!
//! Start every VMM with `--event-monitor path=<dir>/<sandbox_id>.events`. Cloud
//! Hypervisor writes a pretty-printed JSON object per event, separated by
//! blank lines, and the agent reads each one as it lands (inotify, no
//! polling). The mapping is:
//!
//! | Cloud Hypervisor event | Lifecycle |
//! | --- | --- |
//! | `vm.booting` | `Start` |
//! | `vm.paused` | `Pause` |
//! | `vm.resumed` | `Resume` |
//! | `vm.snapshotted` | `Snapshot` |
//! | `vm.restored` | `Start` then `Pause` (a restored VM waits for resume) |
//! | `vm.shutdown`, `vm.deleted`, `vmm.shutdown` | `Stop` |
//!
//! Event timestamps are offsets from VMM start. The adapter anchors them to
//! wall-clock time with the file's mtime, which is the time of the last write.
//!
//! Cloud Hypervisor does not create cgroups itself, so the orchestrator must
//! put each VMM in `<cgroup_root>/<sandbox_id>`; that is where the collector
//! reads CPU and memory.

use std::{
    collections::{HashMap, VecDeque},
    ffi::OsStr,
    fs,
    io::{self, Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    time::UNIX_EPOCH,
};

use inotify::{EventMask, Inotify, WatchDescriptor, WatchMask};
use serde::Deserialize;

use crate::{
    adapter::{LifecycleEvent, LifecycleKind, RuntimeAdapter},
    now_ms,
};

pub const DEFAULT_EVENTS_DIR: &str = "/run/mvmeter/cloud-hypervisor";
pub const DEFAULT_CGROUP_ROOT: &str = "/sys/fs/cgroup/cloud-hypervisor";
const SUFFIX: &str = ".events";

#[derive(Debug, Deserialize)]
struct Timestamp {
    secs: u64,
    nanos: u32,
}

#[derive(Debug, Deserialize)]
struct RawEvent {
    timestamp: Timestamp,
    source: String,
    event: String,
}

impl RawEvent {
    fn offset_ms(&self) -> u64 {
        self.timestamp.secs * 1000 + u64::from(self.timestamp.nanos) / 1_000_000
    }
}

/// What the VM is doing, as far as the event stream has told us.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum VmState {
    Off,
    Running,
    Paused,
    Snapshotted,
}

/// Map one event to a lifecycle transition given the current state.
fn transition(state: VmState, source: &str, event: &str) -> Option<(LifecycleKind, VmState)> {
    use LifecycleKind::*;
    match (source, event, state) {
        ("vm", "booting", VmState::Off) => Some((Start, VmState::Running)),
        ("vm", "restored", VmState::Off) => Some((Start, VmState::Paused)),
        ("vm", "restored", _) => Some((Restore, VmState::Paused)),
        ("vm", "paused", VmState::Running) => Some((Pause, VmState::Paused)),
        ("vm", "resumed", VmState::Paused | VmState::Snapshotted) => {
            Some((Resume, VmState::Running))
        }
        ("vm", "snapshotted", VmState::Running | VmState::Paused) => {
            Some((Snapshot, VmState::Snapshotted))
        }
        ("vm" | "vmm", "shutdown", s) | ("vm", "deleted", s) if s != VmState::Off => {
            Some((Stop, VmState::Off))
        }
        _ => None,
    }
}

struct Followed {
    id: String,
    path: PathBuf,
    offset: u64,
    partial: Vec<u8>,
    state: VmState,
    /// Wall-clock time of the VMM's start, fixed on the first read.
    anchor_ms: Option<u64>,
}

pub struct EventMonitorWatcher {
    dir: PathBuf,
    cgroup_root: PathBuf,
    inotify: Inotify,
    dir_wd: WatchDescriptor,
    files: HashMap<WatchDescriptor, Followed>,
    by_id: HashMap<String, WatchDescriptor>,
    pending: VecDeque<LifecycleEvent>,
    buf: Vec<u8>,
}

impl EventMonitorWatcher {
    /// Follow every `*.events` file in `dir`. VMs that are running when the
    /// agent starts are reported with `partial_start`; finished ones are
    /// treated as already metered.
    pub fn new(dir: impl Into<PathBuf>, cgroup_root: impl Into<PathBuf>) -> io::Result<Self> {
        let dir = dir.into();
        let inotify = Inotify::init()?;
        let dir_wd = inotify.watches().add(
            &dir,
            WatchMask::CREATE | WatchMask::DELETE | WatchMask::MOVED_TO | WatchMask::ONLYDIR,
        )?;
        let mut w = Self {
            dir,
            cgroup_root: cgroup_root.into(),
            inotify,
            dir_wd,
            files: HashMap::new(),
            by_id: HashMap::new(),
            pending: VecDeque::new(),
            buf: vec![0; 64 * 1024],
        };
        let mut existing: Vec<String> = fs::read_dir(&w.dir)?
            .filter_map(|e| e.ok())
            .filter_map(|e| e.file_name().to_str().map(String::from))
            .filter(|n| n.ends_with(SUFFIX))
            .collect();
        existing.sort();
        for name in existing {
            w.follow(&name, true)?;
        }
        Ok(w)
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn follow(&mut self, file_name: &str, initial_scan: bool) -> io::Result<()> {
        let Some(id) = file_name.strip_suffix(SUFFIX).filter(|s| !s.is_empty()) else {
            return Ok(());
        };
        if self.by_id.contains_key(id) {
            return Ok(());
        }
        let path = self.dir.join(file_name);
        let wd = match self.inotify.watches().add(&path, WatchMask::MODIFY) {
            Ok(wd) => wd,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e),
        };
        self.by_id.insert(id.to_string(), wd.clone());
        self.files.insert(
            wd.clone(),
            Followed {
                id: id.to_string(),
                path,
                offset: 0,
                partial: Vec::new(),
                state: VmState::Off,
                anchor_ms: None,
            },
        );
        self.read_new(&wd, initial_scan);
        Ok(())
    }

    fn unfollow(&mut self, file_name: &str) {
        let Some(id) = file_name.strip_suffix(SUFFIX) else {
            return;
        };
        let Some(wd) = self.by_id.remove(id) else {
            return;
        };
        let _ = self.inotify.watches().remove(wd.clone());
        if let Some(f) = self.files.remove(&wd) {
            if f.state != VmState::Off {
                // The file went away under a live VM: close what we have.
                let cgroup_path = self.cgroup_root.join(&f.id);
                self.pending.push_back(LifecycleEvent {
                    sandbox_id: f.id,
                    kind: LifecycleKind::Stop,
                    at_ms: now_ms(),
                    cgroup_path,
                    partial_start: false,
                    missed_start: false,
                    meta: None,
                    snapshot: None,
                });
            }
        }
    }

    /// Read whatever was appended since the last look and queue transitions.
    fn read_new(&mut self, wd: &WatchDescriptor, initial_scan: bool) {
        let Some(f) = self.files.get_mut(wd) else {
            return;
        };
        let Ok(mut file) = fs::File::open(&f.path) else {
            return;
        };
        let Ok(meta) = file.metadata() else {
            return;
        };
        if meta.len() < f.offset {
            // Cloud Hypervisor truncates the file when a new VMM opens it.
            f.offset = 0;
            f.partial.clear();
            f.state = VmState::Off;
            f.anchor_ms = None;
        }
        if file.seek(SeekFrom::Start(f.offset)).is_err() {
            return;
        }
        let mut fresh = Vec::new();
        let Ok(n) = file.read_to_end(&mut fresh) else {
            return;
        };
        f.offset += n as u64;
        f.partial.extend_from_slice(&fresh);

        let mut events = Vec::new();
        let mut stream = serde_json::Deserializer::from_slice(&f.partial).into_iter::<RawEvent>();
        let mut consumed = 0;
        loop {
            match stream.next() {
                Some(Ok(ev)) => {
                    consumed = stream.byte_offset();
                    events.push(ev);
                }
                // Incomplete object at the end: wait for the rest.
                Some(Err(e)) if e.is_eof() => break,
                Some(Err(e)) => {
                    eprintln!(
                        "mvmeter-agent: skipping unreadable event in {}: {e}",
                        f.path.display()
                    );
                    // Drop everything read so far and resync on the next write.
                    consumed = f.partial.len();
                    break;
                }
                None => break,
            }
        }
        f.partial.drain(..consumed);
        let Some(last) = events.last() else {
            return;
        };

        // Wall clock of the VMM's start, from the first write we see and its
        // offset. Kept for the file's lifetime so offsets stay consistent.
        let mtime_ms = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_millis() as u64)
            .unwrap_or_else(now_ms);
        let now = now_ms();
        let anchor = *f
            .anchor_ms
            .get_or_insert_with(|| mtime_ms.min(now).saturating_sub(last.offset_ms()));
        let cgroup_path = self.cgroup_root.join(&f.id);
        let before = f.state;

        for ev in &events {
            let Some((kind, next)) = transition(f.state, &ev.source, &ev.event) else {
                continue;
            };
            f.state = next;
            if initial_scan {
                continue;
            }
            let at_ms = (anchor + ev.offset_ms()).min(now);
            let mut kinds = vec![kind];
            if kind == LifecycleKind::Start && next == VmState::Paused {
                kinds.push(LifecycleKind::Pause);
            }
            for kind in kinds {
                self.pending.push_back(LifecycleEvent {
                    sandbox_id: f.id.clone(),
                    kind,
                    at_ms,
                    cgroup_path: cgroup_path.clone(),
                    partial_start: false,
                    missed_start: false,
                    meta: None,
                    snapshot: None,
                });
            }
        }

        if initial_scan && before == VmState::Off && f.state != VmState::Off {
            // Already running when the agent started: meter from now on.
            let base = LifecycleEvent {
                sandbox_id: f.id.clone(),
                kind: LifecycleKind::Start,
                at_ms: now,
                cgroup_path,
                partial_start: true,
                missed_start: false,
                meta: None,
                snapshot: None,
            };
            let follow_up = match f.state {
                VmState::Paused => Some(LifecycleKind::Pause),
                VmState::Snapshotted => Some(LifecycleKind::Snapshot),
                _ => None,
            };
            self.pending.push_back(base.clone());
            if let Some(kind) = follow_up {
                self.pending.push_back(LifecycleEvent {
                    kind,
                    partial_start: false,
                    ..base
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
            if wd == self.dir_wd {
                let Some(name) = name else { continue };
                if mask.intersects(EventMask::CREATE | EventMask::MOVED_TO) {
                    self.follow(&name, false)?;
                } else if mask.contains(EventMask::DELETE) {
                    self.unfollow(&name);
                }
            } else if mask.contains(EventMask::MODIFY) {
                self.read_new(&wd, false);
            }
        }
        Ok(())
    }
}

impl RuntimeAdapter for EventMonitorWatcher {
    fn name(&self) -> &'static str {
        "cloud-hypervisor"
    }

    fn next_event(&mut self) -> io::Result<Option<LifecycleEvent>> {
        while self.pending.is_empty() {
            self.pump()?;
        }
        Ok(self.pending.pop_front())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_the_vm_lifecycle() {
        use LifecycleKind::*;
        let mut s = VmState::Off;
        let mut seen = Vec::new();
        for (src, ev) in [
            ("vmm", "starting"),
            ("vm", "booting"),
            ("vm", "booted"),
            ("vm", "pausing"),
            ("vm", "paused"),
            ("vm", "snapshotting"),
            ("vm", "snapshotted"),
            ("vm", "resuming"),
            ("vm", "resumed"),
            ("vm", "shutdown"),
            ("vmm", "shutdown"),
        ] {
            if let Some((kind, next)) = transition(s, src, ev) {
                seen.push(kind);
                s = next;
            }
        }
        assert_eq!(seen, [Start, Pause, Snapshot, Resume, Stop]);
        assert_eq!(s, VmState::Off);
    }

    #[test]
    fn restore_into_a_fresh_vmm_starts_paused() {
        assert_eq!(
            transition(VmState::Off, "vm", "restored"),
            Some((LifecycleKind::Start, VmState::Paused))
        );
        assert_eq!(transition(VmState::Off, "vm", "paused"), None);
    }
}
