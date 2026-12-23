//! `initctl` — talk to the running sysXinit (or fall back to `/proc`).
//!
//! The command set and output of the C++ tool are preserved; the difference is
//! that the daemon answers authoritatively over its control socket, so
//! `status` no longer guesses a pid with `pgrep -f`. When no socket is
//! reachable (old init still booted, daemon started with `--no-control-socket`)
//! the legacy `/proc` scan is used so nothing regresses.

use std::path::PathBuf;
use std::process::ExitCode;

use sysxinit_core::config::{self, set_enabled};
use sysxinit_core::control::{self, Response};
use sysxinit_core::log;
use sysxinit_core::paths::Paths;
use sysxinit_core::process;
use sysxinit_core::util::{is_executable, tail_file};

struct Cli {
    command: String,
    service: Option<String>,
    extra: Vec<String>,
    paths: Paths,
    socket: PathBuf,
    use_socket: bool,
    colour: Option<bool>,
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 2 {
        print_help();
        return ExitCode::FAILURE;
    }

    let mut cli = Cli {
        command: String::new(),
        service: None,
        extra: Vec::new(),
        paths: Paths::from_env(),
        socket: PathBuf::new(),
        use_socket: true,
        colour: None,
    };
    let mut positional = Vec::new();
    let mut i = 1;
    while i < args.len() {
        let arg = args[i].clone();
        let next = |i: &mut usize, flag: &str| -> Option<String> {
            *i += 1;
            args.get(*i).cloned().or_else(|| {
                eprintln!("initctl: {flag} needs a value");
                None
            })
        };
        match arg.as_str() {
            "-h" | "--help" => {
                print_help();
                return ExitCode::SUCCESS;
            }
            "--no-socket" | "--legacy" => cli.use_socket = false,
            "--socket" => {
                cli.socket = PathBuf::from(next(&mut i, "--socket").unwrap_or_default());
            }
            "--services-dir" => {
                cli.paths.services_dir =
                    PathBuf::from(next(&mut i, "--services-dir").unwrap_or_default());
            }
            "--log-dir" => {
                cli.paths.log_dir = PathBuf::from(next(&mut i, "--log-dir").unwrap_or_default());
            }
            "--run-dir" => {
                cli.paths.run_dir = PathBuf::from(next(&mut i, "--run-dir").unwrap_or_default());
            }
            "--disabled-dir" => {
                cli.paths.disabled_dir =
                    PathBuf::from(next(&mut i, "--disabled-dir").unwrap_or_default());
            }
            "--colour" | "--color" => {
                cli.colour = match next(&mut i, "--colour").as_deref() {
                    Some("always") => Some(true),
                    Some("never") => Some(false),
                    _ => None,
                };
            }
            other if other.starts_with('-') && other.len() > 1 => {
                eprintln!("initctl: unknown option {other:?}");
                print_help();
                return ExitCode::FAILURE;
            }
            other => positional.push(other.to_string()),
        }
        i += 1;
    }

    if cli.socket.as_os_str().is_empty() {
        cli.socket = cli.paths.control_socket();
    }
    let mut positional = positional.into_iter();
    cli.command = positional.next().unwrap_or_else(|| "help".into());
    cli.service = positional.next();
    cli.extra = positional.collect();

    log::autodetect_colour(cli.colour);

    // Is the daemon listening?
    let live = cli.use_socket && control::daemon_reachable(&cli.socket);

    match cli.command.as_str() {
        "status" => cmd_status(&cli, live),
        "list" => cmd_list(&cli, live),
        "start" => cmd_simple(&cli, live, |s| format!("start {s}")),
        "stop" => cmd_simple(&cli, live, |s| format!("stop {s}")),
        "restart" => cmd_simple(&cli, live, |s| format!("restart {s}")),
        "logs" => cmd_logs(&cli, live),
        "enable" => cmd_enable(&cli, true),
        "disable" => cmd_enable(&cli, false),
        "reload" => {
            let response = control::request(&cli.socket, "reload")
                .unwrap_or_else(|e| Response::err(e.to_string()));
            report(&response);
            exit_of(&response)
        }
        "help" | "--help" => {
            print_help();
            ExitCode::SUCCESS
        }
        "version" => {
            println!("sysXinit version {}", sysxinit_core::VERSION);
            match std::fs::read_to_string("/usr/share/tux.txt") {
                Ok(text) => print!("{text}"),
                Err(_) => {
                    if live {
                        if let Ok(r) = control::request(&cli.socket, "version") {
                            println!("{}", r.text());
                        }
                    }
                }
            }
            ExitCode::SUCCESS
        }
        other => {
            eprintln!("Unknown command: {other}");
            print_help();
            ExitCode::FAILURE
        }
    }
}

fn exit_of(response: &Response) -> ExitCode {
    if response.ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

fn report(response: &Response) {
    if !response.ok {
        for line in &response.body {
            eprintln!("initctl: {line}");
        }
    } else if !response.body.is_empty() {
        println!("{}", response.text());
    }
}

/// Run a one-shot command over the socket; falls back to the legacy path.
fn run_socket(cli: &Cli, live: bool, request: &str) -> Option<Response> {
    if !live {
        return None;
    }
    match control::request(&cli.socket, request) {
        Ok(r) => Some(r),
        Err(e) => {
            eprintln!("initctl: control socket failed ({e}), falling back to /proc");
            None
        }
    }
}

fn cmd_simple(cli: &Cli, live: bool, build: impl Fn(&str) -> String) -> ExitCode {
    let Some(service) = cli.service.as_deref() else {
        eprintln!("Error: Service name required");
        return ExitCode::FAILURE;
    };
    if let Some(response) = run_socket(cli, live, &build(service)) {
        report(&response);
        return exit_of(&response);
    }
    legacy_start_stop(cli, service, &cli.command)
}

fn cmd_logs(cli: &Cli, live: bool) -> ExitCode {
    let Some(service) = cli.service.as_deref() else {
        eprintln!("Error: Service name required");
        return ExitCode::FAILURE;
    };
    let lines: usize = cli.extra.first().and_then(|s| s.parse().ok()).unwrap_or(50);
    if let Some(response) = run_socket(cli, live, &format!("logs {service} {lines}")) {
        report(&response);
        return exit_of(&response);
    }
    let file = cli.paths.log_file(service);
    match tail_file(&file, lines) {
        Ok(body) => {
            for line in body {
                println!("{line}");
            }
            ExitCode::SUCCESS
        }
        Err(_) => {
            eprintln!("No log file found for '{service}'");
            ExitCode::FAILURE
        }
    }
}

fn cmd_enable(cli: &Cli, enable: bool) -> ExitCode {
    let Some(service) = cli.service.as_deref() else {
        eprintln!("Error: Service name required");
        return ExitCode::FAILURE;
    };
    match set_enabled(&cli.paths, service, enable) {
        Ok(_) => {
            let verb = if enable { "enabled" } else { "disabled" };
            log::ok(format!("{service} {verb}"));
            ExitCode::SUCCESS
        }
        Err(e) => {
            let verb = if enable { "enable" } else { "disable" };
            eprintln!("Error: Failed to {verb} service '{service}': {e}");
            ExitCode::FAILURE
        }
    }
}

fn cmd_status(cli: &Cli, live: bool) -> ExitCode {
    if let Some(response) = run_socket(
        cli,
        live,
        &match cli.service.as_deref() {
            Some(s) => format!("status {s}"),
            None => "status".to_string(),
        },
    ) {
        if !response.ok {
            report(&response);
            return ExitCode::FAILURE;
        }
        for line in &response.body {
            println!("{}", paint_status(line));
        }
        return ExitCode::SUCCESS;
    }

    // Legacy path.
    let services: Vec<String> = match cli.service.clone() {
        Some(s) => vec![s],
        None => config::scan_service_dir(&cli.paths.services_dir).unwrap_or_default(),
    };
    if services.is_empty() {
        println!("No services found in {}", cli.paths.services_dir.display());
        return ExitCode::SUCCESS;
    }
    for name in services {
        match find_pid(&cli.paths, &name) {
            Some(pid) => println!(
                "{} {} is running (PID: {pid})",
                coloured(log::GREEN, "●"),
                name
            ),
            None => println!("{} {} is stopped", coloured(log::RED, "●"), name),
        }
    }
    ExitCode::SUCCESS
}

fn cmd_list(cli: &Cli, live: bool) -> ExitCode {
    if let Some(response) = run_socket(cli, live, "list") {
        if !response.ok {
            report(&response);
            return ExitCode::FAILURE;
        }
        println!("Available services:");
        for line in &response.body {
            let st = Status::parse(line);
            let marker = if st.is_up() || st.state == "exited" {
                coloured(log::GREEN, "\u{25cf}")
            } else {
                coloured(log::RED, "\u{25cf}")
            };
            let pid = if st.pid == "-" {
                String::new()
            } else {
                format!(" (PID: {})", st.pid)
            };
            let procs: usize = st.get("procs").and_then(|v| v.parse().ok()).unwrap_or(0);
            let extra = if procs > 1 {
                format!(" [{procs} processes]")
            } else {
                String::new()
            };
            println!("  {marker} {:<24} {}{pid}{extra}", st.name, st.state);
        }
        return ExitCode::SUCCESS;
    }

    let services = config::scan_service_dir(&cli.paths.services_dir).unwrap_or_default();
    println!("Available services:");
    for s in services {
        println!("  {s}");
    }
    ExitCode::SUCCESS
}

/// One `status` line from the daemon.
///
/// Wire format: `name <TAB> state <TAB> pid <TAB> key=value ...`
#[derive(Debug, Default)]
struct Status {
    name: String,
    state: String,
    pid: String,
    fields: Vec<(String, String)>,
}

impl Status {
    fn parse(line: &str) -> Status {
        let mut it = line.split('\t');
        let name = it.next().unwrap_or("?").to_string();
        let state = it.next().unwrap_or("unknown").to_string();
        let pid = it.next().unwrap_or("-").to_string();
        let fields = it
            .filter_map(|f| f.split_once('='))
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        Status {
            name,
            state,
            pid,
            fields,
        }
    }

    fn get(&self, key: &str) -> Option<&str> {
        self.fields
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
    }

    fn is_up(&self) -> bool {
        matches!(self.state.as_str(), "running" | "starting")
    }
}

/// Render a status line for humans.
///
/// The daemon reports what it actually knows: which pid to look at, how many
/// processes belong to the service (a daemonising script keeps running after
/// its pid is gone), and the last exit status.
fn paint_status(line: &str) -> String {
    let st = Status::parse(line);
    let marker = match st.state.as_str() {
        "running" | "exited" => coloured(log::GREEN, "\u{25cf}"),
        "starting" | "stopping" => coloured(log::YELLOW, "\u{25cf}"),
        _ => coloured(log::RED, "\u{25cf}"),
    };

    let procs: usize = st.get("procs").and_then(|v| v.parse().ok()).unwrap_or(0);
    let daemonised = st.get("daemonised") == Some("yes");
    let exit = st.get("last-exit");

    let detail = match st.state.as_str() {
        "running" | "starting" | "stopping" => {
            let mut d = String::new();
            if st.pid != "-" {
                d.push_str(&format!(" (PID: {}", st.pid));
                if procs > 1 {
                    d.push_str(&format!(", {procs} processes"));
                }
                if daemonised {
                    d.push_str(", daemonised");
                }
                d.push(')');
            } else if procs > 1 {
                d.push_str(&format!(" ({procs} processes)"));
            }
            format!("is {}{d}", st.state)
        }
        "exited" => match exit {
            Some(e) => format!("has exited successfully ({e})"),
            None => "has exited".to_string(),
        },
        "failed" => match exit {
            Some(e) => format!("failed ({e})"),
            None => "failed".to_string(),
        },
        "gave-up" => {
            let n = st.get("restarts").unwrap_or("?");
            match exit {
                Some(e) => format!("gave up restarting after {n} attempt(s) ({e})"),
                None => format!("gave up restarting after {n} attempt(s)"),
            }
        }
        _ => match exit {
            // A stopped service that was never started has no exit status.
            Some(e) if e != "exit code 0" => format!("is stopped ({e})"),
            _ => "is stopped".to_string(),
        },
    };

    let mut out = format!("{marker} {} {detail}", st.name);
    if let Some(r) = st.get("restarts") {
        if st.state != "gave-up" {
            out.push_str(&format!("  [restarts={r}]"));
        }
    }
    if let Some(u) = st.get("uptime") {
        out.push_str(&format!("  [uptime={u}]"));
    }
    if st.get("tracked-by") == Some("session") && procs == 0 && st.state == "running" {
        out.push_str("  [warning: process tracking is approximate]");
    }
    out
}

fn coloured(colour: &str, text: &str) -> String {
    if log::colour_enabled() {
        format!("{colour}{text}{}", log::RESET)
    } else {
        text.to_string()
    }
}

/// Legacy: find the pid of a service by scanning `/proc` for its script path.
fn find_pid(paths: &Paths, service: &str) -> Option<libc::pid_t> {
    let script = if service.contains('/') {
        PathBuf::from(service)
    } else {
        paths.services_dir.join(service)
    };
    let needle = script.display().to_string();
    process::find_pids_by_cmdline(&needle).into_iter().next()
}

fn legacy_start_stop(cli: &Cli, service: &str, action: &str) -> ExitCode {
    let script = if service.contains('/') {
        PathBuf::from(service)
    } else {
        cli.paths.services_dir.join(service)
    };
    if !is_executable(&script) {
        eprintln!("Error: Service '{service}' not found or not executable");
        return ExitCode::FAILURE;
    }
    let running = find_pid(&cli.paths, service);

    match action {
        "start" => {
            if running.is_some() {
                println!("Service '{service}' is already running");
                return ExitCode::SUCCESS;
            }
            println!("Starting {service}...");
            if spawn_script(&script, "start").is_none() {
                return ExitCode::FAILURE;
            }
            std::thread::sleep(std::time::Duration::from_millis(500));
            if find_pid(&cli.paths, service).is_some() {
                println!(
                    "{} {service} started successfully",
                    coloured(log::GREEN, "✓")
                );
                ExitCode::SUCCESS
            } else {
                println!("{} {service} failed to start", coloured(log::RED, "✗"));
                ExitCode::FAILURE
            }
        }
        "stop" => {
            let Some(pid) = running else {
                println!("Service '{service}' is not running");
                return ExitCode::SUCCESS;
            };
            println!("Stopping {service}...");
            let _ = process::kill_signal(pid, libc::SIGTERM);
            for _ in 0..20 {
                std::thread::sleep(std::time::Duration::from_millis(100));
                if find_pid(&cli.paths, service).is_none() {
                    println!("{} {service} stopped", coloured(log::GREEN, "✓"));
                    return ExitCode::SUCCESS;
                }
            }
            if let Some(pid) = find_pid(&cli.paths, service) {
                let _ = process::kill_signal(pid, libc::SIGKILL);
                println!("{} {service} force killed", coloured(log::YELLOW, "⚠"));
            }
            ExitCode::SUCCESS
        }
        "restart" => {
            let _ = legacy_start_stop(cli, service, "stop");
            std::thread::sleep(std::time::Duration::from_millis(300));
            legacy_start_stop(cli, service, "start")
        }
        _ => ExitCode::FAILURE,
    }
}

/// Run `script <action>` and wait for it (legacy helper).
fn spawn_script(script: &std::path::Path, action: &str) -> Option<libc::pid_t> {
    let spec = process::ChildSpec {
        program: script.to_path_buf(),
        args: vec![action.to_string()],
        env: Vec::new(),
        log_path: PathBuf::from("/dev/null"),
        setsid: true,
        stdin_null: true,
        cgroup_fd: None,
    };
    process::spawn(&spec).ok()
}

fn print_help() {
    println!(
        "{}initctl - sysXinit Control Tool{}",
        if log::colour_enabled() { log::CYAN } else { "" },
        if log::colour_enabled() {
            log::RESET
        } else {
            ""
        }
    );
    println!();
    println!("Usage: initctl COMMAND [SERVICE] [OPTIONS]");
    println!();
    println!("Commands:");
    println!("  status [service]    Show service status");
    println!("  start <service>     Start a service");
    println!("  stop <service>      Stop a service");
    println!("  restart <service>   Restart a service");
    println!("  logs <service> [N]  Show the last N lines of a service log (default 50)");
    println!("  list                List all services");
    println!("  enable <service>    Move a service back into the services directory");
    println!("  disable <service>   Move a service out of the services directory");
    println!("  reload              Ask the running init to rescan the services directory");
    println!("  version             Show version information");
    println!("  help                Show this help");
    println!();
    println!("Options:");
    println!("  --no-socket         Never use the control socket (legacy /proc scan)");
    println!("  --socket <PATH>     Control socket path [default: /run/sysxinit/control.sock]");
    println!("  --services-dir DIR  [default: /etc/rc.d]");
    println!("  --log-dir DIR       [default: /var/log/sysxinit]");
    println!("  --run-dir DIR       [default: /run/sysxinit]");
    println!("  --disabled-dir DIR  Where 'disable' parks a service");
    println!("                      [default: /etc/tux.services.disabled.d]");
    println!("  --colour <auto|always|never>");
    println!();
    println!("Examples:");
    println!("  initctl status");
    println!("  initctl status 00-udev");
    println!("  initctl start network");
    println!("  initctl logs udev 200");
}
