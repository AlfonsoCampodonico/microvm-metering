//! Tap accounting against the real kernel: a real tap, a real network
//! namespace. Needs root and `/dev/net/tun`; skipped otherwise.

use std::{
    fs::{self, File, OpenOptions},
    io::{Read, Seek, SeekFrom, Write},
    os::fd::AsRawFd,
    path::Path,
    process::Command,
};

use mvmeter_agent::net::{open_net_dev_in, parse_net_dev, NetPaths, TapMeter};

fn privileged() -> bool {
    let ok = unsafe { libc::geteuid() } == 0 && Path::new("/dev/net/tun").exists();
    if !ok {
        eprintln!("skipping: needs root and /dev/net/tun");
    }
    ok
}

/// Create a tap owned by this process and bring it up.
fn make_tap(name: &str) -> File {
    let tun = OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/net/tun")
        .unwrap();
    let mut ifr: libc::ifreq = unsafe { std::mem::zeroed() };
    for (d, s) in ifr.ifr_name.iter_mut().zip(name.bytes()) {
        *d = s as libc::c_char;
    }
    ifr.ifr_ifru.ifru_flags = (libc::IFF_TAP | libc::IFF_NO_PI) as libc::c_short;
    // TUNSETIFF
    assert_eq!(
        unsafe { libc::ioctl(tun.as_raw_fd(), 0x400454ca, &ifr) },
        0,
        "TUNSETIFF: {}",
        std::io::Error::last_os_error()
    );
    let sock = unsafe { libc::socket(libc::AF_INET, libc::SOCK_DGRAM, 0) };
    ifr.ifr_ifru.ifru_flags = (libc::IFF_UP | libc::IFF_RUNNING) as libc::c_short;
    assert_eq!(unsafe { libc::ioctl(sock, libc::SIOCSIFFLAGS, &ifr) }, 0);
    unsafe { libc::close(sock) };
    tun
}

#[test]
fn discovers_tap_and_counts_guest_frames() {
    if !privileged() {
        return;
    }
    let name = format!("mvt{}", std::process::id() % 100_000);
    let mut tun = make_tap(&name);

    // A fake sandbox cgroup holding this test process.
    let cg = tempfile::tempdir().unwrap();
    fs::write(
        cg.path().join("cgroup.procs"),
        format!("{}\n", std::process::id()),
    )
    .unwrap();

    let mut meter = TapMeter::resolve(&NetPaths::default(), cg.path(), &[], None)
        .expect("tap discovered from fdinfo");
    assert_eq!(meter.devs(), std::slice::from_ref(&name));
    let before = meter.read().unwrap();

    // What the guest sends is a frame written to the tun fd: host-side rx.
    let mut frame = [0u8; 60];
    frame[..6].copy_from_slice(&[0xff; 6]);
    frame[6..12].copy_from_slice(&[0x02, 0, 0, 0, 0, 1]);
    frame[12..14].copy_from_slice(&[0x88, 0xb5]); // local experimental ethertype
    for _ in 0..3 {
        tun.write_all(&frame).unwrap();
    }
    let after = meter.read().unwrap();
    assert_eq!(after.rx_packets - before.rx_packets, 3);
    assert_eq!(after.rx_bytes - before.rx_bytes, 180);
}

#[test]
fn netns_file_outlives_the_last_process_in_it() {
    if !privileged() {
        return;
    }
    let mut child = Command::new("unshare")
        .args(["-n", "sleep", "30"])
        .spawn()
        .unwrap();
    // Wait until unshare has switched namespace and exec'd sleep.
    let ns = format!("/proc/{}/ns/net", child.id());
    let host = fs::read_link("/proc/self/ns/net").unwrap();
    for _ in 0..200 {
        if fs::read_link(&ns).map(|l| l != host).unwrap_or(false) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }

    let mut f = open_net_dev_in(Path::new(&ns)).unwrap();
    child.kill().unwrap();
    child.wait().unwrap();

    // The namespace has no process left, but the open file still reads it.
    let mut text = String::new();
    f.seek(SeekFrom::Start(0)).unwrap();
    f.read_to_string(&mut text).unwrap();
    assert!(parse_net_dev(&text, &["lo".into()]).is_some());
    assert!(!text.contains("eth0"), "should not see host interfaces");
}
