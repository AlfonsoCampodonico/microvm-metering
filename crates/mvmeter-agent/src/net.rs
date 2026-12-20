//! Per-VM network accounting from the host side of the guest's tap devices.
//!
//! Finding the taps:
//!
//! 1. Names listed in the identity sidecar (`tap`, `taps`). The orchestrator
//!    creates the taps, so it always knows them; this is the reliable path.
//! 2. Discovery: every process in the sandbox cgroup is checked for open
//!    `/dev/net/tun` descriptors, whose `/proc/<pid>/fdinfo/<fd>` names the
//!    interface (`iff: tap0`). Firecracker opens its taps when the network
//!    interface is configured, so discovery only succeeds once that happened.
//!
//! Reading the counters: a tap often lives in a per-VM network namespace
//! (jailer `--netns`), where `/sys/class/net` on the host cannot see it. The
//! meter therefore opens a `net/dev` file *inside* the namespace and keeps
//! it: either `/proc/<pid>/net/dev` of a process that owns a tap, or, for a
//! sidecar `netns` path, `/proc/thread-self/net/dev` from a short-lived
//! thread that `setns`'d into it. A `/proc/.../net/dev` file stays bound to
//! the namespace it was opened in and holds a reference on it, so it can
//! still be read after the VMM has exited, which is exactly when the final
//! counters are needed. Taps in the host namespace with no owning process
//! seen are read from `/sys/class/net/<dev>/statistics`.

use std::{
    fs::{self, File},
    io::{self, Read, Seek, SeekFrom},
    os::fd::AsRawFd,
    path::{Path, PathBuf},
};

/// Counters as seen from the host side of the tap: `rx` is what the guest
/// sent, `tx` what it received.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct NetCounters {
    pub rx_bytes: u64,
    pub rx_packets: u64,
    pub tx_bytes: u64,
    pub tx_packets: u64,
}

impl NetCounters {
    fn add(&mut self, o: NetCounters) {
        self.rx_bytes += o.rx_bytes;
        self.rx_packets += o.rx_packets;
        self.tx_bytes += o.tx_bytes;
        self.tx_packets += o.tx_packets;
    }
}

/// Where to look on this host. Overridable for tests.
#[derive(Debug, Clone)]
pub struct NetPaths {
    pub proc_root: PathBuf,
    pub sys_class_net: PathBuf,
}

impl Default for NetPaths {
    fn default() -> Self {
        Self {
            proc_root: PathBuf::from("/proc"),
            sys_class_net: PathBuf::from("/sys/class/net"),
        }
    }
}

enum Source {
    /// A `net/dev` file opened inside the tap's network namespace.
    NetDev(File),
    /// Host namespace through sysfs.
    Sysfs(PathBuf),
}

/// Reads the summed counters of one sandbox's taps.
pub struct TapMeter {
    devs: Vec<String>,
    source: Source,
}

impl TapMeter {
    /// Build a meter for a sandbox, or `None` if it has no known tap yet.
    ///
    /// `taps` and `netns` come from the identity sidecar; `cgroup` is
    /// searched for processes holding tun descriptors.
    pub fn resolve(
        paths: &NetPaths,
        cgroup: &Path,
        taps: &[String],
        netns: Option<&Path>,
    ) -> Option<Self> {
        let mut devs: Vec<String> = taps.to_vec();
        let mut netdev = netns.and_then(|ns| match open_net_dev_in(ns) {
            Ok(f) => Some(f),
            Err(e) => {
                eprintln!("mvmeter-agent: cannot enter netns {}: {e}", ns.display());
                None
            }
        });
        for pid in cgroup_pids(cgroup) {
            let found = tun_ifaces(&paths.proc_root, pid);
            if found.is_empty() {
                continue;
            }
            if netdev.is_none() {
                netdev = File::open(paths.proc_root.join(pid.to_string()).join("net/dev")).ok();
            }
            devs.extend(found);
        }
        devs.sort();
        devs.dedup();
        if devs.is_empty() {
            return None;
        }
        let source = match netdev {
            Some(f) => Source::NetDev(f),
            None => Source::Sysfs(paths.sys_class_net.clone()),
        };
        Some(Self { devs, source })
    }

    pub fn devs(&self) -> &[String] {
        &self.devs
    }

    /// Sum over all taps. `None` if none of them can be read.
    pub fn read(&mut self) -> Option<NetCounters> {
        match &mut self.source {
            Source::NetDev(f) => {
                let mut text = String::new();
                f.seek(SeekFrom::Start(0)).ok()?;
                f.read_to_string(&mut text).ok()?;
                parse_net_dev(&text, &self.devs)
            }
            Source::Sysfs(root) => {
                let mut total = NetCounters::default();
                let mut any = false;
                for dev in &self.devs {
                    if let Some(c) = sysfs_counters(root, dev) {
                        total.add(c);
                        any = true;
                    }
                }
                any.then_some(total)
            }
        }
    }
}

/// Sum the rows of `devs` in a `/proc/net/dev` table. `None` if none match.
pub fn parse_net_dev(text: &str, devs: &[String]) -> Option<NetCounters> {
    let mut total = NetCounters::default();
    let mut any = false;
    for line in text.lines().skip(2) {
        let Some((name, rest)) = line.split_once(':') else {
            continue;
        };
        if !devs.iter().any(|d| d == name.trim()) {
            continue;
        }
        // rx: bytes packets errs drop fifo frame compressed multicast
        // tx: bytes packets errs drop fifo colls carrier compressed
        let f: Vec<u64> = rest
            .split_whitespace()
            .map(|v| v.parse().unwrap_or(0))
            .collect();
        if f.len() < 10 {
            continue;
        }
        total.add(NetCounters {
            rx_bytes: f[0],
            rx_packets: f[1],
            tx_bytes: f[8],
            tx_packets: f[9],
        });
        any = true;
    }
    any.then_some(total)
}

fn sysfs_counters(root: &Path, dev: &str) -> Option<NetCounters> {
    let stats = root.join(dev).join("statistics");
    let read =
        |f: &str| -> Option<u64> { fs::read_to_string(stats.join(f)).ok()?.trim().parse().ok() };
    Some(NetCounters {
        rx_bytes: read("rx_bytes")?,
        tx_bytes: read("tx_bytes")?,
        rx_packets: read("rx_packets").unwrap_or(0),
        tx_packets: read("tx_packets").unwrap_or(0),
    })
}

/// PIDs in `cgroup.procs`.
pub fn cgroup_pids(cgroup: &Path) -> Vec<u32> {
    fs::read_to_string(cgroup.join("cgroup.procs"))
        .map(|s| s.lines().filter_map(|l| l.trim().parse().ok()).collect())
        .unwrap_or_default()
}

/// Interfaces behind the `/dev/net/tun` descriptors `pid` holds.
pub fn tun_ifaces(proc_root: &Path, pid: u32) -> Vec<String> {
    let base = proc_root.join(pid.to_string());
    let Ok(fds) = fs::read_dir(base.join("fd")) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for fd in fds.flatten() {
        let is_tun = fs::read_link(fd.path())
            .map(|t| t == Path::new("/dev/net/tun"))
            .unwrap_or(false);
        if !is_tun {
            continue;
        }
        let Ok(info) = fs::read_to_string(base.join("fdinfo").join(fd.file_name())) else {
            continue;
        };
        if let Some(name) = info
            .lines()
            .find_map(|l| l.strip_prefix("iff:"))
            .map(str::trim)
            .filter(|n| !n.is_empty())
        {
            out.push(name.to_string());
        }
    }
    out
}

/// Open `net/dev` inside the network namespace at `netns` (e.g.
/// `/var/run/netns/<id>`). Needs `CAP_SYS_ADMIN`. Only a throwaway thread
/// switches namespace; the agent's own threads stay where they are.
pub fn open_net_dev_in(netns: &Path) -> io::Result<File> {
    let ns = File::open(netns)?;
    std::thread::scope(|s| {
        s.spawn(|| {
            // SAFETY: plain syscall on a descriptor we own; affects only
            // this thread, which exits right after.
            if unsafe { libc::setns(ns.as_raw_fd(), libc::CLONE_NEWNET) } != 0 {
                return Err(io::Error::last_os_error());
            }
            File::open("/proc/thread-self/net/dev")
        })
        .join()
        .unwrap_or_else(|_| Err(io::Error::other("netns thread panicked")))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const NET_DEV: &str = "\
Inter-|   Receive                                                |  Transmit
 face |bytes    packets errs drop fifo frame compressed multicast|bytes    packets errs drop fifo colls carrier compressed
    lo:     100       1    0    0    0     0          0         0      100       1    0    0    0     0       0          0
tap-a:    5000      10    0    0    0     0          0         0    70000      50    0    0    0     0       0          0
tap-b:     500       2    0    0    0     0          0         0      700       3    0    0    0     0       0          0
";

    #[test]
    fn sums_listed_devices_from_net_dev() {
        let c = parse_net_dev(NET_DEV, &["tap-a".into(), "tap-b".into()]).unwrap();
        assert_eq!(
            c,
            NetCounters {
                rx_bytes: 5500,
                rx_packets: 12,
                tx_bytes: 70700,
                tx_packets: 53,
            }
        );
        assert!(parse_net_dev(NET_DEV, &["tap-z".into()]).is_none());
    }

    #[test]
    fn discovers_taps_from_fdinfo() {
        let proc_root = tempfile::tempdir().unwrap();
        let cg = tempfile::tempdir().unwrap();
        let pid = proc_root.path().join("4242");
        fs::create_dir_all(pid.join("fd")).unwrap();
        fs::create_dir_all(pid.join("fdinfo")).unwrap();
        std::os::unix::fs::symlink("/dev/net/tun", pid.join("fd/7")).unwrap();
        std::os::unix::fs::symlink("/dev/null", pid.join("fd/0")).unwrap();
        fs::write(pid.join("fdinfo/7"), "pos:\t0\nflags:\t02\niff:\ttap-a\n").unwrap();
        fs::write(pid.join("fdinfo/0"), "pos:\t0\n").unwrap();
        fs::create_dir_all(pid.join("net")).unwrap();
        fs::write(pid.join("net/dev"), NET_DEV).unwrap();
        fs::write(cg.path().join("cgroup.procs"), "4242\n").unwrap();

        assert_eq!(
            tun_ifaces(proc_root.path(), 4242),
            vec!["tap-a".to_string()]
        );

        let paths = NetPaths {
            proc_root: proc_root.path().into(),
            sys_class_net: "/nonexistent".into(),
        };
        let mut m = TapMeter::resolve(&paths, cg.path(), &[], None).unwrap();
        assert_eq!(m.devs(), ["tap-a".to_string()]);
        assert_eq!(m.read().unwrap().tx_bytes, 70000);
    }

    #[test]
    fn sidecar_taps_without_process_use_sysfs() {
        let sys = tempfile::tempdir().unwrap();
        let cg = tempfile::tempdir().unwrap();
        let stats = sys.path().join("tap-x/statistics");
        fs::create_dir_all(&stats).unwrap();
        for (f, v) in [("rx_bytes", 10), ("tx_bytes", 20), ("rx_packets", 1)] {
            fs::write(stats.join(f), format!("{v}\n")).unwrap();
        }
        let paths = NetPaths {
            proc_root: "/nonexistent".into(),
            sys_class_net: sys.path().into(),
        };
        let mut m = TapMeter::resolve(&paths, cg.path(), &["tap-x".into()], None).unwrap();
        let c = m.read().unwrap();
        assert_eq!(
            (c.rx_bytes, c.tx_bytes, c.rx_packets, c.tx_packets),
            (10, 20, 1, 0)
        );
        assert!(TapMeter::resolve(&paths, cg.path(), &[], None).is_none());
    }
}
