//! Shutdown helpers: stop hooks, process teardown, poweroff/reboot.
//!
//! Ordering follows the C++ `RunShutdownSequence()`:
//!
//! 1. run every `stop` hook (reverse file order for `/etc/rc.d`, listed order
//!    for the legacy `shutdown.conf`);
//! 2. `SIGTERM` the supervised services in reverse start order;
//! 3. wait `--stop-timeout`, then `SIGKILL` whatever is left;
//! 4. `sync()` and power off / reboot / halt.
//!
//! The one behavioural fix: the action is respected. The C++ init called
//! `reboot(RB_POWER_OFF)` unconditionally, so a "reboot" request powered the
//! machine *off* instead of rebooting it.

use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};

use sysxinit_core::config;
use sysxinit_core::log;
use sysxinit_core::paths::Paths;
use sysxinit_core::process;
use sysxinit_core::util::fmt_duration;

use crate::args::Options;
use crate::supervisor::Action;

/// Build the `stop` hook command lines.
///
/// Returns `(hooks, reverse)`; the caller runs them in reverse order when the
/// list came from the services directory, matching the C++ init.
pub fn stop_hook_commands(paths: &Paths) -> (Vec<Vec<String>>, bool) {
    let (script_paths, legacy) = config::discover_shutdown_hooks(paths);
    let hooks = script_paths
        .into_iter()
        .map(|p| vec![p.display().to_string(), "stop".to_string()])
        .collect();
    (hooks, !legacy)
}

/// Run stop hooks one at a time, each with its own timeout.
///
/// `spawn` launches a hook and returns its pid; hooks that overrun their
/// timeout are killed so a broken script cannot hang the shutdown forever.
pub fn run_hooks<F>(hooks: &[Vec<String>], per_hook_timeout: Duration, mut spawn: F) -> usize
where
    F: FnMut(&[String]) -> Option<libc::pid_t>,
{
    let mut ran = 0;
    for hook in hooks {
        let Some(name) = hook.first().cloned() else {
            continue;
        };
        let short = Path::new(&name)
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or(name.clone());
        let Some(pid) = spawn(hook) else {
            continue;
        };
        ran += 1;
        wait_with_timeout(pid, per_hook_timeout, &short);
    }
    ran
}

/// Wait for a child, killing it if it overruns `timeout`.
pub fn wait_with_timeout(pid: libc::pid_t, timeout: Duration, what: &str) {
    let deadline = Instant::now() + timeout;
    loop {
        match process::wait_nohang(pid) {
            Ok(Some(_)) => return,
            Ok(None) => {}
            Err(_) => return,
        }
        if Instant::now() >= deadline {
            log::warn(format!(
                "{what}: stop hook still running after {}, killing it",
                fmt_duration(timeout)
            ));
            let _ = process::kill_signal(pid, libc::SIGTERM);
            thread::sleep(Duration::from_millis(200));
            if process::wait_nohang(pid).ok().flatten().is_none() {
                let _ = process::kill_signal(pid, libc::SIGKILL);
            }
            let _ = process::wait_blocking(pid);
            return;
        }
        thread::sleep(Duration::from_millis(20));
    }
}

fn is_pid1() -> bool {
    unsafe { libc::getpid() == 1 }
}

/// Reboot/poweroff/halt, honouring `--no-reboot` and "not PID 1".
pub fn perform_action(opts: &Options, action: Action) -> i32 {
    log::sync_disks();

    if !opts.reboot_enabled {
        log::info(format!(
            "--no-reboot: {} request noted, leaving the system running",
            action.as_str()
        ));
        return 0;
    }
    if !is_pid1() && !opts.allow_reboot {
        log::info(format!(
            "not PID 1: {} request noted, exiting instead of touching the system",
            action.as_str()
        ));
        return 0;
    }

    let cmd: libc::c_int = match action {
        Action::PowerOff => libc::RB_POWER_OFF,
        Action::Reboot => libc::RB_AUTOBOOT,
        Action::Halt => libc::RB_HALT_SYSTEM,
    };
    let rc = unsafe { libc::reboot(cmd) };
    if rc == 0 {
        // reboot() does not return on success.
        return 0;
    }
    let err = std::io::Error::last_os_error();
    log::err(format!("reboot({}) failed: {err}", action.as_str()));

    // Last resort, exactly like the C++ implementation: kernel magic SysRq.
    let key = match action {
        Action::Reboot => "b",
        _ => "o",
    };
    if is_pid1() {
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .write(true)
            .open("/proc/sysrq-trigger")
        {
            use std::io::Write;
            let _ = f.write_all(key.as_bytes());
            log::warn("magic SysRq triggered as a last resort");
        }
    }
    1
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn stop_hooks_follow_the_directory_order() {
        let dir = std::env::temp_dir().join(format!("shutdown-{}", std::process::id()));
        let svc = dir.join("rc.d");
        std::fs::create_dir_all(&svc).unwrap();
        for (name, body) in [
            ("10-first", "#!/bin/sh\nexit 0\n"),
            ("20-second", "#!/bin/sh\nexit 0\n"),
        ] {
            let p = svc.join(name);
            std::fs::write(&p, body).unwrap();
            let mut perms = std::fs::metadata(&p).unwrap().permissions();
            use std::os::unix::fs::PermissionsExt;
            perms.set_mode(0o755);
            std::fs::set_permissions(&p, perms).unwrap();
        }
        let paths = Paths {
            services_dir: svc.clone(),
            ..Paths::default()
        };
        let (hooks, reverse) = stop_hook_commands(&paths);
        assert_eq!(hooks.len(), 2);
        assert!(reverse, "/etc/rc.d hooks run in reverse order");
        assert!(hooks[0][0].ends_with("10-first"));
        assert_eq!(hooks[0][1], "stop");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn hook_runner_survives_a_missing_script() {
        let mut calls = 0;
        let ran = run_hooks(
            &[vec!["/nonexistent/hook".into(), "stop".into()]],
            Duration::from_millis(200),
            |_| {
                calls += 1;
                None
            },
        );
        assert_eq!(ran, 0);
        assert_eq!(calls, 1);
    }

    #[test]
    fn hook_runner_kills_an_overrunning_script() {
        let script = std::env::temp_dir().join(format!("sysx-slow-hook-{}", std::process::id()));
        std::fs::write(&script, "#!/bin/sh\nsleep 30\n").unwrap();
        let mut perms = std::fs::metadata(&script).unwrap().permissions();
        use std::os::unix::fs::PermissionsExt;
        perms.set_mode(0o755);
        std::fs::set_permissions(&script, perms).unwrap();

        let began = Instant::now();
        let ran = run_hooks(
            &[vec![script.display().to_string(), "stop".into()]],
            Duration::from_millis(300),
            |args| {
                let spec = process::ChildSpec {
                    program: PathBuf::from(&args[0]),
                    args: vec!["stop".into()],
                    env: Vec::new(),
                    log_path: PathBuf::from("/dev/null"),
                    setsid: true,
                    stdin_null: true,
                    cgroup_fd: None,
                };
                process::spawn(&spec).ok()
            },
        );
        assert_eq!(ran, 1);
        assert!(
            began.elapsed() < Duration::from_secs(10),
            "hook should have been killed, took {:?}",
            began.elapsed()
        );
        std::fs::remove_file(&script).ok();
    }

    #[test]
    fn no_reboot_respects_the_flag() {
        let opts = Options {
            reboot_enabled: false,
            ..Options::default()
        };
        assert_eq!(perform_action(&opts, Action::PowerOff), 0);
    }

    #[test]
    fn not_pid1_does_not_touch_the_system() {
        let opts = Options::default();
        // Tests never run as PID 1 (cargo would be the init), so the reboot
        // path must decline instead of powering off the developer's machine.
        assert!(!is_pid1());
        assert_eq!(perform_action(&opts, Action::Reboot), 0);
    }
}
