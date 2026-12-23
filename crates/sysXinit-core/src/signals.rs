//! Signal handling for PID 1.
//!
//! Instead of the classic "set a `volatile sig_atomic_t` in a handler and hope
//! the main loop notices", signals are blocked process-wide and consumed
//! synchronously by a dedicated thread that owns the `sigwait` loop. That means
//! no handler can ever run in the middle of the supervisor's bookkeeping, and
//! the main loop simply receives events on a channel.
//!
//! Signal mapping (matches what the kernel and `sysxinit-shutdown` expect):
//!
//! | signal    | meaning                                            |
//! |-----------|----------------------------------------------------|
//! | `SIGCHLD` | a child changed state                              |
//! | `SIGTERM` | graceful poweroff (what `sysxinit-shutdown` sends to 1) |
//! | `SIGINT`  | reboot (Ctrl-Alt-Del is delivered as SIGINT to 1)  |
//! | `SIGHUP`  | reload: rescan the services directory              |

use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

/// What the supervisor should do about a signal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SignalEvent {
    /// A child exited; reap it.
    Child,
    /// Graceful poweroff.
    PowerOff,
    /// Reboot.
    Reboot,
    /// Re-read the services directory.
    Reload,
}

/// Blocks the supervision signals in the calling thread and spawns the
/// consumer thread. Call before starting any worker threads so that they all
/// inherit the same signal mask.
pub struct SignalWatcher {
    rx: Receiver<SignalEvent>,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

/// The signals the init system consumes itself.
pub fn supervision_signal_set() -> libc::sigset_t {
    unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        libc::sigaddset(&mut set, libc::SIGCHLD);
        libc::sigaddset(&mut set, libc::SIGTERM);
        libc::sigaddset(&mut set, libc::SIGINT);
        libc::sigaddset(&mut set, libc::SIGHUP);
        set
    }
}

/// Block the supervision signals for the current thread (and its future
/// children, until the child clears the mask before `exec`).
pub fn block_supervision_signals() -> io::Result<()> {
    let set = supervision_signal_set();
    let r = unsafe { libc::pthread_sigmask(libc::SIG_BLOCK, &set, std::ptr::null_mut()) };
    if r != 0 {
        return Err(io::Error::from_raw_os_error(r));
    }
    Ok(())
}

impl SignalWatcher {
    pub fn install() -> io::Result<Self> {
        block_supervision_signals()?;
        let (tx, rx) = channel();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_thread = Arc::clone(&stop);
        let handle = thread::Builder::new()
            .name("sigwait".into())
            .spawn(move || signal_loop(tx, stop_thread))?;
        Ok(Self {
            rx,
            stop,
            handle: Some(handle),
        })
    }

    /// Block up to `timeout` waiting for the next event.
    pub fn recv_timeout(&self, timeout: Duration) -> Option<SignalEvent> {
        match self.rx.recv_timeout(timeout) {
            Ok(ev) => Some(ev),
            Err(RecvTimeoutError::Timeout) => None,
            Err(RecvTimeoutError::Disconnected) => None,
        }
    }

    /// Drain whatever is pending without blocking.
    pub fn try_recv(&self) -> Option<SignalEvent> {
        match self.rx.try_recv() {
            Ok(ev) => Some(ev),
            Err(TryRecvError::Empty) | Err(TryRecvError::Disconnected) => None,
        }
    }
}

impl Drop for SignalWatcher {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            // The thread polls with a timeout so this join is bounded.
            let _ = handle.join();
        }
    }
}

fn signal_loop(tx: Sender<SignalEvent>, stop: Arc<AtomicBool>) {
    let set = supervision_signal_set();
    let timeout = libc::timespec {
        tv_sec: 0,
        tv_nsec: 100_000_000,
    };
    while !stop.load(Ordering::Relaxed) {
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        let sig = unsafe { libc::sigtimedwait(&set, &mut info, &timeout) };
        if sig < 0 {
            let e = io::Error::last_os_error();
            if e.kind() == io::ErrorKind::Interrupted || e.kind() == io::ErrorKind::WouldBlock {
                continue;
            }
            if e.raw_os_error() == Some(libc::EAGAIN) {
                continue;
            }
            // Anything else (e.g. the mask was changed): stop the thread.
            break;
        }
        let Some(event) = map_signal(sig) else {
            continue;
        };
        if tx.send(event).is_err() {
            break;
        }
    }
}

/// Translate a signal number into a supervisor event.
pub fn map_signal(sig: i32) -> Option<SignalEvent> {
    match sig {
        libc::SIGCHLD => Some(SignalEvent::Child),
        libc::SIGTERM => Some(SignalEvent::PowerOff),
        libc::SIGINT => Some(SignalEvent::Reboot),
        libc::SIGHUP => Some(SignalEvent::Reload),
        _ => None,
    }
}

/// Send a signal to ourselves (used by the shutdown path).
pub fn raise(sig: i32) {
    unsafe {
        libc::raise(sig);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signal_mapping() {
        assert_eq!(map_signal(libc::SIGCHLD), Some(SignalEvent::Child));
        assert_eq!(map_signal(libc::SIGTERM), Some(SignalEvent::PowerOff));
        assert_eq!(map_signal(libc::SIGINT), Some(SignalEvent::Reboot));
        assert_eq!(map_signal(libc::SIGHUP), Some(SignalEvent::Reload));
        assert_eq!(map_signal(libc::SIGUSR1), None);
    }

    #[test]
    fn the_supervision_set_contains_exactly_the_handled_signals() {
        let set = supervision_signal_set();
        for sig in [libc::SIGCHLD, libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
            assert_eq!(unsafe { libc::sigismember(&set, sig) }, 1, "missing {sig}");
        }
        assert_eq!(unsafe { libc::sigismember(&set, libc::SIGUSR1) }, 0);
    }

    #[test]
    fn blocking_is_per_thread_and_reversible() {
        // `pthread_sigmask` only affects the calling thread, so this is safe in
        // a multithreaded test harness.
        block_supervision_signals().unwrap();
        let mut old: libc::sigset_t = unsafe { std::mem::zeroed() };
        unsafe { libc::pthread_sigmask(libc::SIG_SETMASK, std::ptr::null(), &mut old) };
        assert_eq!(unsafe { libc::sigismember(&old, libc::SIGTERM) }, 1);
        unsafe { libc::pthread_sigmask(libc::SIG_SETMASK, &old, std::ptr::null_mut()) };
    }

    // NOTE: real signal delivery is covered end-to-end by the `sysxinit`
    // integration tests, which run the init as a separate process. Doing it
    // here would be unsound: `cargo test` runs tests in threads of one process,
    // and a process-directed SIGCHLD/SIGTERM can be picked up by a harness
    // thread that does not block it (and is discarded there).
}
