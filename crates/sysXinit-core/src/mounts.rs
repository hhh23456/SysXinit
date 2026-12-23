//! Early-boot filesystem setup.
//!
//! Same mount set as the C++ `SysMount()`, with two differences:
//!
//! * mount points are read from `/proc/self/mountinfo` properly (field 5,
//!   octal-escaped) instead of a substring search that could report a false
//!   positive for `/run/lock` inside a longer path;
//! * mounts that do not depend on each other run **in parallel** (grouped, so
//!   `/dev` still comes before `/dev/pts` and `/run` before `/run/lock`).

use std::ffi::CString;
use std::fs;
use std::io;
use std::path::Path;
use std::sync::Mutex;
use std::thread;

use crate::log;
use crate::util::{cstr, ensure_dir};

/// One entry of the mount table.
#[derive(Clone, Copy, Debug)]
pub struct MountSpec {
    pub source: Option<&'static str>,
    pub target: &'static str,
    pub fstype: &'static str,
    pub flags: libc::c_ulong,
    pub data: Option<&'static str>,
    /// Mounts with the same group run concurrently; groups run in order.
    pub group: u32,
}

impl MountSpec {
    const fn new(
        source: Option<&'static str>,
        target: &'static str,
        fstype: &'static str,
        flags: libc::c_ulong,
        data: Option<&'static str>,
        group: u32,
    ) -> Self {
        Self {
            source,
            target,
            fstype,
            flags,
            data,
            group,
        }
    }
}

/// The boot mount table, in dependency order.
///
/// Group 0: `/dev` (everything else depends on it)
/// Group 1: `/proc`, `/sys`
/// Group 2: independent leaves below `/sys`, plus `/tmp`, `/dev/shm`, `/run`
/// Group 3: things that need group 2 (`/dev/pts` wants `/dev`, `/run/lock` wants `/run`)
pub fn default_mounts() -> Vec<MountSpec> {
    vec![
        MountSpec::new(
            Some("devtmpfs"),
            "/dev",
            "devtmpfs",
            libc::MS_NOSUID | libc::MS_NODEV,
            None,
            0,
        ),
        MountSpec::new(
            None,
            "/proc",
            "proc",
            libc::MS_NOSUID | libc::MS_NOEXEC | libc::MS_NODEV,
            None,
            1,
        ),
        MountSpec::new(
            None,
            "/sys",
            "sysfs",
            libc::MS_NOSUID | libc::MS_NOEXEC | libc::MS_NODEV,
            None,
            1,
        ),
        MountSpec::new(
            Some("securityfs"),
            "/sys/kernel/security",
            "securityfs",
            0,
            None,
            2,
        ),
        // cgroup v2 first: systemd-logind, systemd-udevd and friends expect a
        // unified hierarchy, and the init uses it to track daemonised services.
        // The entries for one target are alternatives tried in order, so the
        // old tmpfs behaviour is still what happens on a kernel without
        // cgroup2.
        MountSpec::new(
            None,
            "/sys/fs/cgroup",
            "cgroup2",
            libc::MS_NOSUID | libc::MS_NOEXEC | libc::MS_NODEV,
            None,
            2,
        ),
        MountSpec::new(
            None,
            "/sys/fs/cgroup",
            "tmpfs",
            libc::MS_NOSUID | libc::MS_NODEV,
            Some("mode=0755"),
            2,
        ),
        MountSpec::new(
            None,
            "/tmp",
            "tmpfs",
            libc::MS_NOSUID | libc::MS_NODEV,
            Some("mode=1777"),
            2,
        ),
        MountSpec::new(
            None,
            "/dev/shm",
            "tmpfs",
            libc::MS_NOSUID | libc::MS_NODEV,
            Some("mode=1777"),
            2,
        ),
        MountSpec::new(
            None,
            "/run",
            "tmpfs",
            libc::MS_NOSUID | libc::MS_NODEV,
            Some("mode=0755"),
            2,
        ),
        MountSpec::new(Some("devpts"), "/dev/pts", "devpts", 0, None, 3),
        MountSpec::new(
            None,
            "/run/lock",
            "tmpfs",
            libc::MS_NOSUID | libc::MS_NODEV,
            None,
            3,
        ),
    ]
}

/// Unescape octal sequences (`\040` -> space) used by mountinfo.
fn unescape_mountinfo(field: &str) -> String {
    let bytes = field.as_bytes();
    let mut out = String::with_capacity(field.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 3 < bytes.len() {
            let oct = &field[i + 1..i + 4];
            if let Ok(v) = u8::from_str_radix(oct, 8) {
                out.push(v as char);
                i += 4;
                continue;
            }
        }
        out.push(bytes[i] as char);
        i += 1;
    }
    out
}

/// Parse `/proc/self/mountinfo` into a list of mount points.
pub fn mount_points() -> Vec<String> {
    let Ok(content) = fs::read_to_string("/proc/self/mountinfo") else {
        return Vec::new();
    };
    content
        .lines()
        .filter_map(|line| line.split_whitespace().nth(4))
        .map(unescape_mountinfo)
        .collect()
}

/// Is `target` already a mount point?
pub fn is_mounted(target: &str) -> bool {
    mount_points().iter().any(|p| p == target)
}

/// Map a `/proc/mounts` option string to `MS_*` flags.
fn options_to_flags(options: &str) -> libc::c_ulong {
    let mut flags: libc::c_ulong = 0;
    for opt in options.split(',') {
        match opt {
            "ro" => flags |= libc::MS_RDONLY,
            "nosuid" => flags |= libc::MS_NOSUID,
            "nodev" => flags |= libc::MS_NODEV,
            "noexec" => flags |= libc::MS_NOEXEC,
            "sync" => flags |= libc::MS_SYNCHRONOUS,
            "dirsync" => flags |= libc::MS_DIRSYNC,
            "noatime" => flags |= libc::MS_NOATIME,
            "nodiratime" => flags |= libc::MS_NODIRATIME,
            "relatime" => flags |= libc::MS_RELATIME,
            "lazytime" => flags |= libc::MS_LAZYTIME,
            _ => {}
        }
    }
    flags
}

/// Remount `/` read-write.
///
/// The kernel hands PID 1 a **read-only** root filesystem (`ro` on the kernel
/// command line); it is the init's job to flip it back, which is what
/// `systemd-remount-fs.service` does. Without this, the very first attempt to
/// create `/var/log/sysxinit` fails — and on the first real Debian boot that
/// made the init exit, which the kernel turns into `Kernel panic - attempted to
/// kill init!`.
pub fn remount_root_rw() -> std::io::Result<()> {
    let content = fs::read_to_string("/proc/mounts")?;
    let line = content
        .lines()
        .find(|l| l.split_whitespace().nth(1) == Some("/"))
        .ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::NotFound, "/ not in /proc/mounts")
        })?;
    let fields: Vec<&str> = line.split_whitespace().collect();
    let (source, target, fstype, options) = (
        fields[0],
        fields[1],
        fields[2],
        fields.get(3).copied().unwrap_or(""),
    );
    if !options.split(',').any(|o| o == "ro") {
        return Ok(()); // already writable
    }
    let flags = options_to_flags(options) & !libc::MS_RDONLY;
    let c_source = CString::new(source)?;
    let c_target = CString::new(target)?;
    let c_fstype = CString::new(fstype)?;
    let rc = unsafe {
        libc::mount(
            c_source.as_ptr(),
            c_target.as_ptr(),
            c_fstype.as_ptr(),
            flags | libc::MS_REMOUNT,
            std::ptr::null(),
        )
    };
    if rc == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

/// Result of a single mount attempt.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MountOutcome {
    Mounted,
    AlreadyMounted,
    Failed(String),
}

#[derive(Clone, Debug, Default)]
pub struct MountReport {
    pub mounted: Vec<String>,
    pub already: Vec<String>,
    pub failed: Vec<(String, String)>,
}

impl MountReport {
    pub fn ok(&self) -> bool {
        self.failed.is_empty()
    }

    pub fn merge(&mut self, other: MountReport) {
        self.mounted.extend(other.mounted);
        self.already.extend(other.already);
        self.failed.extend(other.failed);
    }
}

/// Mount one entry, creating the target directory first.
pub fn mount_one(spec: &MountSpec) -> MountOutcome {
    let target = Path::new(spec.target);
    if let Err(e) = ensure_dir(target) {
        return MountOutcome::Failed(format!("cannot create {}: {e}", spec.target));
    }
    if is_mounted(spec.target) {
        return MountOutcome::AlreadyMounted;
    }

    let source = match spec.source {
        Some(s) => match CString::new(s) {
            Ok(c) => c,
            Err(_) => return MountOutcome::Failed("invalid source".into()),
        },
        None => CString::new(spec.fstype).expect("static fstype"),
    };
    let Ok(target_c) = cstr(target) else {
        return MountOutcome::Failed("invalid target".into());
    };
    let Ok(fstype) = CString::new(spec.fstype) else {
        return MountOutcome::Failed("invalid fstype".into());
    };
    let data = match spec.data {
        Some(d) => match CString::new(d) {
            Ok(c) => Some(c),
            Err(_) => return MountOutcome::Failed("invalid data".into()),
        },
        None => None,
    };

    let rc = unsafe {
        libc::mount(
            source.as_ptr(),
            target_c.as_ptr(),
            fstype.as_ptr(),
            spec.flags,
            data.as_ref()
                .map(|d| d.as_ptr() as *const libc::c_void)
                .unwrap_or(std::ptr::null()),
        )
    };
    if rc == 0 {
        MountOutcome::Mounted
    } else {
        MountOutcome::Failed(io::Error::last_os_error().to_string())
    }
}

/// Mount one target, trying its alternatives in order.
///
/// Several entries may share a `target`: they are alternatives (`cgroup2`, then
/// `tmpfs`), and the first one the kernel accepts wins.
fn mount_target(alts: &[MountSpec]) -> MountOutcome {
    let target = alts[0].target;
    if let Err(e) = ensure_dir(Path::new(target)) {
        return MountOutcome::Failed(format!("cannot create {target}: {e}"));
    }
    if is_mounted(target) {
        return MountOutcome::AlreadyMounted;
    }
    let mut last = None;
    for spec in alts {
        match mount_one(spec) {
            MountOutcome::Mounted => {
                if spec.fstype != alts[0].fstype {
                    log::info(format!(
                        "{target}: mounted as {} ({} unavailable)",
                        spec.fstype, alts[0].fstype
                    ));
                }
                return MountOutcome::Mounted;
            }
            MountOutcome::AlreadyMounted => return MountOutcome::AlreadyMounted,
            MountOutcome::Failed(e) => last = Some(e),
        }
    }
    MountOutcome::Failed(last.unwrap_or_else(|| "no mount specification".into()))
}

/// Run the boot mount table.
///
/// `parallel` controls whether independent targets within one group are
/// mounted at the same time; groups always run in ascending order (so `/dev`
/// exists before `/dev/pts`, and `/run` before `/run/lock`).
pub fn mount_all(specs: &[MountSpec], parallel: bool) -> MountReport {
    let mut report = MountReport::default();
    let mut groups: Vec<u32> = specs.iter().map(|s| s.group).collect();
    groups.sort_unstable();
    groups.dedup();

    for group in groups {
        // Targets in first-seen order, with their alternative specifications.
        let mut targets: Vec<(&'static str, Vec<MountSpec>)> = Vec::new();
        for spec in specs.iter().filter(|s| s.group == group) {
            match targets.iter_mut().find(|(t, _)| *t == spec.target) {
                Some((_, alts)) => alts.push(*spec),
                None => targets.push((spec.target, vec![*spec])),
            }
        }

        if parallel && targets.len() > 1 {
            // Mount the whole group concurrently; the workers only call
            // mount(2), the log stays ordered because the results are sorted
            // before being printed.
            let outcomes: Mutex<Vec<(&'static str, MountOutcome)>> = Mutex::new(Vec::new());
            thread::scope(|scope| {
                for (_, alts) in &targets {
                    let outcomes = &outcomes;
                    scope.spawn(move || {
                        let target = alts[0].target;
                        let outcome = mount_target(alts);
                        outcomes.lock().unwrap().push((target, outcome));
                    });
                }
            });
            let mut results = outcomes.into_inner().unwrap();
            results.sort_by_key(|(target, _)| *target);
            for (target, outcome) in results {
                record_target(&mut report, target, outcome, specs);
            }
        } else {
            for (target, alts) in &targets {
                let outcome = mount_target(alts);
                record_target(&mut report, target, outcome, specs);
            }
        }
    }
    report
}

fn record_target(
    report: &mut MountReport,
    target: &str,
    outcome: MountOutcome,
    specs: &[MountSpec],
) {
    let fstype = specs
        .iter()
        .find(|s| s.target == target)
        .map(|s| s.fstype)
        .unwrap_or("");
    match outcome {
        MountOutcome::Mounted => {
            log::ok(format!("Mounted {target} ({fstype})"));
            report.mounted.push(target.to_string());
        }
        MountOutcome::AlreadyMounted => {
            log::info(format!("Already mounted: {target}"));
            report.already.push(target.to_string());
        }
        MountOutcome::Failed(e) => {
            log::err(format!("Failed to mount {target}: {e}"));
            report.failed.push((target.to_string(), e));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_table_is_grouped_in_dependency_order() {
        let specs = default_mounts();
        let group = |t: &str| specs.iter().find(|s| s.target == t).unwrap().group;
        assert!(group("/dev") < group("/proc") || group("/dev") < group("/sys"));
        assert!(group("/dev") < group("/dev/pts"));
        assert!(group("/run") < group("/run/lock"));
        assert!(group("/sys") <= group("/sys/fs/cgroup"));
        // A target may appear several times, but only as consecutive
        // alternatives within the same group (cgroup2 -> tmpfs).
        for (i, spec) in specs.iter().enumerate() {
            for other in &specs[i + 1..] {
                if other.target == spec.target {
                    assert_eq!(
                        other.group, spec.group,
                        "{} appears in two groups",
                        spec.target
                    );
                }
            }
        }
        let unique: std::collections::BTreeSet<_> = specs.iter().map(|s| s.target).collect();
        assert!(unique.contains("/sys/fs/cgroup"));
    }

    #[test]
    fn octal_unescape_matches_mountinfo() {
        assert_eq!(unescape_mountinfo(r"/mnt/with\040space"), "/mnt/with space");
        assert_eq!(unescape_mountinfo("/plain"), "/plain");
        // A literal backslash is not a valid escape and must survive.
        assert_eq!(unescape_mountinfo(r"\\040"), "\\ ");
    }

    #[test]
    fn cgroup_target_has_a_cgroup2_alternative_before_tmpfs() {
        let specs = default_mounts();
        let alts: Vec<&str> = specs
            .iter()
            .filter(|s| s.target == "/sys/fs/cgroup")
            .map(|s| s.fstype)
            .collect();
        assert_eq!(alts, vec!["cgroup2", "tmpfs"]);
    }

    #[test]
    fn proc_and_root_are_mounted_on_a_running_system() {
        let points = mount_points();
        assert!(
            points.contains(&"/proc".to_string()),
            "no /proc in mountinfo"
        );
        assert!(points.iter().any(|p| p == "/"));
    }
}
