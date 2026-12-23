//! Small filesystem / string helpers shared by every binary.

use std::ffi::CString;
use std::fs;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

/// Trim spaces/tabs/CR/LF (the C++ code hand-rolled this everywhere).
pub fn trim(s: &str) -> &str {
    s.trim_matches(|c: char| c == ' ' || c == '\t' || c == '\r' || c == '\n')
}

/// Convert a path into a `CString` for the libc calls.
pub fn cstr(path: &Path) -> io::Result<CString> {
    CString::new(path.as_os_str().as_bytes()).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("path contains NUL: {}", path.display()),
        )
    })
}

/// `access(path, X_OK)` — used to pick up "runnable" service scripts.
pub fn is_executable(path: &Path) -> bool {
    let Ok(c) = cstr(path) else {
        return false;
    };
    unsafe { libc::access(c.as_ptr(), libc::X_OK) == 0 }
}

/// Regular file check that follows symlinks (same as `stat()` in C++).
pub fn is_regular_file(path: &Path) -> bool {
    fs::metadata(path).map(|m| m.is_file()).unwrap_or(false)
}

/// `mkdir -p`-lite: create a single level, treat EEXIST as success.
///
/// Mirrors the C++ `ensure_dir` helper, including the "exists but is not a
/// directory" error path.
pub fn ensure_dir(path: &Path) -> io::Result<()> {
    match fs::metadata(path) {
        Ok(meta) => {
            if meta.is_dir() {
                Ok(())
            } else {
                Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    format!("{} exists and is not a directory", path.display()),
                ))
            }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => match fs::create_dir(path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Ok(()),
            Err(e) => Err(e),
        },
        Err(e) => Err(e),
    }
}

/// Like [`ensure_dir`] but also creates missing parents.
pub fn ensure_dir_all(path: &Path) -> io::Result<()> {
    match fs::metadata(path) {
        Ok(meta) if meta.is_dir() => Ok(()),
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!("{} exists and is not a directory", path.display()),
        )),
        Err(_) => fs::create_dir_all(path),
    }
}

/// Last `n` lines of a file, without shelling out to `tail`.
pub fn tail_file(path: &Path, n: usize) -> io::Result<Vec<String>> {
    let content = fs::read_to_string(path)?;
    let mut lines: Vec<&str> = content.lines().collect();
    let start = lines.len().saturating_sub(n);
    lines.drain(..start);
    Ok(lines.into_iter().map(|s| s.to_string()).collect())
}

/// Strip a `.service` suffix and a leading `NN-`/`NN_` numeric prefix, so that
/// dependency lines may reference a unit by any of its spellings.
pub fn unit_alias(name: &str) -> String {
    let name = name.strip_suffix(".service").unwrap_or(name);
    let digits = name
        .char_indices()
        .take_while(|(_, c)| c.is_ascii_digit())
        .count();
    if digits > 0 {
        let rest = &name[digits..];
        if let Some(stripped) = rest.strip_prefix('-').or_else(|| rest.strip_prefix('_')) {
            if !stripped.is_empty() {
                return stripped.to_string();
            }
        }
    }
    name.to_string()
}

/// Parse the numeric prefix of `12-dhcpcd` -> `Some(12)`.
pub fn numeric_prefix(name: &str) -> Option<i64> {
    let digits = name
        .char_indices()
        .take_while(|(_, c)| c.is_ascii_digit())
        .count();
    if digits == 0 {
        return None;
    }
    let rest = &name[digits..];
    if !(rest.starts_with('-') || rest.starts_with('_')) {
        return None;
    }
    name[..digits].parse::<i64>().ok()
}

/// Human readable duration such as `1.23s`.
pub fn fmt_duration(d: std::time::Duration) -> String {
    let ms = d.as_millis();
    if ms < 1000 {
        format!("{ms}ms")
    } else {
        format!("{:.2}s", d.as_secs_f64())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unit_alias_strips_prefix_and_suffix() {
        assert_eq!(unit_alias("12-dhcpcd"), "dhcpcd");
        assert_eq!(unit_alias("02_getty"), "getty");
        assert_eq!(unit_alias("dbus.service"), "dbus");
        assert_eq!(unit_alias("08-dbus.service"), "dbus");
        assert_eq!(unit_alias("10-NetworkManager"), "NetworkManager");
        assert_eq!(unit_alias("-weird"), "-weird");
    }

    #[test]
    fn numeric_prefix_works() {
        assert_eq!(numeric_prefix("00-udev"), Some(0));
        assert_eq!(numeric_prefix("13-systemd-resolved"), Some(13));
        assert_eq!(numeric_prefix("udev"), None);
        assert_eq!(numeric_prefix("12dhcpcd"), None);
    }
}
