//! sysXinit — the TuxLinux init system, Rust edition.
//!
//! Behavioural contract (kept from the C++ implementation):
//!
//! * services are executable scripts in `/etc/rc.d`, sorted by numeric prefix;
//! * stdout/stderr go to `/var/log/sysxinit/<service>.log`;
//! * `TUX-Restart: always|on-failure|never` decides restarts, with the same
//!   5-per-60s anti-flapping rule;
//! * on `SIGTERM` the stop hooks run in reverse, services get `SIGTERM`, then
//!   `SIGKILL` after the grace period, then the machine goes down.
//!
//! What changed: services start **in parallel** (see [`supervisor`] and
//! `sysXinit-core::ordering`), the control socket gives `initctl` an authoritative
//! view of the world, restarts have a delay/backoff and the shutdown action is
//! actually honoured (`sysxinit-shutdown -r` reboots).

mod args;
mod shutdown;
mod supervisor;

use std::io;
use std::process::ExitCode;
use std::time::Instant;

use sysxinit_core::log;
use sysxinit_core::mounts::default_mounts;
use sysxinit_core::signals::SignalWatcher;
use sysxinit_core::util::fmt_duration;

use args::{Options, Parsed};
use supervisor::{Action, Supervisor};

const BANNER: &str = r#"
 ==============================================================
   sysXinit — TuxLinux init system (PID 1, Rust)

   sysvinit's "V" is the Roman numeral 5. Ours is X: 10.
 ==============================================================
"#;

fn main() -> ExitCode {
    let options = match args::parse(std::env::args_os()) {
        Ok(Parsed::Help) => {
            print!("{BANNER}\n{}", args::HELP);
            return ExitCode::SUCCESS;
        }
        Ok(Parsed::Version) => {
            println!("sysXinit {} (rust)", sysxinit_core::VERSION);
            return ExitCode::SUCCESS;
        }
        Ok(Parsed::Run(opts)) => *opts,
        Err(e) => {
            eprintln!("sysxinit: {e}");
            return ExitCode::FAILURE;
        }
    };

    log::autodetect_colour(options.colour);
    log::set_quiet(options.quiet);

    let is_init = unsafe { libc::getpid() } == 1;
    match run(options) {
        Ok(code) => ExitCode::from(code.clamp(0, 255) as u8),
        Err(e) => {
            log::err(format!("fatal: {e}"));
            if is_init {
                // Exiting as PID 1 makes the kernel panic ("Attempted to kill
                // init!"), which is the worst possible outcome: no services, no
                // console login, no remote access. Stay alive and give the
                // operator a shell on the console instead.
                emergency_shell(&format!("{e}"));
            }
            ExitCode::FAILURE
        }
    }
}

/// Last-resort interactive shell on the console. Never returns.
///
/// Exiting as PID 1 panics the kernel, so a broken boot ends here: the operator
/// gets a console shell to investigate, and a clean `exit` re-executes the init
/// to try the boot again.
fn emergency_shell(reason: &str) -> ! {
    log::err("Entering emergency shell — the system did not finish starting.");
    log::err(format!("Reason: {reason}"));
    log::err("Run 'exit' to retry the boot. The machine stays up in any case.");
    loop {
        let status = std::process::Command::new("/bin/sh")
            .arg("-i")
            .env("PATH", sysxinit_core::config::default_path())
            .env("SYSXINIT_EMERGENCY", "1")
            .status();
        match status {
            Ok(s) if s.success() => {
                log::info("re-executing the init to retry the boot");
                let exe = std::ffi::CString::new("/proc/self/exe").unwrap();
                let argv: [*const libc::c_char; 2] = [exe.as_ptr(), std::ptr::null()];
                unsafe {
                    libc::execv(exe.as_ptr(), argv.as_ptr());
                }
                log::err("re-exec failed, staying in the emergency shell");
            }
            _ => log::warn("shell exited abnormally, respawning in 1s"),
        }
        std::thread::sleep(std::time::Duration::from_secs(1));
    }
}

/// Read `sysxinit.<key>=<value>` from the kernel command line.
///
/// The kernel does not pass arbitrary boot arguments to PID 1, so an init that
/// wants to be configurable at boot has to read `/proc/cmdline` itself.
fn kernel_arg(key: &str) -> Option<String> {
    let cmdline = std::fs::read_to_string("/proc/cmdline").ok()?;
    let prefix = format!("sysxinit.{key}=");
    cmdline
        .split_whitespace()
        .find_map(|word| word.strip_prefix(&prefix))
        .map(|v| v.to_string())
}

/// Resolve the log file: CLI flag > environment > kernel argument.
fn resolve_log_file(mut options: Options) -> Options {
    if options.log_file.is_none() {
        if let Some(path) = std::env::var_os("SYSXINIT_LOG_FILE").filter(|v| !v.is_empty()) {
            options.log_file = Some(std::path::PathBuf::from(path));
        }
    }
    if options.log_file.is_none() {
        if let Some(path) = kernel_arg("log") {
            options.log_file = Some(std::path::PathBuf::from(path));
        }
    }
    options
}

fn run(options: Options) -> io::Result<i32> {
    let options = resolve_log_file(options);
    let mut mirror_ready = false;
    if options.dry_run {
        // `--dry-run` must not touch anything, including the boot log it would
        // otherwise truncate (the kernel argument is still in /proc/cmdline).
        let discovery = sysxinit_core::config::discover(&options.paths);
        let plan = sysxinit_core::ordering::plan(&discovery.services, options.mode);
        print!(
            "{}",
            supervisor::dry_run_report(&discovery, &plan, options.mode)
        );
        return Ok(0);
    }
    if let Some(path) = &options.log_file {
        match log::set_mirror_file(path) {
            Ok(()) => mirror_ready = true,
            // Expected when the root is still read-only; retried below.
            Err(e) => log::warn(format!("cannot mirror the log to {}: {e}", path.display())),
        }
    }

    let pid = unsafe { libc::getpid() };
    if pid == 1 {
        log::raw(BANNER);
        log::info(format!(
            "sysXinit {} starting as PID 1",
            sysxinit_core::VERSION
        ));
        // Classic init hygiene: fixed umask, no inherited cwd.
        unsafe {
            libc::umask(0o022);
            let root = std::ffi::CString::new("/").unwrap();
            libc::chdir(root.as_ptr());
        }
    } else {
        log::info(format!(
            "sysXinit {} starting as pid {pid} (not PID 1: mounts and reboot stay off-limits unless forced)",
            sysxinit_core::VERSION
        ));
    }

    // Signals first: everything spawned afterwards inherits the blocked set and
    // therefore cannot steal the supervision signals.
    let watcher = SignalWatcher::install()?;

    let boot = Instant::now();

    // The kernel boots PID 1 with a read-only root; flipping it back is the
    // init's job (`systemd-remount-fs.service`). Try before mounting (works when
    // the initramfs left /proc around) and again afterwards (guaranteed).
    if pid == 1 {
        match sysxinit_core::mounts::remount_root_rw() {
            Ok(()) => log::ok("Root filesystem is read-write"),
            Err(e) => log::info(format!(
                "root not writable yet ({e}), retrying after mounts"
            )),
        }
    }
    if options.do_mount {
        if pid == 1 || options.allow_reboot {
            log::info(format!(
                "Mounting filesystems (parallel={})",
                options.parallel_mount
            ));
            let report =
                sysxinit_core::mounts::mount_all(&default_mounts(), options.parallel_mount);
            log::ok(format!(
                "Mount table: {} new, {} already mounted, {} failed, took {}",
                report.mounted.len(),
                report.already.len(),
                report.failed.len(),
                fmt_duration(boot.elapsed())
            ));
        } else {
            log::info("not PID 1: skipping filesystem mounts (use --no-mount to silence)");
        }
    }

    if pid == 1 {
        // Second chance: /proc is definitely mounted by now.
        match sysxinit_core::mounts::remount_root_rw() {
            Ok(()) => {
                if !mirror_ready {
                    log::ok("Root filesystem is read-write");
                } else {
                    log::info("Root filesystem is read-write");
                }
            }
            Err(e) => log::warn(format!("root filesystem is still read-only: {e}")),
        }
        if !mirror_ready {
            if let Some(path) = &options.log_file {
                match log::set_mirror_file(path) {
                    Ok(()) => {
                        let _ = mirror_ready;
                        log::info(format!("Mirroring the log to {}", path.display()));
                    }
                    Err(e) => {
                        log::warn(format!("cannot mirror the log to {}: {e}", path.display()))
                    }
                }
            }
        }
    }

    let mut sup = supervisor::bootstrap(options, watcher)?;
    sup.prepare()?;
    let plan = sup.start_all();
    if plan.total() > 0 {
        log::info(format!(
            "Boot phase done in {} ({} batch(es), up to {} services in parallel)",
            fmt_duration(boot.elapsed()),
            plan.batches.len(),
            plan.max_width()
        ));
    }

    let action: Action = sup.run();
    let code = sup.shutdown(action);
    Ok(code)
}

/// Re-exported for the integration tests so they can build the same paths.
pub fn default_bin_name() -> &'static str {
    "sysxinit"
}

#[allow(dead_code)]
fn _assert_supervisor_is_used(_: &Supervisor) {}
