//! Shared core for the sysXinit init system.
//!
//! Everything in here is dependency-free apart from `libc`, so the resulting
//! PID 1 binary stays small, statically linkable and easy to audit.

pub mod cgroup;
pub mod config;
pub mod control;
pub mod log;
pub mod mounts;
pub mod ordering;
pub mod paths;
pub mod process;
pub mod signals;
pub mod util;

/// Version string reported by every binary in the workspace.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
