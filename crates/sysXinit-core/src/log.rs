//! Console logging helpers.
//!
//! The tags and colours are kept identical to the C++ implementation so that
//! existing boot logs / screenshots still look the same:
//!
//! * `[FF]` green  — success / "fine"
//! * `[EE]` red    — error
//! * `[II]` blue   — informational
//! * `[WW]` yellow — warning

use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};

pub const RESET: &str = "\x1b[0m";
pub const RED: &str = "\x1b[31m";
pub const GREEN: &str = "\x1b[32m";
pub const YELLOW: &str = "\x1b[33m";
pub const BLUE: &str = "\x1b[34m";
pub const CYAN: &str = "\x1b[36m";

static COLOUR: AtomicBool = AtomicBool::new(true);
static QUIET: AtomicBool = AtomicBool::new(false);
/// Optional file every console line is mirrored to. There is no journald here,
/// so this is how a boot becomes debuggable after the fact.
static MIRROR_FD: AtomicI32 = AtomicI32::new(-1);

/// Enable or disable ANSI colours globally (disabled automatically when
/// stdout is not a terminal, unless `--colour=always` was requested).
pub fn set_colour(enabled: bool) {
    COLOUR.store(enabled, Ordering::Relaxed);
}

pub fn colour_enabled() -> bool {
    COLOUR.load(Ordering::Relaxed)
}

/// Suppress everything except errors.
pub fn set_quiet(quiet: bool) {
    QUIET.store(quiet, Ordering::Relaxed);
}

pub fn is_quiet() -> bool {
    QUIET.load(Ordering::Relaxed)
}

fn paint(colour: &str, tag: &str) -> String {
    if colour_enabled() {
        format!("{colour}{tag}{RESET} ")
    } else {
        format!("{tag} ")
    }
}

/// Mirror every log line to `path` (truncating it). Returns the previous
/// setting so callers can restore it (tests).
pub fn set_mirror_file(path: &std::path::Path) -> std::io::Result<()> {
    use std::os::fd::IntoRawFd;
    let file = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(path)?;
    let fd = file.into_raw_fd();
    let old = MIRROR_FD.swap(fd, Ordering::Relaxed);
    if old >= 0 {
        unsafe { libc::close(old) };
    }
    // Unbuffered writes: PID 1 may be killed at any moment (panic, reboot).
    Ok(())
}

fn emit(line: String, to_stderr: bool) {
    // Single write() per line: init runs before/while other processes write to
    // the console, and a line-atomic write keeps interleaving readable.
    let mut buf = line.into_bytes();
    buf.push(b'\n');
    let fd = if to_stderr {
        libc::STDERR_FILENO
    } else {
        libc::STDOUT_FILENO
    };
    unsafe {
        libc::write(fd, buf.as_ptr() as *const libc::c_void, buf.len());
    }
    let mirror = MIRROR_FD.load(Ordering::Relaxed);
    if mirror >= 0 {
        // Strip ANSI escapes: the boot log is meant to be greppable.
        let plain = strip_ansi(&buf);
        unsafe {
            libc::write(mirror, plain.as_ptr() as *const libc::c_void, plain.len());
        }
    }
}

/// Remove `ESC [ ... m` sequences.
fn strip_ansi(buf: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(buf.len());
    let mut i = 0;
    while i < buf.len() {
        if buf[i] == 0x1b && i + 1 < buf.len() && buf[i + 1] == b'[' {
            i += 2;
            while i < buf.len() && buf[i] != b'm' {
                i += 1;
            }
            i += 1;
        } else {
            out.push(buf[i]);
            i += 1;
        }
    }
    out
}

/// `[FF]` — operation succeeded.
pub fn ok(msg: impl AsRef<str>) {
    if is_quiet() {
        return;
    }
    emit(format!("{}{}", paint(GREEN, "[FF]"), msg.as_ref()), false);
}

/// `[II]` — neutral information.
pub fn info(msg: impl AsRef<str>) {
    if is_quiet() {
        return;
    }
    emit(format!("{}{}", paint(BLUE, "[II]"), msg.as_ref()), false);
}

/// `[WW]` — something is off but not fatal.
pub fn warn(msg: impl AsRef<str>) {
    emit(format!("{}{}", paint(YELLOW, "[WW]"), msg.as_ref()), true);
}

/// `[EE]` — failure.
pub fn err(msg: impl AsRef<str>) {
    emit(format!("{}{}", paint(RED, "[EE]"), msg.as_ref()), true);
}

/// Print a raw line to the console (used for banners / pretty reports).
pub fn raw(msg: impl AsRef<str>) {
    if is_quiet() {
        return;
    }
    emit(msg.as_ref().to_string(), false);
}

/// Flush the C stdio buffers and the kernel page cache. Called right before
/// reboot/poweroff.
pub fn sync_disks() {
    unsafe {
        libc::sync();
    }
}

/// Is `fd` a terminal?
pub fn is_tty(fd: libc::c_int) -> bool {
    unsafe { libc::isatty(fd) == 1 }
}

/// Convenience used by the tools before writing a banner: auto-disable colour
/// when stdout is redirected.
pub fn autodetect_colour(force: Option<bool>) {
    let enabled = force.unwrap_or_else(|| is_tty(libc::STDOUT_FILENO));
    set_colour(enabled);
}
