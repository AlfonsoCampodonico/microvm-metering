//! Minimal cgroup v2 and netdev readers.

use std::{fs, io, path::Path};

/// `usage_usec` from `cpu.stat`.
pub fn cpu_usage_usec(cgroup: &Path) -> io::Result<u64> {
    let stat = fs::read_to_string(cgroup.join("cpu.stat"))?;
    keyed(&stat, "usage_usec").ok_or_else(|| invalid("usage_usec missing from cpu.stat"))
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

/// `(tx_bytes, rx_bytes)` of a network device under `sys_class_net`
/// (normally `/sys/class/net`).
pub fn netdev_bytes(sys_class_net: &Path, dev: &str) -> io::Result<(u64, u64)> {
    let stats = sys_class_net.join(dev).join("statistics");
    Ok((
        read_u64(&stats.join("tx_bytes"))?,
        read_u64(&stats.join("rx_bytes"))?,
    ))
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
    fn reads_cpu_max_as_vcpus() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("cpu.max"), "150000 100000\n").unwrap();
        assert_eq!(cpu_max_vcpus(dir.path()), Some(2));
        fs::write(dir.path().join("cpu.max"), "max 100000\n").unwrap();
        assert_eq!(cpu_max_vcpus(dir.path()), None);
    }
}
