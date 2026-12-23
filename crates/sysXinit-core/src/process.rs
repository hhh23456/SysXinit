//! Process handling: fork/exec of service scripts, waiting, signalling.
//!
//! Everything between `fork()` and `execve()` is written to be
//! async-signal-safe: no allocation, no locks, only libc calls on buffers that
//! were prepared before the fork.

use std::ffi::CString;
use std::fs;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use crate::util::cstr;

/// Everything needed to launch one service.
#[derive(Clone, Debug)]
pub struct ChildSpec {
    pub program: PathBuf,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
    pub log_path: PathBuf,
    /// Start the child in its own session (default, like every other init).
    pub setsid: bool,
    /// Give the child `/dev/null` as stdin (default).
    ///
    /// Leaving the console as stdin lets *any* service that reads stdin steal
    /// keystrokes from the getty running on the same VT — which showed up as
    /// "password check failed" at the login prompt on Debian. systemd starts
    /// services with `StandardInput=null` for exactly this reason.
    pub stdin_null: bool,
    /// Pre-opened `cgroup.procs` fd: the child moves itself into that cgroup
    /// before `execve`, which closes the race where a daemonising script forks
    /// before the parent could have attached it.
    pub cgroup_fd: Option<libc::c_int>,
}

/// Exit status of a reaped child.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ExitStatus {
    pub code: Option<i32>,
    pub signal: Option<i32>,
}

impl ExitStatus {
    pub fn success(&self) -> bool {
        matches!(self.code, Some(0))
    }

    pub fn failed(&self) -> bool {
        !self.success()
    }

    pub fn describe(&self) -> String {
        match (self.code, self.signal) {
            (Some(c), _) => format!("exit code {c}"),
            (None, Some(s)) => format!("killed by {}", signal_name(s)),
            _ => "unknown status".to_string(),
        }
    }

    pub fn parse(raw: libc::c_int) -> Self {
        if libc::WIFEXITED(raw) {
            Self {
                code: Some(libc::WEXITSTATUS(raw)),
                signal: None,
            }
        } else if libc::WIFSIGNALED(raw) {
            Self {
                code: None,
                signal: Some(libc::WTERMSIG(raw)),
            }
        } else {
            Self {
                code: None,
                signal: None,
            }
        }
    }
}

pub fn signal_name(sig: i32) -> &'static str {
    match sig {
        libc::SIGHUP => "SIGHUP",
        libc::SIGINT => "SIGINT",
        libc::SIGQUIT => "SIGQUIT",
        libc::SIGKILL => "SIGKILL",
        libc::SIGTERM => "SIGTERM",
        libc::SIGSEGV => "SIGSEGV",
        libc::SIGPIPE => "SIGPIPE",
        libc::SIGABRT => "SIGABRT",
        _ => "a signal",
    }
}

/// Fork and exec a service, wiring stdout/stderr to its log file.
///
/// Returns the child pid in the parent; the child never returns.
pub fn spawn(spec: &ChildSpec) -> io::Result<libc::pid_t> {
    // ---- prepare everything before forking (no allocation in the child) ----
    let program = cstr(&spec.program)?;
    let log_path = cstr(&spec.log_path)?;

    let mut argv: Vec<CString> = Vec::with_capacity(spec.args.len() + 2);
    argv.push(
        CString::new(spec.program.as_os_str().as_bytes())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "invalid program path"))?,
    );
    for arg in &spec.args {
        argv.push(
            CString::new(arg.as_bytes()).map_err(|_| {
                io::Error::new(io::ErrorKind::InvalidInput, "argument contains NUL")
            })?,
        );
    }
    let mut argv_ptrs: Vec<*const libc::c_char> = argv.iter().map(|c| c.as_ptr()).collect();
    argv_ptrs.push(std::ptr::null());

    // Environment: inherit, then apply overrides (later wins in execv? no —
    // duplicates are ambiguous, so replace explicitly).
    let mut env_map: Vec<(std::ffi::OsString, std::ffi::OsString)> = std::env::vars_os().collect();
    for (k, v) in &spec.env {
        let key = std::ffi::OsString::from(k);
        if let Some(slot) = env_map.iter_mut().find(|(ek, _)| *ek == key) {
            slot.1 = std::ffi::OsString::from(v);
        } else {
            env_map.push((key, std::ffi::OsString::from(v)));
        }
    }
    let env_cstrings: Vec<CString> = env_map
        .iter()
        .filter_map(|(k, v)| {
            let mut bytes = k.as_bytes().to_vec();
            bytes.push(b'=');
            bytes.extend_from_slice(v.as_bytes());
            CString::new(bytes).ok()
        })
        .collect();
    let mut env_ptrs: Vec<*const libc::c_char> = env_cstrings.iter().map(|c| c.as_ptr()).collect();
    env_ptrs.push(std::ptr::null());

    // Static message for the (unlikely) exec failure path.
    let fail_msg = CString::new(format!(
        "sysXinit: cannot execute {}\n",
        spec.program.display()
    ))
    .unwrap_or_else(|_| CString::new("sysXinit: cannot execute service\n").unwrap());
    let fail_ptr = fail_msg.as_ptr();
    let fail_len = fail_msg.as_bytes().len();

    let pid = unsafe { libc::fork() };
    if pid < 0 {
        return Err(io::Error::last_os_error());
    }

    if pid == 0 {
        // ---------------- child ----------------
        unsafe {
            // Own session: no controlling terminal, no stray signals from the
            // console reaching the service.
            if spec.setsid {
                libc::setsid();
            }

            // Services must not keep the console as stdin: only the getty may
            // read from it.
            if spec.stdin_null {
                let devnull = libc::open(
                    b"/dev/null\0".as_ptr() as *const libc::c_char,
                    libc::O_RDONLY | libc::O_CLOEXEC,
                );
                if devnull >= 0 {
                    libc::dup2(devnull, libc::STDIN_FILENO);
                    if devnull > libc::STDERR_FILENO {
                        libc::close(devnull);
                    }
                }
            }

            // Join the service cgroup *before* exec, so anything the script
            // daemonises afterwards is accounted for and killable.
            if let Some(fd) = spec.cgroup_fd {
                write_pid_to_fd(fd, libc::getpid());
            }

            // The parent blocks the supervision signals; exec() keeps the mask,
            // so it must be cleared here or the service would ignore SIGTERM.
            let mut empty: libc::sigset_t = std::mem::zeroed();
            libc::sigemptyset(&mut empty);
            libc::sigprocmask(libc::SIG_SETMASK, &empty, std::ptr::null_mut());

            // Rust's runtime sets SIGPIPE to SIG_IGN before main(), and ignored
            // dispositions survive exec(). Restore the default for the child or
            // shell pipelines inside service scripts break.
            libc::signal(libc::SIGPIPE, libc::SIG_DFL);
            libc::signal(libc::SIGCHLD, libc::SIG_DFL);

            if let Some(fd) = spec.cgroup_fd {
                if fd > libc::STDERR_FILENO {
                    libc::close(fd);
                }
            }

            let fd = libc::open(
                log_path.as_ptr(),
                libc::O_WRONLY | libc::O_CREAT | libc::O_APPEND | libc::O_CLOEXEC,
                0o644,
            );
            if fd >= 0 {
                libc::dup2(fd, libc::STDOUT_FILENO);
                libc::dup2(fd, libc::STDERR_FILENO);
                if fd > libc::STDERR_FILENO {
                    libc::close(fd);
                }
            }

            // execve, not execv: the prepared environment (TUX_SERVICE_NAME,
            // TUX_LOG_FILE, TUX_NOTIFY_SOCKET, per-service TUX-Environment
            // overrides) must actually be passed on.
            libc::execve(program.as_ptr(), argv_ptrs.as_ptr(), env_ptrs.as_ptr());

            // Only reached on failure.
            libc::write(
                libc::STDERR_FILENO,
                fail_ptr as *const libc::c_void,
                fail_len,
            );
            libc::_exit(127);
        }
    }

    Ok(pid)
}

/// Non-blocking wait for one child.
pub fn wait_nohang(pid: libc::pid_t) -> io::Result<Option<ExitStatus>> {
    let mut status: libc::c_int = 0;
    let r = unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG) };
    if r == 0 {
        return Ok(None);
    }
    if r < 0 {
        let e = io::Error::last_os_error();
        if e.raw_os_error() == Some(libc::ECHILD) {
            // Not our child (or already reaped): treat as gone.
            return Ok(Some(ExitStatus {
                code: None,
                signal: None,
            }));
        }
        return Err(e);
    }
    Ok(Some(ExitStatus::parse(status)))
}

/// Blocking wait for one child.
pub fn wait_blocking(pid: libc::pid_t) -> io::Result<ExitStatus> {
    let mut status: libc::c_int = 0;
    loop {
        let r = unsafe { libc::waitpid(pid, &mut status, 0) };
        if r == pid {
            return Ok(ExitStatus::parse(status));
        }
        if r < 0 {
            let e = io::Error::last_os_error();
            if e.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            if e.raw_os_error() == Some(libc::ECHILD) {
                return Ok(ExitStatus {
                    code: None,
                    signal: None,
                });
            }
            return Err(e);
        }
    }
}

/// Reap every child that has exited. Used by PID 1 to keep the process table
/// clean (not only for the services it supervises itself).
pub fn reap_any() -> Vec<(libc::pid_t, ExitStatus)> {
    let mut out = Vec::new();
    loop {
        let mut status: libc::c_int = 0;
        let pid = unsafe { libc::waitpid(-1, &mut status, libc::WNOHANG) };
        if pid <= 0 {
            break;
        }
        out.push((pid, ExitStatus::parse(status)));
    }
    out
}

/// Send a signal, ignoring ESRCH (the process is already gone).
pub fn kill_signal(pid: libc::pid_t, signal: i32) -> io::Result<()> {
    if pid <= 0 {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "invalid pid"));
    }
    let r = unsafe { libc::kill(pid, signal) };
    if r == 0 {
        return Ok(());
    }
    let e = io::Error::last_os_error();
    if e.raw_os_error() == Some(libc::ESRCH) {
        return Ok(());
    }
    Err(e)
}

/// Is the process still alive (ignores zombies)?
pub fn pid_alive(pid: libc::pid_t) -> bool {
    if pid <= 0 {
        return false;
    }
    match process_state(pid) {
        Some(state) => state != 'Z' && state != 'X',
        None => false,
    }
}

/// The parts of `/proc/<pid>/stat` the init cares about.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProcInfo {
    pub pid: libc::pid_t,
    pub ppid: libc::pid_t,
    pub pgrp: libc::pid_t,
    pub session: libc::pid_t,
    pub state: char,
}

impl ProcInfo {
    pub fn is_zombie(&self) -> bool {
        self.state == 'Z' || self.state == 'X'
    }
}

/// Single-letter `/proc/<pid>/stat` state.
pub fn process_state(pid: libc::pid_t) -> Option<char> {
    read_proc_info(pid).map(|info| info.state)
}

/// Parse pid/ppid/pgrp/session/state out of `/proc/<pid>/stat`.
///
/// The `comm` field is wrapped in parentheses and may itself contain spaces or
/// parentheses (a thread can rename itself to anything), so the fields are read
/// starting from the **last** `)`.
pub fn read_proc_info(pid: libc::pid_t) -> Option<ProcInfo> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    parse_proc_stat(&stat)
}

/// Split the raw `stat` line (kept separate so it can be unit tested).
pub fn parse_proc_stat(stat: &str) -> Option<ProcInfo> {
    let close = stat.rfind(')')?;
    let rest: Vec<&str> = stat[close + 1..].split_whitespace().collect();
    // rest[0] = state, [1] = ppid, [2] = pgrp, [3] = session
    Some(ProcInfo {
        pid: stat[..stat.find(' ')?].parse().ok()?,
        state: rest.first()?.chars().next()?,
        ppid: rest.get(1)?.parse().ok()?,
        pgrp: rest.get(2)?.parse().ok()?,
        session: rest.get(3)?.parse().ok()?,
    })
}

/// One pass over `/proc` returning every process the caller may care about.
///
/// Scanning once and filtering in memory is much cheaper than reading
/// `/proc/*/stat` again for every service on every supervision tick.
pub fn process_table() -> Vec<ProcInfo> {
    let mut out = Vec::new();
    let Ok(dir) = fs::read_dir("/proc") else {
        return out;
    };
    for entry in dir.flatten() {
        let name = entry.file_name();
        let Some(pid) = name.to_str().and_then(|s| s.parse::<libc::pid_t>().ok()) else {
            continue;
        };
        if let Some(info) = read_proc_info(pid) {
            out.push(info);
        }
    }
    out
}

/// Resolved executable path of a process (`/proc/<pid>/exe`).
pub fn exe_path(pid: libc::pid_t) -> Option<PathBuf> {
    std::fs::read_link(format!("/proc/{pid}/exe")).ok()
}

/// Does process `pid` run the executable named by `matcher`?
///
/// `matcher` may be a full path, a bare executable name, or a path suffix
/// (`systemd-udevd`, `/lib/systemd/systemd-udevd`, `sbin/agetty`).
pub fn matches_executable(pid: libc::pid_t, matcher: &str) -> bool {
    let matcher = matcher.trim_end_matches('/');
    if matcher.is_empty() {
        return false;
    }
    if let Some(exe) = exe_path(pid) {
        let exe = exe.to_string_lossy();
        let stripped = exe.strip_suffix(" (deleted)").unwrap_or(&exe);
        if stripped == matcher
            || stripped.ends_with(&format!("/{matcher}"))
            || stripped.ends_with(matcher)
        {
            return true;
        }
    }
    // argv[0] also counts, for interpreters and wrapper scripts.
    cmdline(pid)
        .and_then(|args| args.first().cloned())
        .map(|arg0| arg0 == matcher || arg0.ends_with(&format!("/{matcher}")))
        .unwrap_or(false)
}

/// Every live (non-zombie) process belonging to session `sid`.
///
/// Services are started with `setsid()`, so a service's whole process tree —
/// including children it daemonised — shares this session id. This is the
/// fallback used when cgroup v2 is not available.
pub fn pids_in_session(sid: libc::pid_t) -> Vec<libc::pid_t> {
    if sid <= 0 {
        return Vec::new();
    }
    let mut out: Vec<libc::pid_t> = process_table()
        .into_iter()
        .filter(|p| p.session == sid && !p.is_zombie())
        .map(|p| p.pid)
        .collect();
    out.sort_unstable();
    out
}

/// Every live process in process group `pgid`.
pub fn pids_in_pgroup(pgid: libc::pid_t) -> Vec<libc::pid_t> {
    if pgid <= 0 {
        return Vec::new();
    }
    let mut out: Vec<libc::pid_t> = process_table()
        .into_iter()
        .filter(|p| p.pgrp == pgid && !p.is_zombie())
        .map(|p| p.pid)
        .collect();
    out.sort_unstable();
    out
}

/// Write a decimal pid to an already-open fd without allocating.
///
/// Used between `fork()` and `execve()` to move the child into its cgroup, so
/// it must stay async-signal-safe (no allocation, no locks, no Rust runtime).
pub fn write_pid_to_fd(fd: libc::c_int, pid: libc::pid_t) {
    if fd < 0 || pid < 0 {
        return;
    }
    let mut buf = [0u8; 12];
    let mut i = buf.len();
    let mut v = pid as u64;
    loop {
        i -= 1;
        buf[i] = b'0' + (v % 10) as u8;
        v /= 10;
        if v == 0 {
            break;
        }
    }
    unsafe {
        libc::write(fd, buf[i..].as_ptr() as *const libc::c_void, buf.len() - i);
    }
}

/// Argument vector of a process, or `None` if it cannot be read.
pub fn cmdline(pid: libc::pid_t) -> Option<Vec<String>> {
    let raw = fs::read(format!("/proc/{pid}/cmdline")).ok()?;
    if raw.is_empty() {
        return None;
    }
    Some(
        raw.split(|b| *b == 0)
            .filter(|s| !s.is_empty())
            .map(|s| String::from_utf8_lossy(s).to_string())
            .collect(),
    )
}

/// Find processes whose argument vector contains `path` as a **whole**
/// argument.
///
/// This is the precise replacement for `pgrep -f <script>`: a substring match
/// also hits the init itself, whose command line mentions the services
/// directory (`--services-dir /etc/rc.d`), and that produced a very
/// convincing wrong pid for `initctl status`.
pub fn find_pids_by_argv(path: &Path) -> Vec<libc::pid_t> {
    let needle = path.to_string_lossy().to_string();
    let mut out = Vec::new();
    let Ok(dir) = fs::read_dir("/proc") else {
        return out;
    };
    for entry in dir.flatten() {
        let name = entry.file_name();
        let Some(pid) = name.to_str().and_then(|s| s.parse::<libc::pid_t>().ok()) else {
            continue;
        };
        let Some(args) = cmdline(pid) else { continue };
        if args.contains(&needle) {
            out.push(pid);
        }
    }
    out.sort_unstable();
    out
}

/// Scan `/proc` for processes whose cmdline contains `needle`.
///
/// Kept for compatibility with `pgrep -f`-style lookups; prefer
/// [`find_pids_by_argv`] when looking for a specific script.
pub fn find_pids_by_cmdline(needle: &str) -> Vec<libc::pid_t> {
    let mut out = Vec::new();
    let Ok(dir) = fs::read_dir("/proc") else {
        return out;
    };
    for entry in dir.flatten() {
        let name = entry.file_name();
        let Some(pid) = name.to_str().and_then(|s| s.parse::<libc::pid_t>().ok()) else {
            continue;
        };
        let Ok(raw) = fs::read(format!("/proc/{pid}/cmdline")) else {
            continue;
        };
        if raw.is_empty() {
            continue;
        }
        let cmdline: Vec<String> = raw
            .split(|b| *b == 0)
            .filter(|s| !s.is_empty())
            .map(|s| String::from_utf8_lossy(s).to_string())
            .collect();
        if cmdline.iter().any(|arg| arg.contains(needle)) {
            out.push(pid);
        }
    }
    out.sort_unstable();
    out
}

/// `PATH`-style executable lookup.
pub fn which(program: &str) -> Option<PathBuf> {
    if program.contains('/') {
        let p = PathBuf::from(program);
        return crate::util::is_executable(&p).then_some(p);
    }
    let path = crate::config::default_path();
    for dir in path.split(':') {
        if dir.is_empty() {
            continue;
        }
        let candidate = Path::new(dir).join(program);
        if crate::util::is_executable(&candidate) {
            return Some(candidate);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn executable_matching() {
        // Our own test binary is "sysxinit_core-<hash>" inside target/debug/deps.
        let me = std::process::id() as libc::pid_t;
        let exe = exe_path(me).expect("own exe");
        let name = exe.file_name().unwrap().to_string_lossy().to_string();
        assert!(
            matches_executable(me, &name),
            "argv[0]/exe name should match"
        );
        assert!(matches_executable(me, &exe.to_string_lossy()));
        assert!(!matches_executable(me, "definitely-not-this-binary"));
        assert!(!matches_executable(me, ""));
    }

    #[test]
    fn spawn_runs_a_script_and_captures_its_output() {
        let dir = std::env::temp_dir().join(format!("tux-process-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let script = dir.join("hello");
        fs::write(
            &script,
            "#!/bin/sh\n\
             echo hello-from-service\n\
             echo \"arg1=$1\"\n\
             env | grep -E '^(TUX_TEST|PATH)=' | sort > \"$0.env\"\n\
             cat \"$0.env\"\n\
             rm -f \"$0.env\"\n\
             exit 3\n",
        )
        .unwrap();
        let mut perms = fs::metadata(&script).unwrap().permissions();
        use std::os::unix::fs::PermissionsExt;
        perms.set_mode(0o755);
        fs::set_permissions(&script, perms).unwrap();

        let log = dir.join("hello.log");
        let spec = ChildSpec {
            program: script.clone(),
            args: vec!["--first".into()],
            env: vec![
                ("TUX_TEST".into(), "yes".into()),
                // Must replace, not duplicate, an inherited variable.
                ("PATH".into(), "/usr/bin:/bin:/nowhere".into()),
            ],
            log_path: log.clone(),
            setsid: true,
            stdin_null: true,
            cgroup_fd: None,
        };
        let pid = spawn(&spec).unwrap();
        let status = wait_blocking(pid).unwrap();
        assert_eq!(status.code, Some(3));
        assert!(status.failed());
        assert_eq!(status.describe(), "exit code 3");
        let out = fs::read_to_string(&log).unwrap();
        assert!(out.contains("hello-from-service"), "log was: {out}");
        // The child reports its own environment and argv.
        assert!(out.contains("arg1=--first"), "argv not passed: {out}");
        assert!(
            out.contains("TUX_TEST=yes"),
            "env override not passed: {out}"
        );
        assert!(
            out.contains("PATH=/usr/bin:/bin:/nowhere"),
            "env replacement failed: {out}"
        );
        for line in out.lines().filter(|l| l.starts_with("PATH=")) {
            assert_eq!(
                line, "PATH=/usr/bin:/bin:/nowhere",
                "duplicate PATH entries: {out}"
            );
        }
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn services_get_dev_null_as_stdin() {
        // A service that inherits the console as stdin can steal keystrokes
        // from the getty on the same VT.
        let dir = std::env::temp_dir().join(format!("tux-stdin-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let script = dir.join("stdin-probe");
        fs::write(
            &script,
            "#!/bin/sh\n\
             echo \"stdin=$(readlink /proc/self/fd/0)\"\n\
             if read -r line; then echo \"read:$line\"; else echo read-eof; fi\n",
        )
        .unwrap();
        let mut perms = fs::metadata(&script).unwrap().permissions();
        use std::os::unix::fs::PermissionsExt;
        perms.set_mode(0o755);
        fs::set_permissions(&script, perms).unwrap();

        let log = dir.join("stdin.log");
        let spec = ChildSpec {
            program: script.clone(),
            args: vec![],
            env: vec![],
            log_path: log.clone(),
            setsid: true,
            stdin_null: true,
            cgroup_fd: None,
        };
        let pid = spawn(&spec).unwrap();
        // Must not hang: /dev/null returns EOF immediately.
        let status = wait_blocking(pid).unwrap();
        assert!(status.success(), "service failed: {}", status.describe());
        let out = fs::read_to_string(&log).unwrap();
        assert!(
            out.contains("stdin=/dev/null"),
            "stdin was not /dev/null: {out}"
        );
        assert!(out.contains("read-eof"), "stdin was not empty: {out}");
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn exec_failure_is_reported_in_the_log() {
        let dir = std::env::temp_dir().join(format!("tux-execfail-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let script = dir.join("broken");
        fs::write(&script, "not an executable format\n").unwrap();
        let log = dir.join("broken.log");
        let spec = ChildSpec {
            program: script,
            args: vec![],
            env: vec![],
            log_path: log.clone(),
            setsid: true,
            stdin_null: true,
            cgroup_fd: None,
        };
        let pid = spawn(&spec).unwrap();
        let status = wait_blocking(pid).unwrap();
        assert_eq!(status.code, Some(127));
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn cmdline_scan_finds_this_test_process() {
        let me = std::process::id() as libc::pid_t;
        let pids = find_pids_by_cmdline("sysxinit_core");
        assert!(pids.contains(&me), "expected to find {me} in {pids:?}");
    }

    #[test]
    fn argv_scan_is_exact_not_a_substring_match() {
        let dir = std::env::temp_dir().join(format!("tux-argv-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let script = dir.join("10-service");
        fs::write(&script, "#!/bin/sh\nsleep 30\n").unwrap();
        let mut perms = fs::metadata(&script).unwrap().permissions();
        use std::os::unix::fs::PermissionsExt;
        perms.set_mode(0o755);
        fs::set_permissions(&script, perms).unwrap();

        let child = std::process::Command::new(&script).spawn().unwrap();
        let pid = child.id() as libc::pid_t;
        // `child` is killed and reaped below through the raw pid; take the
        // handle apart so the standard library does not double-reap it.
        std::mem::forget(child);
        std::thread::sleep(std::time::Duration::from_millis(200));

        let found = find_pids_by_argv(&script);
        assert!(found.contains(&pid), "expected {pid} in {found:?}");
        // The daemon-like command `--services-dir <dir>` must not match.
        let me = std::process::id() as libc::pid_t;
        let as_dir = find_pids_by_argv(&dir);
        assert!(
            !as_dir.contains(&me),
            "a process that only mentions the directory must not match"
        );
        unsafe {
            libc::kill(pid, libc::SIGKILL);
            libc::waitpid(pid, std::ptr::null_mut(), 0);
        }
        fs::remove_dir_all(&dir).ok();
    }
}
