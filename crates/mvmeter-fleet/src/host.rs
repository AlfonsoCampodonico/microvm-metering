//! What a node knows about itself: CPUs, memory and boot time, read from
//! `/proc` and `/sys` so a container limit can't shrink the answer.

use std::{fs, io, path::Path};

/// Host capacity and boot time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Host {
    pub vcpus: u32,
    pub mem_bytes: u64,
    pub boot_ms: u64,
}

/// Read the host under `root` (`/` in production, a fixture dir in tests).
pub fn read(root: &Path) -> io::Result<Host> {
    let online = fs::read_to_string(root.join("sys/devices/system/cpu/online"))?;
    let meminfo = fs::read_to_string(root.join("proc/meminfo"))?;
    let stat = fs::read_to_string(root.join("proc/stat"))?;
    let bad = |what: &str| io::Error::new(io::ErrorKind::InvalidData, format!("no {what}"));
    Ok(Host {
        vcpus: parse_cpu_list(&online).ok_or_else(|| bad("cpu list"))?,
        mem_bytes: meminfo
            .lines()
            .find_map(|l| l.strip_prefix("MemTotal:"))
            .and_then(|v| v.trim().trim_end_matches("kB").trim().parse::<u64>().ok())
            .map(|kb| kb * 1024)
            .ok_or_else(|| bad("MemTotal"))?,
        boot_ms: stat
            .lines()
            .find_map(|l| l.strip_prefix("btime "))
            .and_then(|v| v.trim().parse::<u64>().ok())
            .map(|s| s * 1000)
            .ok_or_else(|| bad("btime"))?,
    })
}

/// Count CPUs in a kernel CPU list such as `0-3,8,10-11`.
pub fn parse_cpu_list(s: &str) -> Option<u32> {
    let mut n = 0;
    for part in s.trim().split(',').filter(|p| !p.is_empty()) {
        n += match part.split_once('-') {
            Some((a, b)) => b.parse::<u32>().ok()?.checked_sub(a.parse().ok()?)? + 1,
            None => {
                part.parse::<u32>().ok()?;
                1
            }
        };
    }
    (n > 0).then_some(n)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cpu_lists() {
        assert_eq!(parse_cpu_list("0-3,8,10-11\n"), Some(7));
        assert_eq!(parse_cpu_list("0"), Some(1));
        assert_eq!(parse_cpu_list(""), None);
        assert_eq!(parse_cpu_list("3-1"), None);
    }

    #[test]
    fn reads_a_fake_host() {
        let d = tempfile::tempdir().unwrap();
        fs::create_dir_all(d.path().join("sys/devices/system/cpu")).unwrap();
        fs::create_dir_all(d.path().join("proc")).unwrap();
        fs::write(d.path().join("sys/devices/system/cpu/online"), "0-7\n").unwrap();
        fs::write(
            d.path().join("proc/meminfo"),
            "MemTotal:       32768000 kB\nMemFree: 1 kB\n",
        )
        .unwrap();
        fs::write(d.path().join("proc/stat"), "cpu 1 2 3\nbtime 1797000000\n").unwrap();
        let h = read(d.path()).unwrap();
        assert_eq!(h.vcpus, 8);
        assert_eq!(h.mem_bytes, 32_768_000 * 1024);
        assert_eq!(h.boot_ms, 1_797_000_000_000);
    }

    #[test]
    fn reads_this_host() {
        if Path::new("/proc/stat").exists() {
            let h = read(Path::new("/")).unwrap();
            assert!(h.vcpus > 0 && h.mem_bytes > 0 && h.boot_ms > 0);
        }
    }
}
