//! Service discovery and directive parsing.
//!
//! Services are plain executable scripts in `/etc/rc.d`, exactly like the C++
//! implementation. Metadata is carried in comment lines so the scripts stay
//! runnable by hand:
//!
//! ```sh
//! #!/bin/sh
//! # Restart: on-failure
//! # Type: notify
//! # Requires: 08-dbus
//! # Before: 20-greeter
//! # Environment: LANG=C.UTF-8
//! ```
//!
//! Parsing is deliberately forgiving: `:` or `=`, any capitalisation, and
//! spaces around the separator are all accepted. The legacy `TUX-` prefix
//! (`# TUX-Restart: on-failure`) is still understood so scripts written for
//! earlier releases keep working; it is deprecated and may be dropped later.

use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::paths::Paths;
use crate::util::{is_executable, is_regular_file, numeric_prefix, trim, unit_alias};

/// How many lines of a script are scanned for directives.
pub const MAX_SCAN_LINES: usize = 256;
/// Directives are only read from files no larger than this.
const MAX_SCAN_BYTES: u64 = 512 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Restart {
    #[default]
    Never,
    OnFailure,
    Always,
}

impl Restart {
    pub fn as_str(self) -> &'static str {
        match self {
            Restart::Never => "never",
            Restart::OnFailure => "on-failure",
            Restart::Always => "always",
        }
    }

    fn parse(v: &str) -> Option<Self> {
        match v.to_ascii_lowercase().as_str() {
            "always" | "yes" | "true" => Some(Restart::Always),
            "on-failure" | "onfailure" | "on_failure" | "failed" | "failure" => {
                Some(Restart::OnFailure)
            }
            "never" | "no" | "false" | "none" => Some(Restart::Never),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum ServiceType {
    /// Ready as soon as the process has been forked (old behaviour).
    #[default]
    Simple,
    /// The script backgrounds the real daemon and exits; ready on exit 0.
    Forking,
    /// Runs to completion; the next stage waits for it.
    Oneshot,
    /// The service sends `READY=1` on `$NOTIFY_SOCKET`.
    Notify,
}

impl ServiceType {
    pub fn as_str(self) -> &'static str {
        match self {
            ServiceType::Simple => "simple",
            ServiceType::Forking => "forking",
            ServiceType::Oneshot => "oneshot",
            ServiceType::Notify => "notify",
        }
    }

    fn parse(v: &str) -> Option<Self> {
        match v.to_ascii_lowercase().as_str() {
            "simple" | "exec" => Some(ServiceType::Simple),
            "forking" => Some(ServiceType::Forking),
            "oneshot" => Some(ServiceType::Oneshot),
            "notify" => Some(ServiceType::Notify),
            _ => None,
        }
    }

    /// Does starting this unit require waiting for a signal before the next
    /// stage may begin?
    pub fn needs_readiness_wait(self) -> bool {
        !matches!(self, ServiceType::Simple)
    }
}

/// A single unit discovered under the services directory.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Service {
    /// Entry name, e.g. `00-udev`.
    pub name: String,
    /// Alias without numeric prefix, e.g. `udev`.
    pub alias: String,
    pub path: PathBuf,
    /// Numeric filename prefix (ordering stage), if any.
    pub stage: Option<i64>,
    /// Position in discovery order (pre-computed sort key).
    pub order: usize,
    pub restart: Restart,
    pub kind: ServiceType,
    /// Hard dependencies — must be started (and ready) first.
    pub requires: Vec<String>,
    /// Soft ordering — start after these if they exist.
    pub after: Vec<String>,
    /// Ordering — start before these if they exist.
    pub before: Vec<String>,
    /// Extra environment for the child process.
    pub environment: BTreeMap<String, String>,
    /// Extra argv for the script (after argv[0]).
    pub args: Vec<String>,
    /// Executable names/paths used to recognise the service's daemon when the
    /// script daemonises in a way that escapes session tracking (glibc
    /// `daemon()` calls `setsid()`). Used as a last-resort liveness source.
    pub exec_match: Vec<String>,
    /// Max time to wait for readiness / oneshot completion.
    pub start_timeout: Duration,
    /// Delay inserted before an automatic restart.
    pub restart_delay: Duration,
    /// Put the child in its own session (`setsid`). On by default.
    pub setsid: bool,
    /// May this script daemonise (fork and exit while the service lives on)?
    ///
    /// Default `true`: a surviving process tree keeps the unit "running", which
    /// is what `systemd-udevd --daemon`-style scripts need. A getty must set
    /// this to `no`: when agetty exits the *getty* is over, and any leftover
    /// process (gnome-keyring from the pam session, for instance) must not keep
    /// the unit alive forever — otherwise tty1 never gets a new agetty.
    pub daemonise: bool,
    /// Restart budget: max restarts per `restart_window`.
    pub max_restarts: u32,
    pub restart_window: Duration,
    /// Anything we could not understand, surfaced at boot for the operator.
    pub warnings: Vec<String>,
}

impl Service {
    pub fn new(name: impl Into<String>, path: PathBuf, order: usize) -> Self {
        let name = name.into();
        let alias = unit_alias(&name);
        Self {
            stage: numeric_prefix(&name),
            name,
            alias,
            path,
            order,
            restart: Restart::Never,
            kind: ServiceType::Simple,
            requires: Vec::new(),
            after: Vec::new(),
            before: Vec::new(),
            environment: BTreeMap::new(),
            args: Vec::new(),
            exec_match: Vec::new(),
            start_timeout: Duration::from_secs(10),
            restart_delay: Duration::ZERO,
            setsid: true,
            daemonise: true,
            max_restarts: 5,
            restart_window: Duration::from_secs(60),
            warnings: Vec::new(),
        }
    }

    /// Does `reference` (as written in a directive) point at this unit?
    pub fn matches_reference(&self, reference: &str) -> bool {
        let r = unit_alias(reference);
        r == self.alias || r == self.name || reference == self.name
    }

    /// Parse only the directives found in `content`.
    fn apply_directives(&mut self, content: &str) {
        for (key, value) in parse_directives(content) {
            match key.as_str() {
                "RESTART" => match Restart::parse(&value) {
                    Some(r) => self.restart = r,
                    None => self
                        .warnings
                        .push(format!("unknown Restart value {value:?}, using never")),
                },
                "TYPE" => match ServiceType::parse(&value) {
                    Some(t) => self.kind = t,
                    None => self
                        .warnings
                        .push(format!("unknown Type value {value:?}, using simple")),
                },
                "REQUIRES" | "WANTS" => self.requires.extend(split_names(&value)),
                "AFTER" => self.after.extend(split_names(&value)),
                "BEFORE" => self.before.extend(split_names(&value)),
                "ENVIRONMENT" => {
                    for item in value.split_whitespace() {
                        match item.split_once('=') {
                            Some((k, v)) if !k.is_empty() => {
                                self.environment.insert(k.to_string(), v.to_string());
                            }
                            _ => self
                                .warnings
                                .push(format!("ignoring malformed Environment {item:?}")),
                        }
                    }
                }
                "ARGS" | "EXEC-ARGS" => self.args.extend(split_names(&value)),
                "EXEC" | "EXEC-MATCH" => self.exec_match.extend(split_names(&value)),
                "START-TIMEOUT" | "TIMEOUT-START" => match parse_duration(&value) {
                    Some(d) => self.start_timeout = d,
                    None => self
                        .warnings
                        .push(format!("ignoring malformed Start-Timeout {value:?}")),
                },
                "RESTART-DELAY" => match parse_duration(&value) {
                    Some(d) => self.restart_delay = d,
                    None => self
                        .warnings
                        .push(format!("ignoring malformed Restart-Delay {value:?}")),
                },
                "MAX-RESTARTS" => match value.parse::<u32>() {
                    Ok(n) => self.max_restarts = n,
                    Err(_) => self
                        .warnings
                        .push(format!("ignoring malformed Max-Restarts {value:?}")),
                },
                "DAEMONISE" | "DAEMONIZE" => match value.to_ascii_lowercase().as_str() {
                    "no" | "false" | "0" => self.daemonise = false,
                    "yes" | "true" | "1" => self.daemonise = true,
                    _ => self
                        .warnings
                        .push(format!("ignoring malformed Daemonise {value:?}")),
                },
                "SETSID" => match value.to_ascii_lowercase().as_str() {
                    "no" | "false" | "0" => self.setsid = false,
                    "yes" | "true" | "1" => self.setsid = true,
                    _ => self
                        .warnings
                        .push(format!("ignoring malformed Setsid {value:?}")),
                },
                // Understood but intentionally ignored (documentation only).
                "DESCRIPTION" | "DOCUMENTATION" => {}
                _ => {}
            }
        }
    }
}

/// Split a directive value into unit names (whitespace and/or commas).
fn split_names(value: &str) -> Vec<String> {
    value
        .split(|c: char| c.is_whitespace() || c == ',')
        .map(trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .collect()
}

/// Parse `500ms`, `3s`, `1m`, `2h`, or a bare number meaning seconds.
pub fn parse_duration(value: &str) -> Option<Duration> {
    let v = trim(value).to_ascii_lowercase();
    if v.is_empty() {
        return None;
    }
    let (num, unit) = match v.find(|c: char| c.is_ascii_alphabetic()) {
        Some(i) => (&v[..i], &v[i..]),
        None => (v.as_str(), "s"),
    };
    let n: f64 = trim(num).parse().ok()?;
    if !n.is_finite() || n < 0.0 {
        return None;
    }
    let secs = match unit {
        "ms" | "msec" | "milliseconds" => n / 1000.0,
        "s" | "sec" | "secs" | "seconds" | "" => n,
        "m" | "min" | "mins" | "minutes" => n * 60.0,
        "h" | "hr" | "hours" => n * 3600.0,
        _ => return None,
    };
    Some(Duration::from_secs_f64(secs))
}

/// Drop a trailing `# ...` note from a directive value.
///
/// `# Type: notify   # wait for READY=1` is a natural way to document a
/// directive, but the note must not become part of the value. A `#` that is
/// glued to the previous word (`FOO=a#b`) is kept.
fn strip_inline_comment(value: &str) -> String {
    let value = trim(value);
    if let Some(i) = value.find('#') {
        if i == 0 || value[..i].ends_with(|c: char| c.is_whitespace()) {
            return trim(&value[..i]).to_string();
        }
    }
    value.to_string()
}

/// Extract `(KEY, VALUE)` pairs from comment lines.
///
/// A directive is a comment line of the form `# Key: value` (or `Key = value`);
/// keys are uppercased. The legacy `TUX-` prefix is stripped, so both
/// `# Restart: always` and `# TUX-Restart: always` yield `RESTART`.
pub fn parse_directives(content: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for line in content.lines().take(MAX_SCAN_LINES) {
        let line = trim(line);
        let Some(body) = line.strip_prefix('#') else {
            continue;
        };
        let body = trim(body);
        // Split on the first ':' or '='.
        let Some(sep) = body.find([':', '=']) else {
            continue;
        };
        let key = body[..sep].trim().to_ascii_uppercase();
        let key = key.strip_prefix("TUX-").unwrap_or(&key).trim().to_string();
        let value = strip_inline_comment(&body[sep + 1..]);
        if !key.is_empty() {
            out.push((key, value));
        }
    }
    out
}

/// Read the directives of a single script.
pub fn parse_service_file(name: &str, path: &Path, order: usize) -> Service {
    let mut svc = Service::new(name, path.to_path_buf(), order);
    match fs::metadata(path) {
        Ok(meta) if meta.len() > MAX_SCAN_BYTES => {
            svc.warnings.push(format!(
                "{} is larger than {} bytes, directives not read",
                path.display(),
                MAX_SCAN_BYTES
            ));
        }
        Ok(_) => match fs::read(path) {
            Ok(bytes) => {
                let content = String::from_utf8_lossy(&bytes);
                svc.apply_directives(&content);
            }
            Err(e) => svc
                .warnings
                .push(format!("cannot read {}: {e}", path.display())),
        },
        Err(e) => svc
            .warnings
            .push(format!("cannot stat {}: {e}", path.display())),
    }
    svc
}

/// Sort key matching the old C++ comparator: numeric-prefixed names first
/// (ordered numerically, then by the remainder), then the rest alphabetically.
pub fn discovery_sort_key(name: &str) -> (u8, i64, String) {
    match numeric_prefix(name) {
        Some(n) => {
            let digits = name.chars().take_while(|c| c.is_ascii_digit()).count();
            let rest = name[digits..].trim_start_matches(['-', '_']).to_string();
            (0, n, rest)
        }
        None => (1, 0, name.to_string()),
    }
}

/// Scan `dir` for executable regular files, sorted like the C++ implementation.
pub fn scan_service_dir(dir: &Path) -> std::io::Result<Vec<String>> {
    let mut names = Vec::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().to_string();
        if name.starts_with('.') {
            continue;
        }
        let path = entry.path();
        if !is_regular_file(&path) || !is_executable(&path) {
            continue;
        }
        names.push(name);
    }
    names.sort_by_key(|n| discovery_sort_key(n));
    Ok(names)
}

/// Parse the legacy `startup.conf` / `shutdown.conf` list format.
pub fn parse_legacy_list(content: &str) -> Vec<String> {
    content
        .lines()
        .map(trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .map(|l| l.to_string())
        .collect()
}

/// Resolve a legacy list entry to a script path.
fn resolve_legacy_entry(paths: &Paths, entry: &str) -> Option<PathBuf> {
    if entry.contains('/') {
        let p = PathBuf::from(entry);
        return is_executable(&p).then_some(p);
    }
    let in_tux_d = paths.services_dir.join(entry);
    if is_executable(&in_tux_d) {
        return Some(in_tux_d);
    }
    let legacy = paths.legacy_rc_dir.join(entry);
    is_executable(&legacy).then_some(legacy)
}

/// Result of a discovery pass.
#[derive(Clone, Debug, Default)]
pub struct Discovery {
    pub services: Vec<Service>,
    /// Non-fatal problems worth printing at boot.
    pub warnings: Vec<String>,
    /// True when services came from the legacy `startup.conf` list.
    pub used_legacy_list: bool,
}

/// Discover every unit to start.
///
/// `/etc/rc.d` wins; the legacy `startup.conf` + `/etc/tuxrc/rc` layout is
/// used as a fallback, exactly like the C++ version.
pub fn discover(paths: &Paths) -> Discovery {
    let mut discovery = Discovery::default();

    let names = match scan_service_dir(&paths.services_dir) {
        Ok(names) if !names.is_empty() => Some(names),
        Ok(_) => None,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => {
            discovery
                .warnings
                .push(format!("cannot read {}: {e}", paths.services_dir.display()));
            None
        }
    };

    if let Some(names) = names {
        for (order, name) in names.into_iter().enumerate() {
            let path = paths.services_dir.join(&name);
            discovery
                .services
                .push(parse_service_file(&name, &path, order));
        }
        return discovery;
    }

    // Legacy fallback.
    let content = match fs::read_to_string(&paths.legacy_startup_conf) {
        Ok(c) => c,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return discovery,
        Err(e) => {
            discovery.warnings.push(format!(
                "cannot read {}: {e}",
                paths.legacy_startup_conf.display()
            ));
            return discovery;
        }
    };
    discovery.used_legacy_list = true;
    for (order, entry) in parse_legacy_list(&content).into_iter().enumerate() {
        match resolve_legacy_entry(paths, &entry) {
            Some(path) => {
                let name = path
                    .file_name()
                    .map(|s| s.to_string_lossy().to_string())
                    .unwrap_or_else(|| entry.clone());
                discovery
                    .services
                    .push(parse_service_file(&name, &path, order));
            }
            None => discovery.warnings.push(format!(
                "skipping missing or non-executable service {entry:?}"
            )),
        }
    }
    discovery
}

/// Service list used for the shutdown hooks (reverse order in the caller).
pub fn discover_shutdown_hooks(paths: &Paths) -> (Vec<PathBuf>, bool) {
    if let Ok(names) = scan_service_dir(&paths.services_dir) {
        if !names.is_empty() {
            let paths_out = names
                .iter()
                .map(|n| paths.services_dir.join(n))
                .collect::<Vec<_>>();
            return (paths_out, false);
        }
    }
    match fs::read_to_string(&paths.legacy_shutdown_conf) {
        Ok(content) => {
            let list = parse_legacy_list(&content)
                .iter()
                .filter_map(|e| resolve_legacy_entry(paths, e))
                .collect();
            (list, true)
        }
        Err(_) => (Vec::new(), true),
    }
}

/// Flip the `enabled` state of a unit by moving it in/out of the disabled dir.
pub fn set_enabled(paths: &Paths, service: &str, enable: bool) -> std::io::Result<PathBuf> {
    crate::util::ensure_dir(&paths.disabled_dir)?;
    let (src, dest) = if enable {
        (
            paths.disabled_dir.join(service),
            paths.services_dir.join(service),
        )
    } else {
        (
            paths.services_dir.join(service),
            paths.disabled_dir.join(service),
        )
    };
    fs::rename(&src, &dest)?;
    Ok(dest)
}

/// Environment variables the daemon exports for every service.
pub fn service_env(
    service: &Service,
    notify_socket: &Path,
    log_file: &Path,
) -> Vec<(String, String)> {
    let mut env: Vec<(String, String)> = service
        .environment
        .iter()
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    // Un-prefixed names. `NOTIFY_SOCKET` is what sd_notify(3) expects, so
    // systemd-notify-aware daemons work without changes.
    env.push(("SERVICE_NAME".into(), service.name.clone()));
    env.push((
        "NOTIFY_SOCKET".into(),
        notify_socket.display().to_string(),
    ));
    env.push(("LOG_FILE".into(), log_file.display().to_string()));
    env.push(("PATH".into(), default_path()));
    // Deprecated aliases for scripts written against 1.x.
    env.push(("TUX_SERVICE_NAME".into(), service.name.clone()));
    env.push((
        "TUX_NOTIFY_SOCKET".into(),
        notify_socket.display().to_string(),
    ));
    env.push(("TUX_LOG_FILE".into(), log_file.display().to_string()));
    env
}

/// Default `PATH` when the daemon was booted without one.
pub fn default_path() -> String {
    env::var("PATH")
        .unwrap_or_else(|_| "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn parses_directive_spellings() {
        // Plain, un-prefixed form.
        let a = parse_directives("# Restart: on-failure\n");
        assert_eq!(a, vec![("RESTART".to_string(), "on-failure".to_string())]);

        // `=` instead of `:`, and values that the old parser rejected.
        let b = parse_directives("#Restart = Failed\n");
        assert_eq!(b, vec![("RESTART".to_string(), "Failed".to_string())]);

        // Any capitalisation + tabs.
        let c = parse_directives("#\trestart:\tnotify\n");
        assert_eq!(c, vec![("RESTART".to_string(), "notify".to_string())]);

        // A trailing note after the value is documentation, not part of it.
        let d = parse_directives("# Type: notify   # wait for READY=1\n");
        assert_eq!(d, vec![("TYPE".to_string(), "notify".to_string())]);
        let e = parse_directives("# Restart=on-failure # restart when it dies\n");
        assert_eq!(e, vec![("RESTART".to_string(), "on-failure".to_string())]);
        // ...but a '#' inside a word is data.
        let f = parse_directives("# Environment: PS1=a#b\n");
        assert_eq!(f, vec![("ENVIRONMENT".to_string(), "PS1=a#b".to_string())]);

        // Not a comment -> ignored.
        assert!(parse_directives("echo Restart: always\n").is_empty());
        // No separator -> ignored.
        assert!(parse_directives("# Restart always\n").is_empty());
    }

    #[test]
    fn legacy_tux_prefix_still_parses() {
        // 1.x scripts used `# TUX-Restart: ...`; keep accepting them.
        let a = parse_directives("# TUX-Restart: on-failure\n");
        assert_eq!(a, vec![("RESTART".to_string(), "on-failure".to_string())]);
        let b = parse_directives("#TUX-Restart = Failed\n");
        assert_eq!(b, vec![("RESTART".to_string(), "Failed".to_string())]);
        let c = parse_directives("# tux-type: notify\n");
        assert_eq!(c, vec![("TYPE".to_string(), "notify".to_string())]);
    }

    #[test]
    fn unknown_keys_are_ignored_not_diagnosed() {
        let mut svc = Service::new("20-web", PathBuf::from("/etc/rc.d/20-web"), 0);
        svc.apply_directives("# Note: this is just a comment\n# 依赖: 08-dbus\n");
        assert!(svc.warnings.is_empty(), "{:?}", svc.warnings);
    }

    #[test]
    fn restart_values_accept_legacy_spellings() {
        assert_eq!(Restart::parse("Failed"), Some(Restart::OnFailure));
        assert_eq!(Restart::parse("ALWAYS"), Some(Restart::Always));
        assert_eq!(Restart::parse("banana"), None);
    }

    #[test]
    fn durations() {
        assert_eq!(parse_duration("500ms"), Some(Duration::from_millis(500)));
        assert_eq!(parse_duration("3s"), Some(Duration::from_secs(3)));
        assert_eq!(parse_duration("5"), Some(Duration::from_secs(5)));
        assert_eq!(parse_duration("2m"), Some(Duration::from_secs(120)));
        assert_eq!(parse_duration("nope"), None);
    }

    fn tempdir(tag: &str) -> PathBuf {
        let mut p = env::temp_dir();
        p.push(format!(
            "sysXinit-core-test-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&p).unwrap();
        p
    }

    fn write_service(dir: &Path, name: &str, body: &str) {
        let path = dir.join(name);
        let mut f = fs::File::create(&path).unwrap();
        f.write_all(body.as_bytes()).unwrap();
        drop(f);
        let mut perms = fs::metadata(&path).unwrap().permissions();
        use std::os::unix::fs::PermissionsExt;
        perms.set_mode(0o755);
        fs::set_permissions(&path, perms).unwrap();
    }

    #[test]
    fn discovery_orders_numeric_prefixes_like_the_cpp_version() {
        let dir = tempdir("discovery");
        write_service(&dir, "zzz-last", "#!/bin/sh\nsleep 1\n");
        write_service(&dir, "10-b", "#!/bin/sh\nsleep 1\n");
        write_service(&dir, "02-a", "#!/bin/sh\nsleep 1\n");
        write_service(&dir, "02-a-first", "#!/bin/sh\nsleep 1\n");

        let paths = Paths {
            services_dir: dir.clone(),
            ..Paths::default()
        };
        let d = discover(&paths);
        let names: Vec<_> = d.services.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["02-a", "02-a-first", "10-b", "zzz-last"]);
        // numeric prefixes come before plain names
        assert!(d.services[0].stage.is_some());
        assert!(d.services[3].stage.is_none());
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn directives_are_read_from_the_script() {
        let dir = tempdir("directives");
        write_service(
            &dir,
            "20-web",
            "#!/bin/sh\n# Restart: always\n# Type: notify\n# Requires: 08-dbus net\n# Before: 30-greeter\n# Environment: FOO=bar BAZ=qux\n# Args: --verbose\n",
        );
        let paths = Paths {
            services_dir: dir.clone(),
            ..Paths::default()
        };
        let d = discover(&paths);
        assert_eq!(d.services.len(), 1);
        let s = &d.services[0];
        assert_eq!(s.restart, Restart::Always);
        assert_eq!(s.kind, ServiceType::Notify);
        assert_eq!(s.requires, ["08-dbus", "net"]);
        assert_eq!(s.before, ["30-greeter"]);
        assert_eq!(s.environment.get("FOO"), Some(&"bar".to_string()));
        assert_eq!(s.args, ["--verbose"]);
        assert!(s.matches_reference("20-web"));
        assert!(s.matches_reference("web"));
        assert!(!s.matches_reference("unrelated"));
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn references_resolve_through_prefixes_and_suffixes() {
        let dir = tempdir("refs");
        write_service(&dir, "08-dbus", "#!/bin/sh\nsleep 1\n");
        let paths = Paths {
            services_dir: dir.clone(),
            ..Paths::default()
        };
        let d = discover(&paths);
        let dbus = &d.services[0];
        assert_eq!(dbus.name, "08-dbus");
        assert_eq!(dbus.alias, "dbus");
        assert!(dbus.matches_reference("dbus"));
        assert!(dbus.matches_reference("08-dbus"));
        assert!(dbus.matches_reference("08-dbus.service"));
        assert!(dbus.matches_reference("dbus.service"));
        assert!(!dbus.matches_reference("dbussy"));
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn legacy_startup_conf_is_the_fallback() {
        let dir = tempdir("legacy");
        let rc = dir.join("rc");
        fs::create_dir_all(&rc).unwrap();
        write_service(&rc, "old-service", "#!/bin/sh\nsleep 1\n");
        let conf = dir.join("startup.conf");
        fs::write(&conf, "# comment\n\nold-service\n").unwrap();

        let paths = Paths {
            services_dir: dir.join("missing-rc.d"),
            legacy_rc_dir: rc,
            legacy_startup_conf: conf,
            ..Paths::default()
        };
        let d = discover(&paths);
        assert!(d.used_legacy_list);
        assert_eq!(d.services.len(), 1);
        assert_eq!(d.services[0].name, "old-service");
        fs::remove_dir_all(&dir).ok();
    }
}
