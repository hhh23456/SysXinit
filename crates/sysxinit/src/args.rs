//! Command line for the init binary.
//!
//! Every default keeps the behaviour of the C++ `SystemTuxD`; the extra flags
//! exist so the daemon can be exercised outside PID 1 (integration tests, a
//! container, a rescue shell) without touching the running system.

use std::ffi::OsString;
use std::path::PathBuf;
use std::time::Duration;

use sysxinit_core::config::parse_duration;
use sysxinit_core::ordering::StartMode;
use sysxinit_core::paths::Paths;

#[derive(Clone, Debug)]
pub struct Options {
    pub mode: StartMode,
    /// Maximum number of services started at the same time (0 = unlimited).
    pub jobs: usize,
    pub do_mount: bool,
    pub parallel_mount: bool,
    pub paths: Paths,
    /// How long services get to exit on SIGTERM during shutdown.
    pub stop_timeout: Duration,
    /// How long a single `stop` hook may run.
    pub hook_timeout: Duration,
    /// Force a start timeout for every service (overrides TUX-Start-Timeout).
    pub start_timeout: Option<Duration>,
    pub run_stop_hooks: bool,
    pub control_socket: bool,
    /// Delay inserted between services in `--mode serial` (legacy was 1s).
    pub serial_delay: Duration,
    /// Discover and print the startup plan, then exit without starting anything.
    pub dry_run: bool,
    /// Mirror the console log to this file (there is no journald).
    pub log_file: Option<PathBuf>,
    /// cgroup v2 root used to track each service's process tree
    /// (`None` disables cgroup tracking, leaving session tracking).
    pub cgroup_root: Option<PathBuf>,
    /// If false, `reboot(2)` is never called, even as PID 1 (tests, rescue).
    pub reboot_enabled: bool,
    /// Allow `reboot(2)` while not running as PID 1 (containers, tests).
    pub allow_reboot: bool,
    pub colour: Option<bool>,
    pub quiet: bool,
    pub verbose: bool,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            mode: StartMode::Staged,
            jobs: 0,
            do_mount: true,
            parallel_mount: true,
            paths: Paths::from_env(),
            stop_timeout: Duration::from_secs(5),
            hook_timeout: Duration::from_secs(10),
            start_timeout: None,
            run_stop_hooks: true,
            control_socket: true,
            serial_delay: Duration::from_millis(0),
            dry_run: false,
            log_file: None,
            cgroup_root: Some(PathBuf::from("/sys/fs/cgroup")),
            reboot_enabled: true,
            allow_reboot: false,
            colour: None,
            quiet: false,
            verbose: false,
        }
    }
}

pub enum Parsed {
    Run(Box<Options>),
    Help,
    Version,
}

pub const HELP: &str = "\
sysXinit — the TuxLinux init system (PID 1)

USAGE:
    sysXinit [OPTIONS]

STARTUP:
    -m, --mode <serial|staged|parallel>  Startup scheduling mode [default: staged]
                                         serial   : one service at a time, in order
                                         staged   : parallel inside one numeric prefix stage,
                                                    stages run in order (default)
                                         parallel : everything at once, honouring TUX-Requires/After
        --serial / --staged / --parallel Shorthand for --mode
    -j, --jobs <N>                       Max services started simultaneously (0 = unlimited)
        --serial-delay <DUR>             Artificial delay between serial starts [default: 0]

FILESYSTEM:
        --no-mount                       Do not mount /dev, /proc, /sys, /run, /tmp, ...
        --no-parallel-mount              Mount sequentially instead of in parallel groups
        --services-dir <DIR>             [default: /etc/rc.d]
        --log-dir <DIR>                  [default: /var/log/sysxinit]
        --run-dir <DIR>                  [default: /run/sysxinit]

SUPERVISION:
        --cgroup-root <DIR>              cgroup2 root for per-service process tracking
                                         [default: /sys/fs/cgroup]
        --no-cgroup                      Track services by session instead of cgroup
        --start-timeout <DUR>            Override TUX-Start-Timeout for every service
        --stop-timeout <DUR>             Grace period before SIGKILL [default: 5s]
        --hook-timeout <DUR>             Max runtime of one stop hook [default: 10s]
        --no-stop-hooks                  Skip the `stop` hooks during shutdown
        --no-control-socket              Do not listen on <run-dir>/control.sock

SHUTDOWN:
        --no-reboot                      Tear down services but never call reboot(2)
        --allow-reboot                   Allow reboot(2) when not running as PID 1

INSPECTION:
    -n, --dry-run                        Print what would be started (order, batching,
                                         directives) and exit without touching anything

OUTPUT:
        --log-file <PATH>                Mirror console output to a file (debugging a boot
                                         without journald); also honours SYSXINIT_LOG_FILE
                                         and the kernel argument sysxinit.log=<PATH>
        --colour <auto|always|never>     Colourise console output [default: auto]
    -q, --quiet                          Only print errors
    -v, --verbose                        Print extra detail
    -h, --help                           Show this help
    -V, --version                        Show version information

ENVIRONMENT:
    SYSXINIT_SERVICES_DIR, SYSXINIT_LOG_DIR, SYSXINIT_RUN_DIR, ...
        Override the paths above (used by the integration tests).
";

/// Parse the command line. Unknown options are an error (never silently
/// ignored: a typo in the kernel command line should be visible).
pub fn parse<I: IntoIterator<Item = OsString>>(args: I) -> Result<Parsed, String> {
    let mut opts = Options::default();
    let mut it = args.into_iter().skip(1).peekable();

    fn value(
        it: &mut std::iter::Peekable<impl Iterator<Item = OsString>>,
        flag: &str,
    ) -> Result<String, String> {
        it.next()
            .map(|v| v.to_string_lossy().to_string())
            .ok_or_else(|| format!("{flag} needs a value"))
    }

    fn duration(v: &str, flag: &str) -> Result<Duration, String> {
        parse_duration(v).ok_or_else(|| format!("{flag}: cannot parse duration {v:?}"))
    }

    while let Some(raw) = it.next() {
        let arg = raw.to_string_lossy().to_string();
        // `--key=value` support.
        let (arg, inline) = match arg.split_once('=') {
            Some((k, v)) if k.starts_with("--") => (k.to_string(), Some(v.to_string())),
            _ => (arg, None),
        };
        let take = |it: &mut std::iter::Peekable<_>, flag: &str| match &inline {
            Some(v) => Ok(v.clone()),
            None => value(it, flag),
        };

        match arg.as_str() {
            "-h" | "--help" => return Ok(Parsed::Help),
            "-V" | "--version" => return Ok(Parsed::Version),
            "-q" | "--quiet" => opts.quiet = true,
            "-v" | "--verbose" => opts.verbose = true,
            "-m" | "--mode" => {
                let v = take(&mut it, &arg)?;
                opts.mode = match v.as_str() {
                    "serial" | "sequential" => StartMode::Serial,
                    "staged" | "stages" => StartMode::Staged,
                    "parallel" | "full" => StartMode::Parallel,
                    other => return Err(format!("unknown start mode {other:?}")),
                };
            }
            "--serial" => opts.mode = StartMode::Serial,
            "--staged" => opts.mode = StartMode::Staged,
            "--parallel" => opts.mode = StartMode::Parallel,
            "-j" | "--jobs" => {
                let v = take(&mut it, &arg)?;
                opts.jobs = v
                    .parse()
                    .map_err(|_| format!("--jobs: cannot parse {v:?}"))?;
            }
            "--serial-delay" => {
                let v = take(&mut it, &arg)?;
                opts.serial_delay = duration(&v, "--serial-delay")?;
            }
            "--mount" => opts.do_mount = true,
            "--no-mount" => opts.do_mount = false,
            "--no-parallel-mount" => opts.parallel_mount = false,
            "--services-dir" => opts.paths.services_dir = PathBuf::from(take(&mut it, &arg)?),
            "--log-dir" => opts.paths.log_dir = PathBuf::from(take(&mut it, &arg)?),
            "--run-dir" => opts.paths.run_dir = PathBuf::from(take(&mut it, &arg)?),
            "--legacy-rc-dir" => opts.paths.legacy_rc_dir = PathBuf::from(take(&mut it, &arg)?),
            "--startup-conf" => {
                opts.paths.legacy_startup_conf = PathBuf::from(take(&mut it, &arg)?)
            }
            "--shutdown-conf" => {
                opts.paths.legacy_shutdown_conf = PathBuf::from(take(&mut it, &arg)?)
            }
            "--start-timeout" => {
                let v = take(&mut it, &arg)?;
                opts.start_timeout = Some(duration(&v, "--start-timeout")?);
            }
            "--stop-timeout" => {
                let v = take(&mut it, &arg)?;
                opts.stop_timeout = duration(&v, "--stop-timeout")?;
            }
            "--hook-timeout" => {
                let v = take(&mut it, &arg)?;
                opts.hook_timeout = duration(&v, "--hook-timeout")?;
            }
            "--dry-run" | "-n" => opts.dry_run = true,
            "--cgroup-root" => {
                opts.cgroup_root = Some(PathBuf::from(take(&mut it, &arg)?));
            }
            "--no-cgroup" => opts.cgroup_root = None,
            "--log-file" => opts.log_file = Some(PathBuf::from(take(&mut it, &arg)?)),
            "--no-stop-hooks" => opts.run_stop_hooks = false,
            "--no-control-socket" => opts.control_socket = false,
            "--no-reboot" => opts.reboot_enabled = false,
            "--allow-reboot" => opts.allow_reboot = true,
            "--colour" | "--color" => {
                let v = take(&mut it, &arg)?;
                opts.colour = match v.as_str() {
                    "auto" => None,
                    "always" | "yes" | "on" => Some(true),
                    "never" | "no" | "off" => Some(false),
                    other => return Err(format!("--colour: unknown value {other:?}")),
                };
            }
            other => return Err(format!("unknown option {other:?} (try --help)")),
        }
    }

    Ok(Parsed::Run(Box::new(opts)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_args(args: &[&str]) -> Result<Parsed, String> {
        let v: Vec<OsString> = args.iter().map(OsString::from).collect();
        parse(v)
    }

    fn opts(args: &[&str]) -> Options {
        match parse_args(args).unwrap() {
            Parsed::Run(o) => *o,
            _ => panic!("expected options"),
        }
    }

    #[test]
    fn defaults_are_the_cpp_behaviour() {
        let o = opts(&["sysXinit"]);
        assert_eq!(o.mode, StartMode::Staged);
        assert_eq!(o.stop_timeout, Duration::from_secs(5));
        assert_eq!(o.paths.services_dir, PathBuf::from("/etc/rc.d"));
        assert!(o.do_mount && o.control_socket && o.reboot_enabled);
    }

    #[test]
    fn mode_flags() {
        assert_eq!(opts(&["s", "--serial"]).mode, StartMode::Serial);
        assert_eq!(opts(&["s", "--mode", "parallel"]).mode, StartMode::Parallel);
        assert_eq!(opts(&["s", "--mode=staged"]).mode, StartMode::Staged);
        assert!(parse_args(&["s", "--mode", "sideways"]).is_err());
    }

    #[test]
    fn values_can_be_inline_or_separate() {
        let a = opts(&["s", "--jobs", "4"]);
        let b = opts(&["s", "--jobs=4"]);
        assert_eq!(a.jobs, 4);
        assert_eq!(b.jobs, 4);
        assert_eq!(
            opts(&["s", "--stop-timeout", "1500ms"]).stop_timeout,
            Duration::from_millis(1500)
        );
        assert!(parse_args(&["s", "--jobs"]).is_err());
        assert!(parse_args(&["s", "--nope"]).is_err());
    }

    #[test]
    fn help_and_version() {
        assert!(matches!(parse_args(&["s", "--help"]), Ok(Parsed::Help)));
        assert!(matches!(parse_args(&["s", "-V"]), Ok(Parsed::Version)));
    }

    #[test]
    fn cgroup_flags() {
        assert_eq!(
            opts(&["s"]).cgroup_root,
            Some(PathBuf::from("/sys/fs/cgroup"))
        );
        assert_eq!(opts(&["s", "--no-cgroup"]).cgroup_root, None);
        assert_eq!(
            opts(&["s", "--cgroup-root", "/tmp/cg"]).cgroup_root,
            Some(PathBuf::from("/tmp/cg"))
        );
    }

    #[test]
    fn dry_run_flag() {
        assert!(opts(&["s", "--dry-run"]).dry_run);
        assert!(opts(&["s", "-n"]).dry_run);
        assert!(!opts(&["s"]).dry_run);
    }

    #[test]
    fn sandbox_flags_for_tests() {
        let o = opts(&[
            "s",
            "--no-mount",
            "--no-reboot",
            "--services-dir",
            "/tmp/svc",
            "--log-dir",
            "/tmp/log",
            "--run-dir",
            "/tmp/run",
        ]);
        assert!(!o.do_mount && !o.reboot_enabled);
        assert_eq!(o.paths.services_dir, PathBuf::from("/tmp/svc"));
        assert_eq!(o.paths.log_dir, PathBuf::from("/tmp/log"));
        assert_eq!(
            o.paths.control_socket(),
            PathBuf::from("/tmp/run/control.sock")
        );
    }
}
