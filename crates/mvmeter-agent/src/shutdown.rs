//! SIGTERM and SIGINT as an ordinary event on the agent's feed.
//!
//! [`block`] blocks both signals in the calling thread; threads spawned
//! after it inherit the mask, so no adapter thread is ever interrupted.
//! [`spawn_waiter`] then waits for one with `sigwait` on its own thread and
//! sends [`Feed::Shutdown`], so the main loop stops between events, flushes
//! open intervals and writes the checkpoint. A second signal while that is
//! running is ignored; SIGKILL still kills (and loses the open intervals).

use std::{io, mem::MaybeUninit, sync::mpsc::Sender, thread};

use crate::adapter::Feed;

/// The signals that stop the agent gracefully.
pub struct Signals(libc::sigset_t);

/// Block SIGTERM and SIGINT in this thread and every thread it spawns
/// from now on. Call before spawning anything.
pub fn block() -> io::Result<Signals> {
    // SAFETY: sigemptyset initialises the set before it is read, and
    // pthread_sigmask only reads it.
    unsafe {
        let mut set = MaybeUninit::<libc::sigset_t>::uninit();
        libc::sigemptyset(set.as_mut_ptr());
        let mut set = set.assume_init();
        libc::sigaddset(&mut set, libc::SIGTERM);
        libc::sigaddset(&mut set, libc::SIGINT);
        let rc = libc::pthread_sigmask(libc::SIG_BLOCK, &set, std::ptr::null_mut());
        if rc != 0 {
            return Err(io::Error::from_raw_os_error(rc));
        }
        Ok(Signals(set))
    }
}

/// Wait for one of `signals` and send [`Feed::Shutdown`] with its number.
pub fn spawn_waiter(signals: Signals, tx: Sender<Feed>) {
    thread::spawn(move || {
        let mut sig: libc::c_int = 0;
        // SAFETY: the set was built by `block` and `sig` is a valid out-param.
        let rc = unsafe { libc::sigwait(&signals.0, &mut sig) };
        if rc == 0 {
            let _ = tx.send(Feed::Shutdown(sig));
        }
    });
}

/// Name of a signal number, for logs.
pub fn name(sig: i32) -> &'static str {
    match sig {
        libc::SIGTERM => "SIGTERM",
        libc::SIGINT => "SIGINT",
        _ => "signal",
    }
}
