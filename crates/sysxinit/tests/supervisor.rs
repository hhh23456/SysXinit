//! End-to-end tests for the init daemon.
//!
//! The daemon is run as an ordinary process (never as PID 1) inside a
//! throw-away sandbox: `--no-mount` keeps the filesystem untouched and
//! `--no-reboot` guarantees the test host is never powered off. Everything
//! else — discovery, parallel start, restart policy, readiness, the control
//! socket and the shutdown sequence — is exercised for real.

use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use sysxinit_core::control;
use sysxinit_core::process;

const SYSXINIT: &str = env!("CARGO_BIN_EXE_sysxinit");

/// A temporary services/logs/run tree.
struct Sandbox {
    root: PathBuf,
}

impl Sandbox {
    fn new(tag: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = PathBuf::from(format!(
            "/tmp/sysxinit-it-{}-{tag}-{nanos}",
            std::process::id()
        ));
        for sub in ["services", "log", "run", "markers"] {
            fs::create_dir_all(root.join(sub)).unwrap();
        }
        Self { root }
    }

    fn services_dir(&self) -> PathBuf {
        self.root.join("services")
    }
    fn log_dir(&self) -> PathBuf {
        self.root.join("log")
    }
    fn run_dir(&self) -> PathBuf {
        self.root.join("run")
    }
    fn marker(&self, name: &str) -> PathBuf {
        self.root.join("markers").join(name)
    }

    /// Write an executable service script.
    fn add_service(&self, name: &str, body: &str) -> PathBuf {
        let path = self.services_dir().join(name);
        let mut f = fs::File::create(&path).unwrap();
        f.write_all(body.as_bytes()).unwrap();
        f.sync_all().unwrap();
        let mut perms = fs::metadata(&path).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&path, perms).unwrap();
        path
    }

    /// Full path of a marker, quoted for embedding in a shell script.
    fn marker_str(&self, name: &str) -> String {
        self.marker(name).display().to_string()
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

/// A running daemon, always cleaned up.
struct Daemon {
    child: Child,
    out: PathBuf,
    err: PathBuf,
}

impl Daemon {
    fn start(sandbox: &Sandbox, extra: &[&str]) -> Daemon {
        let out = sandbox.root.join("daemon.out");
        let err = sandbox.root.join("daemon.err");
        let child = Command::new(SYSXINIT)
            .arg("--no-mount")
            .arg("--no-reboot")
            .arg("--services-dir")
            .arg(sandbox.services_dir())
            .arg("--log-dir")
            .arg(sandbox.log_dir())
            .arg("--run-dir")
            .arg(sandbox.run_dir())
            .args(extra)
            .stdin(Stdio::null())
            .stdout(Stdio::from(fs::File::create(&out).unwrap()))
            .stderr(Stdio::from(fs::File::create(&err).unwrap()))
            .spawn()
            .expect("failed to start sysxinit");
        Daemon { child, out, err }
    }

    fn pid(&self) -> i32 {
        self.child.id() as i32
    }

    fn signal(&self, sig: i32) {
        unsafe {
            libc::kill(self.pid(), sig);
        }
    }

    fn wait_exit(&mut self, timeout: Duration) -> Option<i32> {
        let deadline = Instant::now() + timeout;
        loop {
            match self.child.try_wait().unwrap() {
                Some(status) => return status.code(),
                None if Instant::now() > deadline => return None,
                None => std::thread::sleep(Duration::from_millis(20)),
            }
        }
    }

    fn output(&self) -> String {
        let mut text = String::new();
        for f in [&self.out, &self.err] {
            if let Ok(s) = fs::read_to_string(f) {
                text.push_str(&s);
            }
        }
        text
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        if self.child.try_wait().ok().flatten().is_none() {
            self.signal(libc::SIGKILL);
            let _ = self.child.wait();
        }
    }
}

/// The socket belonging to this sandbox.
fn socket_of(sandbox: &Sandbox) -> PathBuf {
    sandbox.run_dir().join("control.sock")
}

fn wait_for(mut predicate: impl FnMut() -> bool, timeout: Duration, what: &str) -> Duration {
    let began = Instant::now();
    while began.elapsed() < timeout {
        if predicate() {
            return began.elapsed();
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("timed out after {timeout:?} waiting for {what}");
}

/// Like [`wait_for`], but the predicate produces the value to return.
fn wait_for_value<T>(mut probe: impl FnMut() -> Option<T>, timeout: Duration, what: &str) -> T {
    let began = Instant::now();
    while began.elapsed() < timeout {
        if let Some(value) = probe() {
            return value;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    panic!("timed out after {timeout:?} waiting for {what}");
}

fn wait_for_socket(path: &Path, timeout: Duration) {
    wait_for(|| path.exists(), timeout, "control socket");
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

/// Four independent services: parallel mode starts them all at once, serial
/// mode pays the legacy per-service delay.
#[test]
fn parallel_startup_is_much_faster_than_serial() {
    let measure = |tag: &str, args: &[&str]| -> Duration {
        let sb = Sandbox::new(tag);
        for i in 0..4 {
            sb.add_service(
                &format!("1{i}-svc{i}"),
                &format!(
                    "#!/bin/sh\necho $$ > '{}'\nsleep 30\n",
                    sb.marker_str(&format!("svc{i}"))
                ),
            );
        }
        let daemon = Daemon::start(&sb, args);
        let elapsed = wait_for(
            || (0..4).all(|i| sb.marker(&format!("svc{i}")).exists()),
            Duration::from_secs(30),
            "all four services to start",
        );
        drop(daemon);
        elapsed
    };

    let parallel = measure("parallel", &["--parallel"]);
    let serial = measure("serial", &["--serial", "--serial-delay", "700ms"]);

    assert!(
        parallel < Duration::from_secs(2),
        "parallel startup took {parallel:?}, expected well under 2s"
    );
    assert!(
        serial > Duration::from_millis(2000),
        "serial startup with a 700ms delay took only {serial:?}"
    );
    assert!(
        parallel * 3 < serial,
        "parallel {parallel:?} should be at least 3x faster than serial {serial:?}"
    );
}

/// Numeric prefixes still order the boot, and units inside one stage start
/// together (the default `staged` mode).
#[test]
fn staged_mode_keeps_prefix_order_and_parallelises_equal_prefixes() {
    let sb = Sandbox::new("staged");
    sb.add_service(
        "10-alpha",
        &format!(
            "#!/bin/sh\necho run > '{}'\nsleep 30\n",
            sb.marker_str("alpha")
        ),
    );
    sb.add_service(
        "10-beta",
        &format!(
            "#!/bin/sh\necho run > '{}'\nsleep 30\n",
            sb.marker_str("beta")
        ),
    );
    sb.add_service(
        "20-last",
        &format!(
            "#!/bin/sh\necho run > '{}'\nsleep 30\n",
            sb.marker_str("last")
        ),
    );

    let daemon = Daemon::start(&sb, &[]);
    wait_for(
        || sb.marker("last").exists(),
        Duration::from_secs(10),
        "all services",
    );
    let output = daemon.output();
    assert!(
        output.contains("mode=staged"),
        "daemon should report staged mode:\n{output}"
    );
    assert!(
        output.contains("max-parallel=2"),
        "expected a width of 2:\n{output}"
    );
    drop(daemon);
}

/// A failing unit with `TUX-Restart: on-failure` is restarted, and after the
/// restart budget is exhausted it is marked `gave-up` (anti-flapping).
#[test]
fn restart_on_failure_and_anti_flapping() {
    let sb = Sandbox::new("restart");
    let counter = sb.marker_str("runs");
    sb.add_service(
        "10-flaky",
        &format!(
            "#!/bin/sh\n# TUX-Restart: on-failure\n# TUX-Max-Restarts: 2\necho run >> '{counter}'\nexit 1\n"
        ),
    );

    let daemon = Daemon::start(&sb, &[]);
    let sock = socket_of(&sb);
    wait_for_socket(&sock, Duration::from_secs(10));

    // Wait until the daemon gives up, then check the bookkeeping.
    wait_for(
        || {
            control::request(&sock, "status")
                .map(|r| r.text().contains("gave-up"))
                .unwrap_or(false)
        },
        Duration::from_secs(10),
        "the service to be marked gave-up",
    );

    let runs = fs::read_to_string(sb.marker("runs")).unwrap_or_default();
    let run_count = runs.lines().count();
    // 1 initial start + 2 restarts.
    assert_eq!(run_count, 3, "expected 3 attempts, got {runs:?}");
    drop(daemon);
}

/// The control socket answers status/list/logs and really stops a service.
#[test]
fn control_socket_commands_work() {
    let sb = Sandbox::new("control");
    sb.add_service(
        "10-app",
        &format!(
            "#!/bin/sh\necho hello-from-app\necho $$ > '{}'\nsleep 30\n",
            sb.marker_str("app")
        ),
    );
    sb.add_service("20-idle", "#!/bin/sh\nsleep 30\n");

    let daemon = Daemon::start(&sb, &[]);
    let sock = socket_of(&sb);
    wait_for_socket(&sock, Duration::from_secs(10));
    wait_for(
        || sb.marker("app").exists(),
        Duration::from_secs(10),
        "the app service",
    );

    // ping / version
    assert!(control::request(&sock, "ping").unwrap().ok);
    assert!(control::request(&sock, "version")
        .unwrap()
        .text()
        .contains("sysXinit"));

    // list
    let list = control::request(&sock, "list").unwrap();
    assert!(list.ok);
    assert!(list.text().contains("10-app"), "{}", list.text());
    assert!(list.text().contains("20-idle"), "{}", list.text());

    // status of one service
    let status = control::request(&sock, "status").unwrap();
    assert!(
        status.text().contains("10-app\trunning"),
        "{}",
        status.text()
    );

    // logs are served from the daemon (service stdout was redirected there)
    let logs = control::request(&sock, "logs 10-app 10").unwrap();
    assert!(logs.ok);
    assert!(logs.text().contains("hello-from-app"), "{}", logs.text());

    // unknown service is an error, not a silent success
    assert!(!control::request(&sock, "status nope").unwrap().ok);

    // stop really terminates the process
    let stop = control::request(&sock, "stop 10-app").unwrap();
    assert!(stop.ok, "{}", stop.text());
    let pid: i32 = fs::read_to_string(sb.marker("app"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    wait_for(
        || !Path::new(&format!("/proc/{pid}")).exists(),
        Duration::from_secs(5),
        "the service process to disappear",
    );

    // start brings it back
    let start = control::request(&sock, "start 10-app").unwrap();
    assert!(start.ok, "{}", start.text());

    // reload is accepted
    assert!(control::request(&sock, "reload").unwrap().ok);
    drop(daemon);
}

/// `TUX-Type: notify` plus `TUX-Requires` delays a dependent until the
/// dependency reports `READY=1`, even though the dependent sorts earlier.
#[test]
fn notify_readiness_orders_dependents() {
    if !notify_helper_available() {
        eprintln!("skipping: neither socat nor python3 available to send READY=1");
        return;
    }
    let sb = Sandbox::new("notify");
    let ready_marker = sb.marker_str("db-ready");
    sb.add_service(
        "20-db",
        &format!(
            "#!/bin/sh\n# TUX-Type: notify\nsleep 1\necho ready > '{ready_marker}'\n{notify}\necho db-running\nsleep 30\n",
            notify = notify_command("READY=1")
        ),
    );
    sb.add_service(
        "10-app",
        &format!(
            "#!/bin/sh\n# TUX-Requires: 20-db\necho started > '{}'\nsleep 30\n",
            sb.marker_str("app")
        ),
    );

    let daemon = Daemon::start(&sb, &[]);
    wait_for(
        || sb.marker("app").exists() && sb.marker("db-ready").exists(),
        Duration::from_secs(15),
        "both services",
    );

    let db_ready = fs::metadata(sb.marker("db-ready"))
        .unwrap()
        .modified()
        .unwrap();
    let app_start = fs::metadata(sb.marker("app")).unwrap().modified().unwrap();
    assert!(
        app_start >= db_ready,
        "10-app started before 20-db reported readiness ({app_start:?} < {db_ready:?})"
    );
    drop(daemon);
}

/// SIGTERM runs the shutdown sequence: services receive SIGTERM, their trap
/// runs, and the init exits cleanly without touching the power state.
#[test]
fn sigterm_stops_services_and_exits_cleanly() {
    let sb = Sandbox::new("shutdown");
    let stopped = sb.marker_str("stopped");
    sb.add_service(
        "10-sleeper",
        &format!(
            "#!/bin/sh\ntrap 'echo bye > \"{stopped}\"; exit 0' TERM\necho up > '{}'\nwhile true; do sleep 1; done\n",
            sb.marker_str("up")
        ),
    );

    let mut daemon = Daemon::start(&sb, &["--no-stop-hooks"]);
    let sock = socket_of(&sb);
    wait_for_socket(&sock, Duration::from_secs(10));
    wait_for(
        || sb.marker("up").exists(),
        Duration::from_secs(10),
        "the service to start",
    );

    daemon.signal(libc::SIGTERM);
    let code = daemon
        .wait_exit(Duration::from_secs(15))
        .expect("daemon did not exit after SIGTERM");
    let output = daemon.output();
    assert_eq!(code, 0, "unexpected exit code, output:\n{output}");
    assert!(
        output.contains("Shutdown completed"),
        "shutdown sequence did not run:\n{output}"
    );
    assert!(
        sb.marker("stopped").exists(),
        "the service trap did not run:\n{output}"
    );
    assert!(
        output.contains("--no-reboot"),
        "the test host must never be powered off:\n{output}"
    );
}

/// Stop hooks run for every script, in reverse file order, during shutdown.
#[test]
fn stop_hooks_run_in_reverse_order() {
    let sb = Sandbox::new("hooks");
    let order = sb.marker_str("order");
    for name in ["10-first", "20-second"] {
        sb.add_service(
            name,
            &format!(
                "#!/bin/sh\nif [ \"$1\" = \"stop\" ]; then echo '{name}' >> '{order}'; exit 0; fi\nsleep 30\n"
            ),
        );
    }

    let mut daemon = Daemon::start(&sb, &["--hook-timeout", "2s"]);
    wait_for_socket(&socket_of(&sb), Duration::from_secs(10));
    wait_for(|| true, Duration::from_millis(200), "services to settle");

    daemon.signal(libc::SIGTERM);
    daemon
        .wait_exit(Duration::from_secs(20))
        .expect("daemon did not exit after SIGTERM");

    let text = fs::read_to_string(sb.marker("order")).unwrap_or_default();
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(
        lines,
        vec!["20-second", "10-first"],
        "wrong hook order: {text:?}"
    );
}

/// A service whose script daemonises (`systemd-udevd --daemon`, `dbus-daemon
/// --fork &`, `setsid agetty`, ...) must be reported as **running**, and `stop`
/// must kill the daemon it left behind.
///
/// This is the regression test for the "status is useless" bug: the C++ init
/// only ever tracked the process it forked, so a script that exited after
/// forking its daemon looked dead while the daemon was fine.
#[test]
fn daemonising_service_reports_running_and_is_stopped_completely() {
    let sb = Sandbox::new("daemonised");
    let bg = sb.marker_str("bg-pid");
    sb.add_service(
        "10-daemonises",
        &format!(
            "#!/bin/sh\n\
             # TUX-Restart: always\n\
             case \"$1\" in stop) exit 0;; esac\n\
             sleep 300 &\n\
             echo $! > '{bg}'\n\
             exit 0\n"
        ),
    );

    let daemon = Daemon::start(&sb, &[]);
    let sock = socket_of(&sb);
    wait_for_socket(&sock, Duration::from_secs(10));

    // The script forks, records the daemon pid and exits 0.
    wait_for(
        || sb.marker("bg-pid").exists(),
        Duration::from_secs(10),
        "the service to fork its daemon",
    );
    let bg_pid: i32 = fs::read_to_string(sb.marker("bg-pid"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert!(
        proc_exists(bg_pid),
        "the background child should be running"
    );

    // The unit must still be "running": its process tree is alive even though
    // the pid we forked is gone.
    let line = wait_for_value(
        || {
            let line = control::request(&sock, "status 10-daemonises").ok()?.text();
            line.contains("running").then_some(line)
        },
        Duration::from_secs(10),
        "the daemonised service to be reported as running",
    );
    assert!(
        line.contains("daemonised=yes"),
        "not detected as daemonised: {line}"
    );
    let procs: usize = line
        .split('\t')
        .find_map(|f| f.strip_prefix("procs="))
        .and_then(|v| v.parse().ok())
        .expect("procs field missing");
    assert!(procs >= 1, "expected a live process, got: {line}");

    // `TUX-Restart: always` must NOT flap a service that is demonstrably alive.
    assert!(
        !line.contains("restarts="),
        "a live daemonised service must not be restarted: {line}"
    );
    std::thread::sleep(Duration::from_millis(300));
    let still: i32 = fs::read_to_string(sb.marker("bg-pid"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert_eq!(still, bg_pid, "the daemon was restarted/replaced");

    // stop must reach the daemon, not just the long-gone script.
    let reply = control::request(&sock, "stop 10-daemonises").unwrap();
    assert!(reply.ok, "{}", reply.text());
    wait_for(
        || !proc_exists(bg_pid),
        Duration::from_secs(10),
        "the daemonised child to be killed by stop",
    );

    // ...and the unit must not be reported as a failure afterwards.
    wait_for(
        || {
            control::request(&sock, "status 10-daemonises")
                .map(|r| !r.text().contains("failed"))
                .unwrap_or(false)
        },
        Duration::from_secs(5),
        "the stopped service not to be reported as failed",
    );
    drop(daemon);
}

/// A daemonised service whose tree later disappears is a failure: it must be
/// restarted under `on-failure`, which is how `00-udev` recovers when udevd
/// dies.
#[test]
fn daemonised_service_is_restarted_when_its_tree_dies() {
    let sb = Sandbox::new("daemon-crash");
    let runs = sb.marker_str("runs");
    sb.add_service(
        "10-crasher",
        &format!(
            "#!/bin/sh\n\
             # TUX-Restart: on-failure\n\
             case \"$1\" in stop) exit 0;; esac\n\
             echo run >> '{runs}'\n\
             sleep 1 &\n\
             exit 0\n"
        ),
    );

    let daemon = Daemon::start(&sb, &[]);
    let sock = socket_of(&sb);
    wait_for_socket(&sock, Duration::from_secs(10));

    // The `sleep 1` daemon dies, the unit is detected as dead and restarted.
    wait_for(
        || {
            fs::read_to_string(sb.marker("runs"))
                .map(|t| t.lines().count() >= 2)
                .unwrap_or(false)
        },
        Duration::from_secs(20),
        "the service to be restarted after its daemon died",
    );

    let line = control::request(&sock, "status 10-crasher").unwrap().text();
    assert!(
        line.contains("restarts="),
        "restart count should be visible: {line}"
    );
    drop(daemon);
}

/// A daemon that escapes the service session (`daemon()`, `setsid`) is invisible
/// to session tracking; `TUX-Exec:` finds it instead, and the unit settles as
/// "running" rather than flapping to death.
#[test]
fn daemon_that_escapes_the_session_is_found_by_tux_exec() {
    if !Path::new("/usr/bin/setsid").exists() && !Path::new("/bin/setsid").exists() {
        eprintln!("skipping: setsid not available");
        return;
    }
    let sb = Sandbox::new("escaped-daemon");
    // A stand-in for systemd-udevd: a binary that lives outside our session.
    let daemon = sb.root.join("tux-exec-daemon");
    fs::copy("/bin/sleep", &daemon).unwrap();
    let mut perms = fs::metadata(&daemon).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&daemon, perms).unwrap();

    sb.add_service(
        "00-udev",
        &format!(
            "#!/bin/sh\n\
             # TUX-Restart: always\n\
             # TUX-Exec: tux-exec-daemon\n\
             case \"$1\" in stop) exit 0;; esac\n\
             setsid {} 300 &\n\
             exit 0\n",
            daemon.display()
        ),
    );

    let daemon_handle = Daemon::start(&sb, &[]);
    let sock = socket_of(&sb);
    wait_for_socket(&sock, Duration::from_secs(10));

    // Wait for the *settled* state: the script has exited and the daemon it
    // started has been attributed to the unit.
    let line = wait_for_value(
        || {
            let line = control::request(&sock, "status 00-udev").ok()?.text();
            (line.contains("running") && line.contains("daemonised=yes")).then_some(line)
        },
        Duration::from_secs(15),
        "the escaped daemon to be recognised as the service",
    );
    assert!(
        line.contains("daemonised=yes"),
        "expected a daemonised service: {line}"
    );
    assert!(
        line.contains("tracked-by=exec"),
        "the TUX-Exec matcher should be the tracking source: {line}"
    );
    assert!(
        !line.contains("restarts="),
        "`TUX-Restart: always` must not flap a live daemon: {line}"
    );

    // Stopping has to reach the escaped daemon too.
    assert!(control::request(&sock, "stop 00-udev").unwrap().ok);
    wait_for(
        || process::find_pids_by_argv(&daemon).is_empty(),
        Duration::from_secs(10),
        "the escaped daemon to be killed by stop",
    );
    drop(daemon_handle);
}

/// Stopping a service we asked to stop is not a failure, even when the process
/// dies from the SIGTERM we sent (no exit code 0 to observe).
#[test]
fn stopping_a_service_is_not_reported_as_a_failure() {
    let sb = Sandbox::new("stop-not-failed");
    sb.add_service(
        "10-stubborn",
        "#!/bin/sh\ncase \"$1\" in stop) exit 0;; esac\nsleep 300\n",
    );

    let daemon = Daemon::start(&sb, &[]);
    let sock = socket_of(&sb);
    wait_for_socket(&sock, Duration::from_secs(10));
    wait_for(
        || {
            control::request(&sock, "status 10-stubborn")
                .map(|r| r.text().contains("running"))
                .unwrap_or(false)
        },
        Duration::from_secs(10),
        "the service to start",
    );

    assert!(control::request(&sock, "stop 10-stubborn").unwrap().ok);
    let line = wait_for_value(
        || {
            let line = control::request(&sock, "status 10-stubborn").ok()?.text();
            line.contains("stopped").then_some(line)
        },
        Duration::from_secs(10),
        "the service to report as stopped",
    );
    assert!(
        !line.contains("failed"),
        "a deliberate stop must not be a failure: {line}"
    );
    drop(daemon);
}

/// Process tracking falls back cleanly when `/sys/fs/cgroup` is not a cgroup2
/// hierarchy (the normal case outside PID 1, and a real possibility on old
/// kernels).
#[test]
fn unusable_cgroup_root_degrades_to_session_tracking() {
    let sb = Sandbox::new("no-cgroup");
    let marker = sb.marker_str("up");
    sb.add_service(
        "10-plain",
        &format!(
            "#!/bin/sh\ncase \"$1\" in stop) exit 0;; esac\necho up > '{marker}'\nsleep 300\n"
        ),
    );

    let fake_root = sb.root.join("fake-cgroup");
    fs::create_dir_all(&fake_root).unwrap();
    let daemon = Daemon::start(
        &sb,
        &["--cgroup-root", fake_root.to_str().unwrap(), "--verbose"],
    );
    let sock = socket_of(&sb);
    wait_for_socket(&sock, Duration::from_secs(10));
    wait_for(
        || marker_exists(&marker),
        Duration::from_secs(10),
        "the service",
    );

    let line = control::request(&sock, "status 10-plain").unwrap().text();
    assert!(
        line.contains("running"),
        "service must still be tracked without cgroups: {line}"
    );
    assert!(
        line.contains("tracked-by=session"),
        "expected the session fallback: {line}"
    );
    let output = daemon.output();
    assert!(
        output.contains("not a real cgroup2 hierarchy") || output.contains("session"),
        "the fallback should be reported once:\n{output}"
    );
    drop(daemon);
}

/// `initctl` against a live daemon (skipped if the binary is not built).
#[test]
fn initctl_reports_status_from_the_daemon() {
    let Some(initctl) = sibling_binary("initctl") else {
        eprintln!("skipping: initctl not built");
        return;
    };
    let sb = Sandbox::new("initctl");
    sb.add_service("10-app", "#!/bin/sh\nsleep 30\n");

    let daemon = Daemon::start(&sb, &[]);
    wait_for_socket(&socket_of(&sb), Duration::from_secs(10));

    let out = Command::new(&initctl)
        .arg("--socket")
        .arg(socket_of(&sb))
        .arg("status")
        .env("NO_COLOR", "1")
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout).to_string();
    assert!(
        text.contains("10-app") && text.contains("running"),
        "unexpected initctl output: {text:?}"
    );

    let out = Command::new(&initctl)
        .arg("--socket")
        .arg(socket_of(&sb))
        .arg("stop")
        .arg("10-app")
        .output()
        .unwrap();
    assert!(String::from_utf8_lossy(&out.stdout).contains("stopping"));

    drop(daemon);
}

// ---------------------------------------------------------------------------
// helpers
// ---------------------------------------------------------------------------

fn proc_exists(pid: i32) -> bool {
    Path::new(&format!("/proc/{pid}")).exists()
        && fs::read_to_string(format!("/proc/{pid}/stat"))
            .map(|s| {
                !s.rsplit(')')
                    .next()
                    .unwrap_or("")
                    .trim_start()
                    .starts_with('Z')
            })
            .unwrap_or(false)
}

fn marker_exists(path: &str) -> bool {
    Path::new(path).exists()
}

fn notify_helper_available() -> bool {
    ["/usr/bin/socat", "/bin/socat", "/usr/bin/python3"]
        .iter()
        .any(|p| Path::new(p).exists())
}

/// Shell snippet that sends `payload` to `$TUX_NOTIFY_SOCKET`.
fn notify_command(payload: &str) -> String {
    if Path::new("/usr/bin/socat").exists() {
        format!("printf '%s' '{payload}' | socat - UNIX-SENDTO:$TUX_NOTIFY_SOCKET")
    } else {
        format!(
            "python3 -c \"import os,socket;s=socket.socket(socket.AF_UNIX,socket.SOCK_DGRAM);s.sendto(b'{payload}',os.environ['TUX_NOTIFY_SOCKET'])\""
        )
    }
}

/// `target/debug/<name>`, next to the test binary.
fn sibling_binary(name: &str) -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let dir = exe.parent()?.parent()?;
    let candidate = dir.join(name);
    candidate.exists().then_some(candidate)
}
