//! cgroup v2 readers: CPU (`cpu.stat`), memory (`memory.peak`,
//! `memory.swap.peak`, `memory.events`) and block IO (`io.stat`).
//!
//! Only `cpu.stat` is required; it doubles as the "cgroup still exists"
//! check. Every other file is optional because its controller may not be
//! enabled in the parent's `cgroup.subtree_control`, or the kernel may be
//! too old to have it (`memory.peak` needs 5.19).

use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read, Seek, SeekFrom, Write},
    path::Path,
};

/// Counters from `cpu.stat`. Only `usage_usec` is guaranteed; the rest read
/// as zero when absent (e.g. `nr_throttled` without the `cpu` controller).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CpuStat {
    pub usage_usec: u64,
    pub user_usec: u64,
    pub system_usec: u64,
    pub nr_throttled: u64,
    pub throttled_usec: u64,
}

/// `cpu.stat`. Fails if the cgroup is gone.
pub fn cpu_stat(cgroup: &Path) -> io::Result<CpuStat> {
    let stat = fs::read_to_string(cgroup.join("cpu.stat"))?;
    let get = |k| keyed(&stat, k).unwrap_or(0);
    Ok(CpuStat {
        usage_usec: keyed(&stat, "usage_usec")
            .ok_or_else(|| invalid("usage_usec missing from cpu.stat"))?,
        user_usec: get("user_usec"),
        system_usec: get("system_usec"),
        nr_throttled: get("nr_throttled"),
        throttled_usec: get("throttled_usec"),
    })
}

/// Block IO from `io.stat`, summed over every device.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct IoStat {
    pub rbytes: u64,
    pub wbytes: u64,
    pub rios: u64,
    pub wios: u64,
}

/// `io.stat`, or zeros if the `io` controller is not enabled.
///
/// Firecracker drives are files on the host, so this is the IO the VMM
/// process did on the guest's behalf. Buffered writes are charged when the
/// page cache writes them back, which can land in a later interval.
pub fn io_stat(cgroup: &Path) -> IoStat {
    let Ok(text) = fs::read_to_string(cgroup.join("io.stat")) else {
        return IoStat::default();
    };
    parse_io_stat(&text)
}

fn parse_io_stat(text: &str) -> IoStat {
    let mut total = IoStat::default();
    // "<major>:<minor> rbytes=N wbytes=N rios=N wios=N dbytes=N dios=N"
    for field in text.lines().flat_map(|l| l.split_whitespace().skip(1)) {
        let Some((k, v)) = field.split_once('=') else {
            continue;
        };
        let Ok(v) = v.parse::<u64>() else { continue };
        match k {
            "rbytes" => total.rbytes += v,
            "wbytes" => total.wbytes += v,
            "rios" => total.rios += v,
            "wios" => total.wios += v,
            _ => {}
        }
    }
    total
}

/// `oom_kill` from `memory.events`, if the memory controller is on.
pub fn oom_kills(cgroup: &Path) -> Option<u64> {
    keyed(
        &fs::read_to_string(cgroup.join("memory.events")).ok()?,
        "oom_kill",
    )
}

/// A `memory.peak` or `memory.swap.peak` file held open for one interval.
///
/// Since Linux 6.12, writing to the file resets the peak seen through that
/// file descriptor only, without touching other readers. That turns a
/// lifetime high-water mark into a per-interval one, which matters as soon
/// as a sandbox has more than one interval (pause, resume, snapshot). On
/// older kernels, and on anything that is not cgroupfs, the reader falls back
/// to the lifetime value and [`PeakReader::per_interval`] is false.
pub struct PeakReader {
    file: File,
    per_interval: bool,
}

impl PeakReader {
    pub fn open(path: &Path) -> io::Result<Self> {
        if is_cgroup2(path) {
            if let Ok(mut file) = OpenOptions::new().read(true).write(true).open(path) {
                if file.write_all(b"reset\n").is_ok() {
                    return Ok(Self {
                        file,
                        per_interval: true,
                    });
                }
            }
        }
        Ok(Self {
            file: File::open(path)?,
            per_interval: false,
        })
    }

    /// Peak since [`PeakReader::open`] if `per_interval`, else lifetime peak.
    pub fn read(&mut self) -> io::Result<u64> {
        let mut s = String::new();
        self.file.seek(SeekFrom::Start(0))?;
        self.file.read_to_string(&mut s)?;
        s.trim().parse().map_err(|_| invalid("not an integer"))
    }

    pub fn per_interval(&self) -> bool {
        self.per_interval
    }
}

fn is_cgroup2(path: &Path) -> bool {
    use std::{ffi::CString, os::unix::ffi::OsStrExt};
    const CGROUP2_SUPER_MAGIC: i64 = 0x6367_7270;
    let Ok(c) = CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    let mut st: libc::statfs = unsafe { std::mem::zeroed() };
    // SAFETY: `c` is a valid C string and `st` a writable statfs.
    let rc = unsafe { libc::statfs(c.as_ptr(), &mut st) };
    #[allow(clippy::unnecessary_cast)]
    let magic = st.f_type as i64;
    rc == 0 && magic == CGROUP2_SUPER_MAGIC
}

/// `usage_usec` from `cpu.stat`.
pub fn cpu_usage_usec(cgroup: &Path) -> io::Result<u64> {
    cpu_stat(cgroup).map(|s| s.usage_usec)
}

/// Value of `memory.peak` (lifetime high-water mark of the cgroup).
pub fn memory_peak_bytes(cgroup: &Path) -> io::Result<u64> {
    read_u64(&cgroup.join("memory.peak"))
}

/// `populated` from `cgroup.events`: true while any process lives in it.
pub fn populated(cgroup: &Path) -> io::Result<bool> {
    let events = fs::read_to_string(cgroup.join("cgroup.events"))?;
    keyed(&events, "populated")
        .map(|v| v == 1)
        .ok_or_else(|| invalid("populated missing from cgroup.events"))
}

/// `frozen` from `cgroup.events`: true once `cgroup.freeze` has stopped
/// every task in the cgroup. Missing on kernels without the v2 freezer.
pub fn frozen(cgroup: &Path) -> io::Result<bool> {
    let events = fs::read_to_string(cgroup.join("cgroup.events"))?;
    Ok(keyed(&events, "frozen") == Some(1))
}

/// vCPUs implied by `cpu.max` (`quota period`), rounded up. `None` if unlimited.
pub fn cpu_max_vcpus(cgroup: &Path) -> Option<u32> {
    let raw = fs::read_to_string(cgroup.join("cpu.max")).ok()?;
    let mut it = raw.split_whitespace();
    let quota: f64 = it.next()?.parse().ok()?;
    let period: f64 = it.next()?.parse().ok()?;
    (period > 0.0).then(|| (quota / period).ceil() as u32)
}

/// `memory.max` in bytes. `None` if unlimited.
pub fn memory_max_bytes(cgroup: &Path) -> Option<u64> {
    read_u64(&cgroup.join("memory.max")).ok()
}

fn read_u64(path: &Path) -> io::Result<u64> {
    fs::read_to_string(path)?
        .trim()
        .parse()
        .map_err(|_| invalid("not an integer"))
}

fn keyed(text: &str, key: &str) -> Option<u64> {
    text.lines().find_map(|l| {
        let (k, v) = l.split_once(' ')?;
        (k == key).then(|| v.trim().parse().ok())?
    })
}

fn invalid(msg: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_keyed_files() {
        let stat = "usage_usec 18400000\nuser_usec 12000000\nsystem_usec 6400000\n";
        assert_eq!(keyed(stat, "usage_usec"), Some(18_400_000));
        assert_eq!(keyed("populated 1\nfrozen 0\n", "populated"), Some(1));
        assert_eq!(keyed("populated 1\n", "frozen"), None);
    }

    #[test]
    fn reads_full_cpu_stat() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join("cpu.stat"),
            "usage_usec 900\nuser_usec 600\nsystem_usec 300\nnr_periods 10\n\
             nr_throttled 4\nthrottled_usec 120\n",
        )
        .unwrap();
        let s = cpu_stat(dir.path()).unwrap();
        assert_eq!(
            s,
            CpuStat {
                usage_usec: 900,
                user_usec: 600,
                system_usec: 300,
                nr_throttled: 4,
                throttled_usec: 120,
            }
        );
        // Without the cpu controller only the base keys exist.
        fs::write(dir.path().join("cpu.stat"), "usage_usec 5\n").unwrap();
        assert_eq!(cpu_stat(dir.path()).unwrap().throttled_usec, 0);
    }

    #[test]
    fn sums_io_stat_over_devices() {
        let text = "253:0 rbytes=4096 wbytes=8192 rios=1 wios=2 dbytes=0 dios=0\n\
                    259:1 rbytes=100 wbytes=0 rios=3 wios=0 dbytes=0 dios=0\n";
        assert_eq!(
            parse_io_stat(text),
            IoStat {
                rbytes: 4196,
                wbytes: 8192,
                rios: 4,
                wios: 2,
            }
        );
        assert_eq!(parse_io_stat(""), IoStat::default());
    }

    #[test]
    fn reads_oom_kills() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(oom_kills(dir.path()), None);
        fs::write(
            dir.path().join("memory.events"),
            "low 0\nhigh 0\nmax 3\noom 1\noom_kill 1\noom_group_kill 0\n",
        )
        .unwrap();
        assert_eq!(oom_kills(dir.path()), Some(1));
    }

    #[test]
    fn peak_reader_falls_back_to_lifetime_off_cgroupfs() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("memory.peak");
        fs::write(&p, "4096\n").unwrap();
        let mut r = PeakReader::open(&p).unwrap();
        assert!(!r.per_interval());
        assert_eq!(r.read().unwrap(), 4096);
        // Re-reads go through the same fd.
        fs::write(&p, "8192\n").unwrap();
        assert_eq!(r.read().unwrap(), 8192);
        // The fake file was not overwritten with "reset".
        assert_eq!(fs::read_to_string(&p).unwrap(), "8192\n");
    }

    #[test]
    fn reads_cpu_max_as_vcpus() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("cpu.max"), "150000 100000\n").unwrap();
        assert_eq!(cpu_max_vcpus(dir.path()), Some(2));
        fs::write(dir.path().join("cpu.max"), "max 100000\n").unwrap();
        assert_eq!(cpu_max_vcpus(dir.path()), None);
    }
}
