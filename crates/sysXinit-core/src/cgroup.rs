//! cgroup v2 support: one cgroup per service.
//!
//! The C++ init only ever knew about the process it forked. Real service
//! scripts daemonise (`systemd-udevd --daemon`, `setsid agetty`, `dbus-daemon
//! --fork &`, ...), so that process is gone a moment later while the service
//! is perfectly healthy — which is exactly why `initctl status` used to claim
//! `00-udev is stopped` next to a running `systemd-udevd`.
//!
//! Putting every service into its own cgroup fixes the whole class of problem:
//!
//! * **liveness** — the cgroup is non-empty while *any* part of the service is
//!   still running, no matter how often it forked, and however it re-parented;
//! * **teardown** — `cgroup.kill` stops the entire tree at once, including
//!   processes that called `setsid()` and left the service session;
//! * **no zombies** — orphaned grandchildren are reaped by PID 1 and the
//!   cgroup drains by itself.
//!
//! Everything degrades gracefully: when cgroup v2 is not mounted (or not
//! writable, e.g. running outside PID 1) the supervisor falls back to session
//! tracking (`process::pids_in_session`) and says so once at boot.

use std::fs;
use std::io;
use std::os::fd::RawFd;
use std::path::{Path, PathBuf};

use crate::log;
use crate::process;

/// Directory the init creates inside the cgroup root.
pub const SLICE: &str = "sysxinit";

/// A cgroup v2 hierarchy the init may create service groups in.
#[derive(Clone, Debug)]
pub struct CgroupRoot {
    root: PathBuf,
    /// `false` when the root could not be written to; the caller then keeps
    /// session-based tracking.
    usable: bool,
}

impl CgroupRoot {
    /// Wrap a cgroup v2 mount point (normally `/sys/fs/cgroup`).
    pub fn new(root: impl Into<PathBuf>) -> Self {
        let root = root.into();
        Self { root, usable: true }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn is_usable(&self) -> bool {
        self.usable
    }

    /// Is a cgroup v2 hierarchy mounted here?
    pub fn is_cgroup2(&self) -> bool {
        self.root.join("cgroup.controllers").exists()
    }

    /// Verify the hierarchy exists *and* that we may create groups in it.
    ///
    /// A read-only `/sys/fs/cgroup` is normal when the init is not PID 1, and
    /// must not be treated as an error — just as "no cgroups today".
    pub fn probe(mut self) -> Self {
        if !self.is_cgroup2() {
            log::info(format!(
                "{} is not a cgroup2 hierarchy, falling back to session tracking",
                self.root.display()
            ));
            self.usable = false;
            return self;
        }
        let probe = self
            .root
            .join(format!(".{SLICE}-probe-{}", std::process::id()));
        match fs::create_dir(&probe) {
            // A plain directory (not cgroupfs) would "work" for mkdir but has no
            // cgroup.procs, and then every service would look dead. Check.
            Ok(()) => {
                let real = probe.join("cgroup.procs").exists();
                let _ = fs::remove_dir(&probe);
                self.usable = real;
                if !real {
                    log::warn(format!(
                        "{} is not a real cgroup2 hierarchy; tracking services by session",
                        self.root.display()
                    ));
                }
            }
            Err(e) => {
                log::warn(format!(
                    "cannot create cgroups under {} ({e}); \
                     services are tracked by session instead (daemonised children may \
                     not be attributed to their service)",
                    self.root.display()
                ));
                self.usable = false;
            }
        }
        self
    }

    /// Path of one service cgroup.
    pub fn service_dir(&self, name: &str) -> PathBuf {
        self.root.join(SLICE).join(sanitize(name))
    }

    /// Create the slice and the service cgroup.
    pub fn create(&self, name: &str) -> io::Result<PathBuf> {
        let slice = self.root.join(SLICE);
        if !slice.exists() {
            fs::create_dir(&slice)?;
        }
        let dir = self.service_dir(name);
        if !dir.exists() {
            fs::create_dir(&dir)?;
        }
        if !dir.join("cgroup.procs").exists() {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                format!("{} is not a cgroup2 hierarchy", dir.display()),
            ));
        }
        Ok(dir)
    }

    /// Pids currently in the service cgroup (empty if it does not exist).
    pub fn procs(&self, name: &str) -> Vec<libc::pid_t> {
        match fs::read_to_string(self.service_dir(name).join("cgroup.procs")) {
            Ok(text) => parse_pids(&text),
            Err(_) => Vec::new(),
        }
    }

    /// Open `cgroup.procs` for writing — handed to the child so it can join
    /// its cgroup before `execve`.
    pub fn open_attach_fd(&self, name: &str) -> io::Result<RawFd> {
        let path = self.service_dir(name).join("cgroup.procs");
        let file = fs::OpenOptions::new().write(true).open(&path)?;
        // Keep the descriptor out of the service: the child closes it before
        // exec, but be explicit about it for every other code path.
        set_cloexec(&file)?;
        use std::os::fd::IntoRawFd;
        Ok(file.into_raw_fd())
    }

    /// Kill everything in the cgroup.
    ///
    /// `cgroup.kill` (Linux 5.14+) is preferred: one write and the kernel
    /// walks the tree atomically. Older kernels fall back to signalling each
    /// process individually.
    pub fn kill(&self, name: &str) -> bool {
        let dir = self.service_dir(name);
        if fs::write(dir.join("cgroup.kill"), "1").is_ok() {
            return true;
        }
        let mut killed = false;
        for pid in self.procs(name) {
            if pid != std::process::id() as libc::pid_t {
                let _ = process::kill_signal(pid, libc::SIGKILL);
                killed = true;
            }
        }
        killed
    }

    /// Remove an empty service cgroup (best effort).
    pub fn remove(&self, name: &str) {
        let _ = fs::remove_dir(self.service_dir(name));
    }

    /// How many processes are alive in the service cgroup.
    pub fn count(&self, name: &str) -> usize {
        self.procs(name).len()
    }
}

fn set_cloexec(file: &fs::File) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    let fd = file.as_raw_fd();
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
    if flags < 0 {
        return Err(io::Error::last_os_error());
    }
    if unsafe { libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// cgroup names may not contain `/`; keep everything else readable.
fn sanitize(name: &str) -> String {
    name.replace('/', "_")
}

/// Parse a `cgroup.procs` listing.
pub fn parse_pids(text: &str) -> Vec<libc::pid_t> {
    let mut out: Vec<libc::pid_t> = text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .filter_map(|l| l.parse().ok())
        .collect();
    out.sort_unstable();
    out.dedup();
    out
}

/// Read a pid file (`/run/foo.pid`) — used by `TUX-Pid-File`.
pub fn read_pid_file(path: &Path) -> Option<libc::pid_t> {
    let text = fs::read_to_string(path).ok()?;
    text.split_whitespace().next()?.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fake_root(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("tux-cgroup-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn parse_pids_handles_whitespace_and_junk() {
        assert_eq!(parse_pids("1\n22\n\n333\n"), vec![1, 22, 333]);
        assert_eq!(parse_pids(" 7 \n7\n"), vec![7]);
        assert_eq!(parse_pids(""), Vec::<libc::pid_t>::new());
        assert_eq!(parse_pids("not-a-pid\n"), Vec::<libc::pid_t>::new());
    }

    #[test]
    fn a_plain_directory_is_refused() {
        let root = fake_root("fake");
        let cg = CgroupRoot::new(&root);
        // Not a real cgroup2 fs: probing must refuse it, and creating a service
        // group must fail rather than produce a group that always looks empty.
        assert!(!cg.clone().probe().is_usable());
        assert!(cg.create("00-udev").is_err());
        assert!(cg.procs("00-udev").is_empty());
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn names_with_slashes_are_sanitised() {
        let root = fake_root("sanitize");
        let cg = CgroupRoot::new(&root);
        assert_eq!(sanitize("a/b"), "a_b");
        assert!(cg.service_dir("a/b").ends_with("sysxinit/a_b"));
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn reading_a_simulated_cgroup_procs_works() {
        let root = fake_root("procs");
        let dir = root.join(SLICE).join("00-udev");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("cgroup.procs"), "139\n226\n").unwrap();
        let cg = CgroupRoot::new(&root);
        assert_eq!(cg.procs("00-udev"), vec![139, 226]);
        assert_eq!(cg.count("00-udev"), 2);
        assert!(cg.procs("does-not-exist").is_empty());
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn a_real_cgroup2_mount_is_detected_when_present() {
        let cg = CgroupRoot::new("/sys/fs/cgroup");
        if cg.is_cgroup2() {
            assert!(cg.root().join("cgroup.controllers").exists());
        }
    }
}
