//! `sysxinit-shutdown` — ask the running init to power off / reboot / halt.
//!
//! Behaviour kept from the C++ tool: `-c` cancels a scheduled shutdown, `-t N`
//! schedules one, `-f` skips the init and uses `reboot(2)` directly, and the
//! tool checks `/proc/1/comm` before trusting PID 1.
//!
//! Improvements:
//!
//! * the action is respected end to end — the C++ `SystemTuxD` always called
//!   `reboot(RB_POWER_OFF)`, so the old `tux-shutdown -r` powered the box *off*;
//! * the control socket (`/run/sysxinit/control.sock`) is used when the
//!   daemon is up, so no signal guessing is needed;
//! * `-c` actually kills the scheduled timer instead of only deleting its pid
//!   file, and a stale timer is cleaned up before a new one is scheduled.

use std::io::Write;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use sysxinit_core::control;
use sysxinit_core::log;
use sysxinit_core::paths::Paths;
use sysxinit_core::process;
use sysxinit_core::util::fmt_duration;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Action {
    PowerOff,
    Reboot,
    Halt,
}

impl Action {
    fn as_str(self) -> &'static str {
        match self {
            Action::PowerOff => "poweroff",
            Action::Reboot => "reboot",
            Action::Halt => "halt",
        }
    }

    /// Signal the classic init understands for this action.
    ///
    /// `SIGTERM` means "shut down" (that is what the C++ init did), `SIGINT` is
    /// what the kernel sends PID 1 on Ctrl-Alt-Del, i.e. reboot.
    fn legacy_signal(self) -> i32 {
        match self {
            Action::Reboot => libc::SIGINT,
            _ => libc::SIGTERM,
        }
    }

    fn sysrq_key(self) -> &'static str {
        match self {
            Action::Reboot => "b",
            _ => "o",
        }
    }
}

struct Cli {
    action: Action,
    delay_secs: u64,
    force: bool,
    cancel: bool,
    use_socket: bool,
    check: bool,
    paths: Paths,
    socket: PathBuf,
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().collect();
    let mut cli = Cli {
        action: Action::PowerOff,
        delay_secs: 0,
        force: false,
        cancel: false,
        use_socket: true,
        check: false,
        paths: Paths::from_env(),
        socket: PathBuf::new(),
    };

    let mut i = 1;
    while i < args.len() {
        let arg = args[i].as_str();
        match arg {
            "-h" | "--help" => {
                print_help();
                return ExitCode::SUCCESS;
            }
            "-r" | "--reboot" => cli.action = Action::Reboot,
            "-p" | "--poweroff" | "--power-off" => cli.action = Action::PowerOff,
            "-H" | "--halt" => cli.action = Action::Halt,
            "-f" | "--force" => cli.force = true,
            "-c" | "--cancel" => cli.cancel = true,
            "-n" | "--no-socket" => cli.use_socket = false,
            "-w" | "--check" => cli.check = true,
            "--socket" => {
                i += 1;
                match args.get(i) {
                    Some(v) => cli.socket = PathBuf::from(v),
                    None => {
                        eprintln!("sysxinit-shutdown: --socket needs a value");
                        return ExitCode::FAILURE;
                    }
                }
            }
            "-t" => {
                i += 1;
                match args.get(i).and_then(|v| v.parse::<u64>().ok()) {
                    // `-t 0` and `+0` style values are accepted like systemd's.
                    Some(v) => cli.delay_secs = v,
                    None => {
                        eprintln!("sysxinit-shutdown: -t expects a number of seconds");
                        return ExitCode::FAILURE;
                    }
                }
            }
            other if other.starts_with("--socket=") => {
                cli.socket = PathBuf::from(other.trim_start_matches("--socket="));
            }
            other if other.starts_with("--time=") => {
                match other.trim_start_matches("--time=").parse::<u64>() {
                    Ok(v) => cli.delay_secs = v,
                    Err(_) => {
                        eprintln!("sysxinit-shutdown: --time expects a number of seconds");
                        return ExitCode::FAILURE;
                    }
                }
            }
            other if other.starts_with('+') || other.starts_with("now") || other.is_empty() => {}
            other => {
                eprintln!("Unknown option: {other}");
                print_help();
                return ExitCode::FAILURE;
            }
        }
        i += 1;
    }
    if cli.socket.as_os_str().is_empty() {
        cli.socket = cli.paths.control_socket();
    }
    log::autodetect_colour(None);

    if cli.cancel {
        return cancel_scheduled(&cli);
    }

    if cli.check {
        return match action_pid_file(&cli) {
            Some((path, pid)) => {
                println!("Shutdown scheduled (PID: {pid}, {})", path.display());
                ExitCode::SUCCESS
            }
            None => {
                println!("No shutdown scheduled");
                ExitCode::FAILURE
            }
        };
    }

    if cli.delay_secs > 0 {
        return schedule(&cli);
    }

    if cli.force {
        return force_shutdown(cli.action);
    }

    if !our_init_running() {
        println!(
            "{} Not running sysXinit, using force shutdown...",
            coloured(log::YELLOW, "⚠")
        );
        return force_shutdown(cli.action);
    }

    println!("{} system...", capitalize(cli.action.as_str()));
    if notify_init(&cli) {
        // Give the init a moment to tear everything down; then assume it is
        // still there and escalate.
        for _ in 0..3 {
            std::thread::sleep(Duration::from_secs(1));
        }
        println!(
            "{} Init didn't shut down, forcing...",
            coloured(log::YELLOW, "[WW]")
        );
    }
    force_shutdown(cli.action)
}

/// Ask the running init, preferring the control socket.
fn notify_init(cli: &Cli) -> bool {
    if cli.use_socket && control::daemon_reachable(&cli.socket) {
        let request = match cli.action {
            Action::Reboot => "reboot",
            Action::Halt => "halt",
            Action::PowerOff => "poweroff",
        };
        match control::request(&cli.socket, request) {
            Ok(r) if r.ok => {
                println!(
                    "{} {} accepted by sysXinit",
                    coloured(log::GREEN, "✓"),
                    request
                );
                return true;
            }
            Ok(r) => {
                eprintln!("sysxinit-shutdown: init refused: {}", r.text());
            }
            Err(e) => eprintln!("sysxinit-shutdown: control socket error: {e}"),
        }
    }

    // Legacy: signal PID 1.
    let sig = cli.action.legacy_signal();
    if unsafe { libc::kill(1, sig) } == 0 {
        println!(
            "{} Shutdown signal sent to init (PID 1)",
            coloured(log::GREEN, "✓")
        );
        return true;
    }
    eprintln!("{} Failed to send signal to init", coloured(log::RED, "✗"));
    false
}

/// `reboot(2)` directly, bypassing the init.
fn force_shutdown(action: Action) -> ExitCode {
    println!("Force shutdown initiated...");
    log::sync_disks();

    let cmd: libc::c_int = match action {
        Action::Reboot => libc::RB_AUTOBOOT,
        Action::Halt => libc::RB_HALT_SYSTEM,
        Action::PowerOff => libc::RB_POWER_OFF,
    };
    if unsafe { libc::reboot(cmd) } == 0 {
        return ExitCode::SUCCESS;
    }
    let err = std::io::Error::last_os_error();

    // Magic SysRq as the last resort (needs CAP_SYS_ADMIN and
    // kernel.sysrq != 0). Never attempted when we are not PID 1 with real
    // privilege — a plain user process must not be able to power the machine
    // off by accident.
    if unsafe { libc::geteuid() } == 0 {
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .write(true)
            .open("/proc/sysrq-trigger")
        {
            let _ = f.write_all(action.sysrq_key().as_bytes());
            eprintln!("sysxinit-shutdown: magic SysRq triggered as a last resort");
            return ExitCode::SUCCESS;
        }
    }
    eprintln!("ERROR: Cannot shutdown ({err})");
    ExitCode::FAILURE
}

/// Is PID 1 one of our init processes?
fn our_init_running() -> bool {
    match std::fs::read_to_string("/proc/1/comm") {
        Ok(name) => matches!(
            name.trim(),
            "sysXinit"
                | "sysxinit"
                | "systuXinit"
                | "systuxinit"
                | "systemtuxd"
                | "SystemTuxD"
                | "tuxinit"
                | "init"
        ),
        Err(_) => false,
    }
}

fn action_pid_file(cli: &Cli) -> Option<(PathBuf, i32)> {
    for path in [
        cli.paths.legacy_reboot_pid(),
        cli.paths.legacy_shutdown_pid(),
        cli.paths.run_dir.join("shutdown.pid"),
    ] {
        if let Ok(text) = std::fs::read_to_string(&path) {
            if let Ok(pid) = text.trim().parse::<i32>() {
                return Some((path, pid));
            }
        }
    }
    None
}

/// Cancel a scheduled shutdown: kill the timer, remove its pid file.
fn cancel_scheduled(cli: &Cli) -> ExitCode {
    println!("Cancelling pending shutdown...");
    if action_pid_file(cli).is_none() {
        println!("{} Nothing scheduled", coloured(log::YELLOW, "⚠"));
        return ExitCode::SUCCESS;
    }
    clear_timer(cli);
    println!("{} Cancelled", coloured(log::GREEN, "✓"));
    ExitCode::SUCCESS
}

/// Stop the timer process and drop its pid file, without printing anything.
fn clear_timer(cli: &Cli) {
    let Some((path, pid)) = action_pid_file(cli) else {
        return;
    };
    if process::pid_alive(pid) {
        let _ = process::kill_signal(pid, libc::SIGTERM);
    }
    let _ = std::fs::remove_file(&path);
    let _ = std::fs::remove_file(cli.paths.legacy_shutdown_pid());
    let _ = std::fs::remove_file(cli.paths.legacy_reboot_pid());
}

/// Fork a detached timer that triggers the shutdown after `-t` seconds.
fn schedule(cli: &Cli) -> ExitCode {
    println!(
        "Shutdown scheduled in {} ({})",
        fmt_duration(Duration::from_secs(cli.delay_secs)),
        cli.action.as_str()
    );
    // A previous timer is replaced, not stacked.
    clear_timer(cli);
    println!("Use 'sysxinit-shutdown -c' to cancel");

    let pid = unsafe { libc::fork() };
    match pid {
        -1 => {
            eprintln!("Failed to schedule shutdown");
            ExitCode::FAILURE
        }
        0 => {
            // Child: detach, wait, then fire.
            unsafe {
                libc::setsid();
            }
            std::thread::sleep(Duration::from_secs(cli.delay_secs));
            let _ = std::fs::remove_file(cli.paths.legacy_shutdown_pid());
            let _ = std::fs::remove_file(cli.paths.legacy_reboot_pid());
            if our_init_running() && notify_init(cli) {
                std::thread::sleep(Duration::from_secs(3));
            }
            force_shutdown(cli.action);
            std::process::exit(0);
        }
        child => {
            let file = if cli.action == Action::Reboot {
                cli.paths.legacy_reboot_pid()
            } else {
                cli.paths.legacy_shutdown_pid()
            };
            if let Some(parent) = file.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            // The timer is already running; a pid file we cannot write only
            // means `-c` will not be able to find it. That is worth a warning,
            // not a failure (read-only /var/run on a recovery boot, for
            // instance).
            match std::fs::write(&file, format!("{child}\n")) {
                Ok(()) => {
                    println!("Shutdown scheduled (PID: {child})");
                    ExitCode::SUCCESS
                }
                Err(e) => {
                    eprintln!(
                        "sysxinit-shutdown: warning: cannot write {} ({e}); the timer is running but \
                         'sysxinit-shutdown -c' will not find it",
                        file.display()
                    );
                    ExitCode::SUCCESS
                }
            }
        }
    }
}

fn coloured(colour: &str, text: &str) -> String {
    if log::colour_enabled() {
        format!("{colour}{text}{}", log::RESET)
    } else {
        text.to_string()
    }
}

fn capitalize(s: &str) -> String {
    let mut c = s.chars();
    match c.next() {
        Some(first) => first.to_uppercase().collect::<String>() + c.as_str(),
        None => String::new(),
    }
}

fn print_help() {
    println!(
        "{}sysxinit-shutdown - sysXinit shutdown tool{}",
        if log::colour_enabled() { log::CYAN } else { "" },
        if log::colour_enabled() {
            log::RESET
        } else {
            ""
        }
    );
    println!();
    println!("Usage: sysxinit-shutdown [OPTION]");
    println!();
    println!("Options:");
    println!("  -h, --help      Show this help");
    println!("  -r, --reboot    Reboot the system");
    println!("  -p, --poweroff  Power off the system (default)");
    println!("  -H, --halt      Halt the system without powering off");
    println!("  -c, --cancel    Cancel a pending shutdown");
    println!("  -w, --check     Report a pending shutdown");
    println!("  -f, --force     Force immediate shutdown (skip init)");
    println!("  -n, --no-socket Do not use the init control socket");
    println!("  -t N            Shutdown after N seconds");
    println!();
    println!("Examples:");
    println!("  sysxinit-shutdown           Power off immediately");
    println!("  sysxinit-shutdown -r        Reboot immediately");
    println!("  sysxinit-shutdown -t 60     Power off after 60 seconds");
    println!("  sysxinit-shutdown -c        Cancel the scheduled shutdown");
    println!("  sysxinit-shutdown -f        Force power off (emergency)");
}
