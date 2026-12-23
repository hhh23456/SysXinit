//! Every filesystem location the init system cares about, in one place.
//!
//! Defaults match the C++ implementation exactly. Each path can be overridden
//! through `SYSXINIT_*` environment variables which is what the integration
//! tests use to run the daemon inside a temporary sandbox.

use std::env;
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Paths {
    /// Directory of service scripts: `/etc/rc.d`.
    pub services_dir: PathBuf,
    /// Legacy rc: `/etc/tuxrc/rc`.
    pub legacy_rc_dir: PathBuf,
    /// Legacy start list: `/etc/tuxrc/startup.conf`.
    pub legacy_startup_conf: PathBuf,
    /// Legacy stop list: `/etc/tuxrc/shutdown.conf`.
    pub legacy_shutdown_conf: PathBuf,
    /// Where service stdout/stderr goes: `/var/log/sysxinit`.
    pub log_dir: PathBuf,
    /// Runtime state: sockets, pid files: `/run/sysxinit`.
    pub run_dir: PathBuf,
    /// Where `initctl disable` moves scripts: `/etc/tux.services.disabled.d`.
    pub disabled_dir: PathBuf,
}

impl Default for Paths {
    fn default() -> Self {
        Self {
            services_dir: PathBuf::from("/etc/rc.d"),
            legacy_rc_dir: PathBuf::from("/etc/tuxrc/rc"),
            legacy_startup_conf: PathBuf::from("/etc/tuxrc/startup.conf"),
            legacy_shutdown_conf: PathBuf::from("/etc/tuxrc/shutdown.conf"),
            log_dir: PathBuf::from("/var/log/sysxinit"),
            run_dir: PathBuf::from("/run/sysxinit"),
            disabled_dir: PathBuf::from("/etc/tux.services.disabled.d"),
        }
    }
}

fn env_path(key: &str, default: &Path) -> PathBuf {
    match env::var_os(key) {
        Some(v) if !v.is_empty() => PathBuf::from(v),
        _ => default.to_path_buf(),
    }
}

impl Paths {
    /// Defaults, with any `SYSXINIT_*` override applied.
    pub fn from_env() -> Self {
        let d = Self::default();
        Self {
            services_dir: env_path("SYSXINIT_SERVICES_DIR", &d.services_dir),
            legacy_rc_dir: env_path("SYSXINIT_LEGACY_RC_DIR", &d.legacy_rc_dir),
            legacy_startup_conf: env_path("SYSXINIT_LEGACY_STARTUP_CONF", &d.legacy_startup_conf),
            legacy_shutdown_conf: env_path(
                "SYSXINIT_LEGACY_SHUTDOWN_CONF",
                &d.legacy_shutdown_conf,
            ),
            log_dir: env_path("SYSXINIT_LOG_DIR", &d.log_dir),
            run_dir: env_path("SYSXINIT_RUN_DIR", &d.run_dir),
            disabled_dir: env_path("SYSXINIT_DISABLED_DIR", &d.disabled_dir),
        }
    }

    /// Unix socket the daemon listens on.
    pub fn control_socket(&self) -> PathBuf {
        self.run_dir.join("control.sock")
    }

    /// Per-service notification socket (systemd `sd_notify` style).
    pub fn notify_socket(&self, service: &str) -> PathBuf {
        self.run_dir.join(format!("{service}.notify"))
    }

    /// Per-service log file.
    pub fn log_file(&self, service: &str) -> PathBuf {
        self.log_dir.join(format!("{service}.log"))
    }

    /// Path of the shutdown/reboot timer pid files used by `sysxinit-shutdown`.
    pub fn legacy_shutdown_pid(&self) -> PathBuf {
        PathBuf::from("/var/run/shutdown.pid")
    }

    pub fn legacy_reboot_pid(&self) -> PathBuf {
        PathBuf::from("/var/run/reboot.pid")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_match_the_cpp_tree() {
        let p = Paths::default();
        assert_eq!(p.services_dir, PathBuf::from("/etc/rc.d"));
        assert_eq!(p.log_dir, PathBuf::from("/var/log/sysxinit"));
        assert_eq!(
            p.control_socket(),
            PathBuf::from("/run/sysxinit/control.sock")
        );
        assert_eq!(
            p.log_file("00-udev"),
            PathBuf::from("/var/log/sysxinit/00-udev.log")
        );
    }
}
