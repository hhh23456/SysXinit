//! The supervisor: parallel startup, service monitoring, restarts, control.
//!
//! Lifecycle of one unit:
//!
//! ```text
//!   Inactive --start--> Starting --ready--> Running
//!                          |                  |
//!                          |                  +--exit--> (restart policy) --> Starting
//!                          +--failed--> Failed / GaveUp
//! ```
//!
//! Supervised children are tracked in `pid_index`; PID 1 additionally reaps
//! *every* orphan through `process::reap_any()`, so the process table never
//! fills up with zombies from services that daemonise themselves.

use std::collections::HashMap;
use std::io;
use std::os::unix::net::UnixDatagram;
use std::sync::mpsc::{channel, Receiver, Sender};
use std::thread;
use std::time::{Duration, Instant};

use sysxinit_core::cgroup::CgroupRoot;
use sysxinit_core::config::{self, Discovery, Restart, Service, ServiceType};
use sysxinit_core::control::{self, Command, Response};
use sysxinit_core::log;
use sysxinit_core::ordering::{self, Plan, StartMode};
use sysxinit_core::process::{self, ChildSpec, ExitStatus};
use sysxinit_core::signals::{SignalEvent, SignalWatcher};
use sysxinit_core::util::{ensure_dir, fmt_duration, tail_file};

use crate::args::Options;
use crate::shutdown;

/// How long a daemonising script gets to produce the daemon it started before
/// its exit is taken as final. Only used for units that declare `TUX-Exec:`.
const SETTLE_WINDOW: Duration = Duration::from_millis(1500);

/// What the init should do once every service is stopped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    PowerOff,
    Reboot,
    Halt,
}

impl Action {
    pub fn as_str(self) -> &'static str {
        match self {
            Action::PowerOff => "poweroff",
            Action::Reboot => "reboot",
            Action::Halt => "halt",
        }
    }
}

/// Observable state of a unit (also what `initctl status` reports).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UnitState {
    Inactive,
    Starting,
    Running,
    Stopping,
    /// Ran and exited successfully (a `oneshot`, or a script that finished).
    Exited,
    Failed,
    GaveUp,
}

impl UnitState {
    pub fn as_str(self) -> &'static str {
        match self {
            UnitState::Inactive => "stopped",
            UnitState::Starting => "starting",
            UnitState::Running => "running",
            UnitState::Stopping => "stopping",
            UnitState::Exited => "exited",
            UnitState::Failed => "failed",
            UnitState::GaveUp => "gave-up",
        }
    }
}

/// Runtime state of one unit.
#[derive(Debug)]
struct Unit {
    state: UnitState,
    /// The direct child we forked, while it is still alive.
    pid: Option<libc::pid_t>,
    /// Session id of the service. Every unit is started with `setsid()`, so the
    /// whole tree it spawns shares this — the fallback liveness source when
    /// cgroup v2 is unavailable.
    sid: libc::pid_t,
    /// cgroup name (inside `CgroupRoot::SLICE`) when cgroups are in use.
    cgroup: Option<String>,
    /// Live processes belonging to this unit (cgroup members or session peers),
    /// refreshed periodically.
    live: Vec<libc::pid_t>,
    /// Where `live` came from: `cgroup` or `session`.
    tracked_by: &'static str,
    /// True when the script exited but processes of the unit are still alive:
    /// `systemd-udevd --daemon`, `setsid agetty`, `dbus-daemon --fork &`, ...
    daemonised: bool,
    /// Readiness flag: for `simple` units it is set right after fork.
    ready: bool,
    /// Number of automatic restarts inside the current window.
    restarts: u32,
    window_start: Instant,
    last_exit: Option<ExitStatus>,
    /// `initctl restart` asked for a restart whatever the policy says.
    force_restart: bool,
    /// We asked this unit to stop, so its SIGTERM exit is not a failure.
    stop_requested: bool,
    /// A script that daemonises with `setsid()` leaves nothing behind in its
    /// session, so "the forked pid is gone" is not proof that the service is
    /// dead. While this deadline is in the future the unit is re-checked
    /// against its `TUX-Exec:` names before the exit is taken as final.
    settle_deadline: Option<Instant>,
    /// When a delayed restart becomes due.
    restart_at: Option<Instant>,
    started_at: Option<Instant>,
}

impl Unit {
    fn new() -> Self {
        Self {
            state: UnitState::Inactive,
            pid: None,
            sid: 0,
            cgroup: None,
            live: Vec::new(),
            tracked_by: "session",
            daemonised: false,
            ready: false,
            restarts: 0,
            window_start: Instant::now(),
            last_exit: None,
            force_restart: false,
            stop_requested: false,
            settle_deadline: None,
            restart_at: None,
            started_at: None,
        }
    }

    fn is_active(&self) -> bool {
        matches!(
            self.state,
            UnitState::Starting | UnitState::Running | UnitState::Stopping
        )
    }

    /// The pid worth showing: the service's own process while it runs, or the
    /// first member of its process tree once the script daemonised.
    fn display_pid(&self) -> Option<libc::pid_t> {
        self.pid.or_else(|| self.live.first().copied())
    }

    fn proc_count(&self) -> usize {
        self.live.len()
    }
}

/// Events funnelled into the supervisor's single-threaded loop.
enum Event {
    Signal(SignalEvent),
    /// A control client is waiting for the answer on the given channel.
    Control(Command, Sender<Response>),
}

pub struct Supervisor {
    opts: Options,
    services: Vec<Service>,
    units: Vec<Unit>,
    pid_index: HashMap<libc::pid_t, usize>,
    /// cgroup v2 root, when the kernel and our privileges allow it.
    cgroup: Option<CgroupRoot>,
    /// Notification sockets for `TUX-Type: notify` units.
    notify: HashMap<usize, UnixDatagram>,
    events: Receiver<Event>,
    /// Set when a shutdown was requested (signal or control command).
    pending_action: Option<Action>,
    shutting_down: bool,
    started_at: Instant,
    /// Last time every unit's process tree was re-counted.
    last_liveness: Instant,
    discovery: Discovery,
}

impl Supervisor {
    fn new(opts: Options, events: Receiver<Event>) -> Self {
        let discovery = config::discover(&opts.paths);
        let services = discovery.services.clone();
        let units = (0..services.len()).map(|_| Unit::new()).collect();
        Self {
            opts,
            services,
            units,
            pid_index: HashMap::new(),
            cgroup: None,
            notify: HashMap::new(),
            events,
            pending_action: None,
            shutting_down: false,
            started_at: Instant::now(),
            last_liveness: Instant::now(),
            discovery,
        }
    }

    fn paths(&self) -> &sysxinit_core::paths::Paths {
        &self.opts.paths
    }

    /// Sanity-check the environment and prepare runtime directories/sockets.
    pub fn prepare(&mut self) -> io::Result<()> {
        for warning in &self.discovery.warnings {
            log::warn(warning);
        }
        for svc in &self.services {
            for warning in &svc.warnings {
                log::warn(format!("{}: {warning}", svc.name));
            }
            if svc.restart != Restart::Never || self.opts.verbose {
                log::info(format!(
                    "{}: type {}, restart {}",
                    svc.name,
                    svc.kind.as_str(),
                    svc.restart.as_str()
                ));
            }
        }
        // A missing directory must never take the boot down: log services
        // without a log file rather than exiting as PID 1.
        if let Err(e) = ensure_dir(&self.opts.paths.log_dir) {
            log::err(format!(
                "cannot create log directory {}: {e}",
                self.opts.paths.log_dir.display()
            ));
        }
        if let Err(e) = ensure_dir(&self.opts.paths.run_dir) {
            log::err(format!(
                "cannot create runtime directory {}: {e}",
                self.opts.paths.run_dir.display()
            ));
        }

        // Process-tree accounting. cgroup v2 gives an exact answer ("which
        // processes belong to this service right now"), which is what makes
        // `initctl status` trustworthy for daemonising scripts.
        if let Some(root) = &self.opts.cgroup_root {
            let cg = CgroupRoot::new(root.clone()).probe();
            if cg.is_usable() {
                log::info(format!(
                    "Tracking services with cgroups under {}",
                    root.display()
                ));
                self.cgroup = Some(cg);
            } else {
                log::info("Tracking services by session (same-process-tree fallback)");
            }
        } else if self.opts.verbose {
            log::info("cgroup tracking disabled (--no-cgroup)");
        }

        // Per-service notification sockets (only for units that asked for it).
        for (idx, svc) in self.services.iter().enumerate() {
            if svc.kind != ServiceType::Notify {
                continue;
            }
            let path = self.opts.paths.notify_socket(&svc.name);
            if path.exists() {
                let _ = std::fs::remove_file(&path);
            }
            match UnixDatagram::bind(&path) {
                Ok(sock) => {
                    sock.set_nonblocking(true)?;
                    self.notify.insert(idx, sock);
                }
                Err(e) => log::warn(format!(
                    "{}: cannot create notification socket {}: {e}",
                    svc.name,
                    path.display()
                )),
            }
        }

        if self.services.is_empty() {
            log::warn(format!(
                "no services found in {}",
                self.opts.paths.services_dir.display()
            ));
        }
        Ok(())
    }

    /// Start every discovered service according to the plan.
    pub fn start_all(&mut self) -> Plan {
        let plan = ordering::plan(&self.services, self.opts.mode);
        for warning in &plan.warnings {
            log::warn(warning);
        }
        if self.services.is_empty() {
            return plan;
        }
        log::info(format!(
            "Starting {} service(s): mode={} batches={} max-parallel={}{}",
            plan.total(),
            self.opts.mode.as_str(),
            plan.batches.len(),
            plan.max_width(),
            if self.opts.jobs > 0 {
                format!(" jobs={}", self.opts.jobs)
            } else {
                String::new()
            }
        ));

        let started = Instant::now();
        for batch in plan.batches.clone() {
            if self.pending_action.is_some() {
                log::warn("shutdown requested during startup, aborting the remaining stages");
                break;
            }
            self.start_batch(&batch);
            self.await_batch_ready(&batch);
            // The legacy `--mode serial` also kept an artificial gap between
            // services; it is off by default here because not wasting those
            // seconds is the whole point of the rewrite.
            if self.opts.mode == StartMode::Serial && !self.opts.serial_delay.is_zero() {
                thread::sleep(self.opts.serial_delay);
            }
        }
        log::ok(format!(
            "Startup finished in {} ({} service(s) launched)",
            fmt_duration(started.elapsed()),
            self.units.iter().filter(|u| u.is_active()).count()
        ));
        plan
    }

    /// Fork the units of one batch, honouring `--jobs`.
    fn start_batch(&mut self, batch: &[usize]) {
        let jobs = self.opts.jobs;
        if jobs == 0 || batch.len() <= jobs {
            for &idx in batch {
                self.start_unit(idx);
            }
        } else {
            for chunk in batch.chunks(jobs) {
                for &idx in chunk {
                    self.start_unit(idx);
                }
                // Wait for this chunk to be ready before starting the next one:
                // `--jobs` means "at most N starting at the same moment".
                self.await_batch_ready(chunk);
            }
        }
    }

    /// Wait until every unit of the batch is ready (or its start timed out).
    fn await_batch_ready(&mut self, batch: &[usize]) {
        let waiting: Vec<usize> = batch
            .iter()
            .copied()
            .filter(|&idx| {
                self.services[idx].kind.needs_readiness_wait()
                    || self.services[idx].kind == ServiceType::Notify
            })
            .collect();
        if waiting.is_empty() {
            return;
        }

        let deadline = Instant::now()
            + waiting
                .iter()
                .map(|&idx| self.start_timeout(idx))
                .max()
                .unwrap_or(Duration::ZERO);

        loop {
            self.poll_notify();
            self.poll_children();
            self.drain_signal_events();

            let all_ready = waiting
                .iter()
                .all(|&idx| self.units[idx].ready || !self.units[idx].is_active());
            if all_ready {
                return;
            }
            if self.pending_action.is_some() || Instant::now() >= deadline {
                for &idx in &waiting {
                    if !self.units[idx].ready && self.units[idx].is_active() {
                        log::warn(format!(
                            "{}: not ready after {}, continuing anyway",
                            self.services[idx].name,
                            fmt_duration(self.start_timeout(idx))
                        ));
                    }
                }
                return;
            }
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn start_timeout(&self, idx: usize) -> Duration {
        self.opts
            .start_timeout
            .unwrap_or(self.services[idx].start_timeout)
    }

    /// Fork one unit, put it in its cgroup and register it.
    fn start_unit(&mut self, idx: usize) -> Option<libc::pid_t> {
        if self.units[idx].is_active() {
            log::info(format!("{}: already running", self.services[idx].name));
            return self.units[idx].display_pid();
        }
        let svc = &self.services[idx];
        if !svc.path.exists() {
            log::err(format!("{}: {} disappeared", svc.name, svc.path.display()));
            self.units[idx].state = UnitState::Failed;
            return None;
        }

        // Fresh cgroup for this incarnation, so "is anything of this service
        // still alive?" is a single file read.
        let cgroup_name = svc.name.clone();
        let cgroup_dir = self
            .cgroup
            .as_ref()
            .and_then(|cg| cg.create(&cgroup_name).ok());
        if cgroup_dir.is_none() && self.cgroup.is_some() {
            log::warn(format!(
                "{}: cannot create its cgroup, falling back to session tracking",
                svc.name
            ));
        }
        let attach_fd = self
            .cgroup
            .as_ref()
            .filter(|_| cgroup_dir.is_some())
            .and_then(|cg| cg.open_attach_fd(&cgroup_name).ok());

        let log_file = self.opts.paths.log_file(&svc.name);
        let notify_socket = self.opts.paths.notify_socket(&svc.name);
        let spec = ChildSpec {
            program: svc.path.clone(),
            args: svc.args.clone(),
            env: config::service_env(svc, &notify_socket, &log_file),
            log_path: log_file,
            setsid: svc.setsid,
            stdin_null: true,
            cgroup_fd: attach_fd,
        };

        let result = process::spawn(&spec);
        // The parent's copy of the descriptor is not needed any more.
        if let Some(fd) = attach_fd {
            unsafe { libc::close(fd) };
        }

        match result {
            Ok(pid) => {
                let name = svc.name.clone();
                let kind = svc.kind;
                let unit = &mut self.units[idx];
                unit.pid = Some(pid);
                unit.sid = pid;
                unit.cgroup = cgroup_dir.as_ref().map(|_| cgroup_name.clone());
                unit.tracked_by = if unit.cgroup.is_some() {
                    "cgroup"
                } else {
                    "session"
                };
                unit.live = vec![pid];
                unit.daemonised = false;
                unit.stop_requested = false;
                unit.state = UnitState::Starting;
                unit.started_at = Some(Instant::now());
                unit.ready = kind == ServiceType::Simple;
                unit.restart_at = None;
                self.pid_index.insert(pid, idx);
                if kind == ServiceType::Simple {
                    self.units[idx].state = UnitState::Running;
                }
                log::ok(format!("Started {name} (pid {pid})"));
                Some(pid)
            }
            Err(e) => {
                log::err(format!("{}: fork failed: {e}", self.services[idx].name));
                self.units[idx].state = UnitState::Failed;
                if let Some(cg) = &self.cgroup {
                    cg.remove(&cgroup_name);
                }
                None
            }
        }
    }

    /// Recompute which processes still belong to a unit.
    ///
    /// cgroup members are authoritative when available; otherwise the unit's
    /// session is scanned (works for well-behaved daemons, misses the rare one
    /// that calls `setsid()` twice, e.g. glibc `daemon()`).
    fn refresh_liveness(&mut self, idx: usize) {
        let cgroup = self.units[idx].cgroup.clone();
        let sid = self.units[idx].sid;
        let (live, source) = self.live_processes(idx, cgroup.as_deref(), sid);
        self.units[idx].live = live;
        self.units[idx].tracked_by = source;
    }

    fn live_processes(
        &self,
        idx: usize,
        cgroup: Option<&str>,
        sid: libc::pid_t,
    ) -> (Vec<libc::pid_t>, &'static str) {
        let (candidates, source) = self.live_processes_cgroup_or_session(cgroup, sid);
        if !candidates.is_empty() {
            return (candidates, source);
        }
        // Both cgroup and session are empty. The service may have daemonised
        // outside them (glibc `daemon()` calls setsid()), or, like elogind,
        // moved itself to the root cgroup. `TUX-Exec:` names the daemon, so
        // it is the last resort even when the cgroup exists but is empty.
        let matched = self.matching_exec_pids(idx);
        if !matched.is_empty() {
            return (matched, "exec");
        }
        (candidates, source)
    }

    /// Pids of live processes that run one of the unit's `TUX-Exec:` names.
    fn matching_exec_pids(&self, idx: usize) -> Vec<libc::pid_t> {
        let matchers = &self.services[idx].exec_match;
        if matchers.is_empty() {
            return Vec::new();
        }
        let mut out: Vec<libc::pid_t> = process::process_table()
            .into_iter()
            .filter(|p| !p.is_zombie())
            .map(|p| p.pid)
            .filter(|&pid| matchers.iter().any(|m| process::matches_executable(pid, m)))
            .collect();
        out.sort_unstable();
        out
    }

    fn live_processes_cgroup_or_session(
        &self,
        cgroup: Option<&str>,
        sid: libc::pid_t,
    ) -> (Vec<libc::pid_t>, &'static str) {
        if let (Some(cg), Some(name)) = (&self.cgroup, cgroup) {
            let procs = cg.procs(name);
            if !procs.is_empty() {
                return (procs, "cgroup");
            }
            // The cgroup claims to be empty. Cross-check with the session: if
            // they disagree, the cgroup is not really tracking this service
            // (foreign hierarchy, partial delegation) and the session answer is
            // the safe one — never declare a service dead on a bad source.
            let session = process::pids_in_session(sid);
            if !session.is_empty() {
                return (session, "session");
            }
            return (Vec::new(), "cgroup");
        }
        (process::pids_in_session(sid), "session")
    }

    /// Refresh liveness for every unit that should have processes alive.
    fn refresh_all_liveness(&mut self) {
        for idx in 0..self.units.len() {
            let unit = &self.units[idx];
            let interesting = unit.state == UnitState::Running
                || unit.state == UnitState::Starting
                || unit.state == UnitState::Stopping
                || unit.settle_deadline.is_some()
                || (unit.state == UnitState::Failed && !unit.live.is_empty());
            if !interesting {
                continue;
            }
            self.refresh_liveness(idx);

            // A unit inside its settle window: either the daemon it started has
            // shown up (it is running, nothing to do) or the exit is real.
            if let Some(deadline) = self.units[idx].settle_deadline {
                if !self.units[idx].live.is_empty() {
                    self.units[idx].daemonised = true;
                    self.units[idx].ready = true;
                    self.units[idx].state = UnitState::Running;
                    self.units[idx].settle_deadline = None;
                    log::ok(format!(
                        "{}: found {} process(es) it started, service is running",
                        self.services[idx].name,
                        self.units[idx].proc_count()
                    ));
                } else if Instant::now() >= deadline {
                    let stopping = self.units[idx].stop_requested || self.shutting_down;
                    self.finish_exit(idx, stopping);
                }
                continue;
            }

            // Nothing left to reap? Then the state has to be settled here:
            // either the service we stopped is now really stopped, or a
            // daemonised service died.
            if self.units[idx].pid.is_none() && self.units[idx].live.is_empty() {
                match self.units[idx].state {
                    UnitState::Running => self.on_unit_tree_gone(idx),
                    UnitState::Stopping => {
                        self.units[idx].state = UnitState::Inactive;
                        self.units[idx].daemonised = false;
                        self.units[idx].stop_requested = false;
                        if std::mem::take(&mut self.units[idx].force_restart) {
                            // `initctl restart`: the tree is gone, start it again.
                            log::info(format!("{}: restarting", self.services[idx].name));
                            self.start_unit(idx);
                        } else {
                            log::ok(format!("{}: stopped", self.services[idx].name));
                        }
                    }
                    _ => {}
                }
            }
        }
    }

    /// The whole process tree of a unit vanished without the direct child
    /// having told us anything (the usual case for daemonised services).
    fn on_unit_tree_gone(&mut self, idx: usize) {
        let name = self.services[idx].name.clone();
        self.units[idx].daemonised = false;
        if self.shutting_down || self.units[idx].stop_requested {
            self.units[idx].state = UnitState::Inactive;
            self.units[idx].stop_requested = false;
            return;
        }
        // The script had already returned successfully, so anything still
        // running was the actual service; its disappearance is a failure even
        // though we never saw an exit code for it.
        log::err(format!("{name}: its processes are gone, the service died"));
        self.units[idx].state = UnitState::Failed;
        let synthetic = ExitStatus {
            code: None,
            signal: None,
        };
        self.units[idx].last_exit = Some(synthetic);
        self.schedule_restart(idx, true);
    }

    /// Read pending notifications (`READY=1`, `STATUS=...`).
    fn poll_notify(&mut self) {
        if self.notify.is_empty() {
            return;
        }
        let mut buf = [0u8; 1024];
        for (idx, sock) in self.notify.iter() {
            loop {
                match sock.recv(&mut buf) {
                    Ok(n) => {
                        let msg = String::from_utf8_lossy(&buf[..n]);
                        if msg.split_whitespace().any(|f| f == "READY=1") && !self.units[*idx].ready
                        {
                            {
                                self.units[*idx].ready = true;
                                if self.units[*idx].state == UnitState::Starting {
                                    self.units[*idx].state = UnitState::Running;
                                }
                                log::ok(format!("{}: ready", self.services[*idx].name));
                            }
                        }
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                    Err(_) => break,
                }
            }
        }
    }

    /// Reap children (both SIGCHLD-driven and by 200ms polling).
    fn poll_children(&mut self) {
        for (pid, status) in process::reap_any() {
            match self.pid_index.remove(&pid) {
                Some(idx) => self.on_unit_exit(idx, status),
                None => {
                    // An orphan we inherited as PID 1: just log at verbose level.
                    if self.opts.verbose {
                        log::info(format!("reaped orphan pid {pid} ({})", status.describe()));
                    }
                }
            }
        }
    }

    /// Bookkeeping when the directly forked process exits.
    ///
    /// The interesting case is a *daemonising* script: it exits immediately
    /// while the service it started keeps running. Treating that as "the
    /// service stopped" is what made `initctl status` useless, and restarting it
    /// is what made `TUX-Restart: always` flap until it gave up.
    fn on_unit_exit(&mut self, idx: usize, status: ExitStatus) {
        let name = self.services[idx].name.clone();
        self.units[idx].pid = None;
        self.units[idx].last_exit = Some(status);
        self.refresh_liveness(idx);

        let survivors = self.units[idx].proc_count();
        let stopping = self.units[idx].stop_requested || self.shutting_down;

        // A unit that says it cannot daemonise is finished when its child
        // exits; leftovers (pam session daemons, for instance) are killed
        // instead of being mistaken for the service.
        if survivors > 0 && !stopping && !self.services[idx].daemonise {
            log::info(format!(
                "{name}: exiting, cleaning up {survivors} leftover process(es)"
            ));
            self.signal_unit(idx, libc::SIGTERM);
        }

        if survivors > 0 && !stopping && self.services[idx].daemonise {
            self.units[idx].daemonised = true;
            self.units[idx].ready = true;
            self.units[idx].state = UnitState::Running;
            log::ok(format!(
                "{name}: script exited ({}), {} process(es) still running",
                status.describe(),
                survivors
            ));
            return;
        }

        // Nothing in the session or cgroup. If the unit names the daemon it
        // starts, that daemon may have called setsid() and be invisible to both
        // — give it a moment before declaring the service dead.
        if survivors == 0
            && !stopping
            && !self.services[idx].exec_match.is_empty()
            && self.units[idx].settle_deadline.is_none()
        {
            self.units[idx].state = UnitState::Starting;
            self.units[idx].ready = true;
            self.units[idx].settle_deadline = Some(Instant::now() + SETTLE_WINDOW);
            log::info(format!(
                "{name}: script exited ({}), checking for the daemon it started",
                status.describe()
            ));
            return;
        }

        self.finish_exit(idx, stopping);
    }

    /// The exit is final: settle the state and apply the restart policy.
    fn finish_exit(&mut self, idx: usize, stopping: bool) {
        let name = self.services[idx].name.clone();
        let status = self.units[idx].last_exit.unwrap_or(ExitStatus {
            code: None,
            signal: None,
        });
        let failed = status.failed() && !stopping;
        self.units[idx].daemonised = false;
        self.units[idx].ready = true;
        self.units[idx].settle_deadline = None;
        self.units[idx].state = if stopping {
            UnitState::Inactive
        } else if failed {
            UnitState::Failed
        } else {
            UnitState::Exited
        };
        if stopping {
            self.units[idx].stop_requested = false;
        }

        if failed {
            log::err(format!("{name} exited ({})", status.describe()));
        } else if self.opts.verbose {
            log::info(format!("{name} exited ({})", status.describe()));
        }
        if stopping || self.shutting_down {
            return;
        }

        let want_restart = self.units[idx].force_restart
            || match self.services[idx].restart {
                Restart::Always => true,
                Restart::OnFailure => failed,
                Restart::Never => false,
            };
        self.units[idx].force_restart = false;
        if want_restart {
            self.schedule_restart(idx, failed);
        }
    }

    /// Apply the anti-flapping budget and either restart now or later.
    fn schedule_restart(&mut self, idx: usize, failed: bool) {
        let name = self.services[idx].name.clone();
        let window = self.services[idx].restart_window;
        let max = self.services[idx].max_restarts;
        let now = Instant::now();
        if now.duration_since(self.units[idx].window_start) > window {
            self.units[idx].restarts = 0;
            self.units[idx].window_start = now;
        }
        if self.units[idx].restarts >= max {
            log::err(format!(
                "{name}: restarting too often ({} times in {}), giving up",
                self.units[idx].restarts,
                fmt_duration(window)
            ));
            self.units[idx].state = UnitState::GaveUp;
            return;
        }
        self.units[idx].restarts += 1;
        let delay = self.services[idx].restart_delay;
        let _ = failed;
        if delay.is_zero() {
            log::info(format!("{name}: restarting"));
            self.start_unit(idx);
        } else {
            log::info(format!("{name}: restarting in {}", fmt_duration(delay)));
            self.units[idx].restart_at = Some(now + delay);
        }
    }

    /// Start units whose restart delay has elapsed.
    fn handle_due_restarts(&mut self) {
        let now = Instant::now();
        let due: Vec<usize> = (0..self.units.len())
            .filter(|&i| matches!(self.units[i].restart_at, Some(t) if t <= now))
            .collect();
        for idx in due {
            self.units[idx].restart_at = None;
            self.start_unit(idx);
        }
    }

    /// Non-blocking consumption of signal events outside the main loop.
    fn drain_signal_events(&mut self) {
        while let Ok(event) = self.events.try_recv() {
            match event {
                Event::Signal(SignalEvent::Child) => self.poll_children(),
                Event::Signal(SignalEvent::PowerOff) => self.request_action(Action::PowerOff),
                Event::Signal(SignalEvent::Reboot) => self.request_action(Action::Reboot),
                Event::Signal(SignalEvent::Reload) => self.reload(),
                Event::Control(cmd, reply) => {
                    if let Some(action) = self.handle_control(cmd, &reply) {
                        self.request_action(action);
                    }
                }
            }
        }
    }

    fn request_action(&mut self, action: Action) {
        if self.pending_action.is_none() {
            self.pending_action = Some(action);
        }
    }

    /// Main supervision loop. Returns the action requested by the shutdown.
    pub fn run(&mut self) -> Action {
        log::info(format!("Supervising {} service(s)", self.services.len()));
        loop {
            if let Some(action) = self.pending_action {
                return action;
            }
            let received = self.events.recv_timeout(Duration::from_millis(200));
            match received {
                Ok(Event::Signal(event)) => match event {
                    SignalEvent::Child => self.poll_children(),
                    SignalEvent::PowerOff => self.request_action(Action::PowerOff),
                    SignalEvent::Reboot => self.request_action(Action::Reboot),
                    SignalEvent::Reload => self.reload(),
                },
                Ok(Event::Control(cmd, reply)) => {
                    if let Some(action) = self.handle_control(cmd, &reply) {
                        self.request_action(action);
                    }
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                    // Belt and braces: SIGCHLD may be coalesced or lost if a
                    // child is reparented, so poll the process table anyway.
                    self.poll_children();
                }
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                    log::warn("event channel closed, shutting down");
                    return Action::PowerOff;
                }
            }
            self.handle_due_restarts();
            self.poll_notify();
            // Process trees change without any signal reaching us (a daemon
            // forking, a daemonised service dying), so refresh on a slow tick.
            if self.last_liveness.elapsed() >= Duration::from_secs(1) {
                self.last_liveness = Instant::now();
                self.refresh_all_liveness();
            }
        }
    }

    /// Rescan the services directory and start anything new (SIGHUP / `reload`).
    fn reload(&mut self) {
        log::info("reload requested: rescanning the services directory");
        let fresh = config::discover(self.paths());
        for warning in &fresh.warnings {
            log::warn(warning);
        }
        let mut added = Vec::new();
        for svc in fresh.services {
            // Existing units are re-read too: editing a directive (restart
            // policy, TUX-Exec, TUX-Daemonise, ...) then `initctl reload` should
            // take effect without a reboot. Runtime state is preserved.
            if let Some(pos) = self
                .services
                .iter()
                .position(|existing| existing.name == svc.name)
            {
                if self.services[pos] != svc {
                    log::info(format!("{}: definition changed, reloaded", svc.name));
                    self.services[pos] = svc;
                }
                continue;
            }
            log::info(format!("new service: {}", svc.name));
            self.units.push(Unit::new());
            self.services.push(svc);
            added.push(self.services.len() - 1);
        }
        if added.is_empty() {
            log::info("reload: nothing new to start");
            return;
        }
        self.start_batch(&added);
    }

    /// Handle one control command; `Some(action)` requests a shutdown.
    fn handle_control(&mut self, cmd: Command, reply: &Sender<Response>) -> Option<Action> {
        let respond = |r: Response| {
            let _ = reply.send(r);
        };
        match cmd {
            Command::Ping => respond(Response::ok_line("pong")),
            Command::Version => respond(Response::ok_line(format!(
                "sysXinit {} (rust), pid {}, up {}",
                sysxinit_core::VERSION,
                unsafe { libc::getpid() },
                fmt_duration(self.started_at.elapsed())
            ))),
            Command::List => {
                let body = self
                    .services
                    .iter()
                    .enumerate()
                    .map(|(i, s)| format!("{}\t{}", s.name, self.units[i].state.as_str()))
                    .collect();
                respond(Response::ok(body));
            }
            Command::Status(service) => match service {
                Some(name) => match self.find_unit(&name) {
                    Some(idx) => respond(Response::ok_line(self.status_line(idx))),
                    None => respond(Response::err(format!("unknown service {name:?}"))),
                },
                None => {
                    let body = (0..self.services.len())
                        .map(|i| self.status_line(i))
                        .collect();
                    respond(Response::ok(body));
                }
            },
            Command::Start(name) => match self.find_unit(&name) {
                None => respond(Response::err(format!("unknown service {name:?}"))),
                Some(idx) => {
                    self.refresh_liveness(idx);
                    if self.units[idx].is_active() || self.units[idx].proc_count() > 0 {
                        respond(Response::ok_line(format!(
                            "{name} is already running (pid {})",
                            self.units[idx].display_pid().unwrap_or(0)
                        )));
                    } else {
                        // An explicit `initctl start` is an operator decision: the
                        // previous give-up must not cost it a restart budget.
                        self.units[idx].state = UnitState::Inactive;
                        self.units[idx].restarts = 0;
                        self.units[idx].window_start = Instant::now();
                        match self.start_unit(idx) {
                            Some(pid) => {
                                respond(Response::ok_line(format!("started {name} (pid {pid})")))
                            }
                            None => respond(Response::err(format!("failed to start {name}"))),
                        }
                    }
                }
            },
            Command::Stop(name) => match self.find_unit(&name) {
                None => respond(Response::err(format!("unknown service {name:?}"))),
                Some(idx) => {
                    self.refresh_liveness(idx);
                    if !self.units[idx].is_active() && self.units[idx].proc_count() == 0 {
                        respond(Response::ok_line(format!("{name} is not running")));
                        return None;
                    }
                    let pid = self.units[idx].display_pid().unwrap_or(0);
                    self.units[idx].state = UnitState::Stopping;
                    self.units[idx].stop_requested = true;
                    let n = self.signal_unit(idx, libc::SIGTERM);
                    respond(Response::ok_line(format!(
                        "stopping {name} (pid {pid}, {n} process(es))"
                    )));
                }
            },
            Command::Restart(name) => match self.find_unit(&name) {
                None => respond(Response::err(format!("unknown service {name:?}"))),
                Some(idx) => {
                    self.units[idx].force_restart = true;
                    self.refresh_liveness(idx);
                    if let Some(pid) = self.units[idx].display_pid() {
                        self.units[idx].state = UnitState::Stopping;
                        self.signal_unit(idx, libc::SIGTERM);
                        respond(Response::ok_line(format!("restarting {name} (pid {pid})")));
                    } else {
                        match self.start_unit(idx) {
                            Some(pid) => {
                                respond(Response::ok_line(format!("started {name} (pid {pid})")))
                            }
                            None => respond(Response::err(format!("failed to start {name}"))),
                        }
                    }
                }
            },
            Command::Logs { service, lines } => match self.find_unit(&service) {
                None => respond(Response::err(format!("unknown service {service:?}"))),
                Some(idx) => {
                    let name = self.services[idx].name.clone();
                    let file = self.paths().log_file(&name);
                    match tail_file(&file, lines) {
                        Ok(body) => respond(Response::ok(body)),
                        Err(e) => respond(Response::err(format!(
                            "cannot read {}: {e}",
                            file.display()
                        ))),
                    }
                }
            },
            Command::Reload => {
                self.reload();
                respond(Response::ok_line("reloaded"));
            }
            Command::PowerOff => {
                respond(Response::ok_line("powering off"));
                return Some(Action::PowerOff);
            }
            Command::Reboot => {
                respond(Response::ok_line("rebooting"));
                return Some(Action::Reboot);
            }
            Command::Halt => {
                respond(Response::ok_line("halting"));
                return Some(Action::Halt);
            }
        }
        None
    }

    fn find_unit(&self, reference: &str) -> Option<usize> {
        self.services
            .iter()
            .position(|s| s.matches_reference(reference))
    }

    /// One `status` line, tab separated so the tools can format it themselves:
    ///
    /// `name <TAB> state <TAB> pid <TAB> procs=N <TAB> daemonised=yes|no <TAB> ...`
    fn status_line(&self, idx: usize) -> String {
        let svc = &self.services[idx];
        let unit = &self.units[idx];
        let pid = unit
            .display_pid()
            .map(|p| p.to_string())
            .unwrap_or_else(|| "-".into());
        let procs = unit
            .proc_count()
            .max(if unit.pid.is_some() { 1 } else { 0 });
        let mut line = format!(
            "{}\t{}\t{}\tprocs={}\tdaemonised={}",
            svc.name,
            unit.state.as_str(),
            pid,
            procs,
            if unit.daemonised { "yes" } else { "no" }
        );
        line.push_str(&format!("\ttracked-by={}", self.tracking_source(idx)));
        if unit.restarts > 0 {
            line.push_str(&format!("\trestarts={}", unit.restarts));
        }
        if let Some(at) = unit.started_at {
            if unit.is_active() || unit.daemonised {
                line.push_str(&format!("\tuptime={}", fmt_duration(at.elapsed())));
            }
        }
        if let Some(exit) = unit.last_exit {
            line.push_str(&format!("\tlast-exit={}", exit.describe()));
        }
        line
    }

    /// Which mechanism is attributing processes to this unit.
    fn tracking_source(&self, idx: usize) -> &'static str {
        self.units[idx].tracked_by
    }

    /// Send a signal to *everything* that belongs to a unit.
    ///
    /// Signalling only the forked pid is why `initctl stop 00-udev` used to
    /// leave `systemd-udevd` running: the script that owned the pid had long
    /// since exited.
    fn signal_unit(&mut self, idx: usize, sig: libc::c_int) -> usize {
        let mut targets: Vec<libc::pid_t> = Vec::new();
        if let (Some(cg), Some(name)) = (&self.cgroup, self.units[idx].cgroup.as_deref()) {
            if sig == libc::SIGKILL {
                cg.kill(name);
            }
            targets.extend(cg.procs(name));
        }
        targets.extend(process::pids_in_session(self.units[idx].sid));
        targets.extend(self.matching_exec_pids(idx));
        if let Some(pid) = self.units[idx].pid {
            targets.push(pid);
        }
        targets.retain(|&p| p > 0 && p != unsafe { libc::getpid() });
        targets.sort_unstable();
        targets.dedup();
        for pid in &targets {
            let _ = process::kill_signal(*pid, sig);
        }
        targets.len()
    }

    /// Tear everything down and return the process exit code.
    ///
    /// Mirrors the C++ `RunShutdownSequence()`, in the same order: stop hooks,
    /// `SIGTERM` in reverse start order, grace period, `SIGKILL`, then the
    /// power action.
    pub fn shutdown(&mut self, action: Action) -> i32 {
        self.shutting_down = true;
        log::info(format!("Shutdown: {} requested", action.as_str()));
        let began = Instant::now();

        // 1. stop hooks
        if self.opts.run_stop_hooks {
            let paths = self.opts.paths.clone();
            let (mut hooks, reverse) = shutdown::stop_hook_commands(&paths);
            if reverse {
                hooks.reverse();
            }
            if !hooks.is_empty() {
                log::info(format!("Running {} stop hook(s)", hooks.len()));
                let timeout = self.opts.hook_timeout;
                let ran = shutdown::run_hooks(&hooks, timeout, |argv| self.spawn_hook(argv));
                log::info(format!("{ran} stop hook(s) finished"));
            }
        }

        // 2. SIGTERM every active service, newest first.
        // 2. SIGTERM the *whole tree* of every live service, newest first.
        //    Daemonised children are included, otherwise udevd & friends would
        //    survive the shutdown.
        self.refresh_all_liveness();
        let mut victims: Vec<usize> = (0..self.units.len())
            .filter(|&i| self.units[i].pid.is_some() || self.units[i].proc_count() > 0)
            .collect();
        victims.sort_by_key(|&i| std::cmp::Reverse(self.units[i].started_at));
        for &idx in &victims {
            self.units[idx].state = UnitState::Stopping;
            self.units[idx].stop_requested = true;
            let pid = self.units[idx].display_pid().unwrap_or(0);
            let n = self.signal_unit(idx, libc::SIGTERM);
            log::info(format!(
                "Stopping {} (pid {pid}, {n} process(es))",
                self.services[idx].name
            ));
        }

        // 3. Grace period.
        let deadline = Instant::now() + self.opts.stop_timeout;
        loop {
            self.poll_children();
            self.refresh_all_liveness();
            if Instant::now() >= deadline
                || !self
                    .units
                    .iter()
                    .any(|u| u.pid.is_some() || u.proc_count() > 0)
            {
                break;
            }
            thread::sleep(Duration::from_millis(50));
        }

        // 4. Anything still alive gets SIGKILL — the whole cgroup at once where
        //    cgroups are available.
        let survivors: Vec<usize> = (0..self.units.len())
            .filter(|&i| self.units[i].pid.is_some() || self.units[i].proc_count() > 0)
            .collect();
        for &idx in &survivors {
            log::warn(format!(
                "{} did not stop in {}, killing it",
                self.services[idx].name,
                fmt_duration(self.opts.stop_timeout)
            ));
            self.signal_unit(idx, libc::SIGKILL);
        }
        for &idx in &survivors {
            if let Some(pid) = self.units[idx].pid {
                let _ = process::wait_blocking(pid);
            }
            self.units[idx].pid = None;
            self.units[idx].live.clear();
            self.units[idx].state = UnitState::Inactive;
            if let Some(cg) = &self.cgroup {
                if let Some(name) = &self.units[idx].cgroup {
                    cg.remove(name);
                }
            }
        }
        self.pid_index.clear();
        // Reap whatever else PID 1 inherited.
        self.poll_children();

        log::ok(format!(
            "Shutdown completed in {}",
            fmt_duration(began.elapsed())
        ));
        log::sync_disks();
        shutdown::perform_action(&self.opts, action)
    }

    /// Spawn a service script with explicit arguments (used for `stop` hooks).
    ///
    /// The hook gets the same `TUX_*` environment as the running service, so a
    /// script's `stop` branch can use `$TUX_LOG_FILE` etc. exactly like its
    /// `start` path — otherwise a script that logs to `$TUX_LOG_FILE` would
    /// suddenly write somewhere else during shutdown.
    fn spawn_hook(&mut self, args: &[String]) -> Option<libc::pid_t> {
        let (path, extra) = args.split_first()?;
        let path = std::path::PathBuf::from(path);
        let name = path
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| "hook".into());
        let log_file = self.opts.paths.log_file(&name);
        let notify_socket = self.opts.paths.notify_socket(&name);
        let env = vec![
            ("TUX_SERVICE_NAME".to_string(), name.clone()),
            ("TUX_LOG_FILE".to_string(), log_file.display().to_string()),
            (
                "TUX_NOTIFY_SOCKET".to_string(),
                notify_socket.display().to_string(),
            ),
        ];
        let spec = ChildSpec {
            program: path.clone(),
            args: extra.to_vec(),
            env,
            log_path: log_file,
            setsid: true,
            stdin_null: true,
            cgroup_fd: None,
        };
        match process::spawn(&spec) {
            Ok(pid) => Some(pid),
            Err(e) => {
                log::err(format!("cannot run {}: {e}", path.display()));
                None
            }
        }
    }
}

/// Render the startup plan without starting anything (`--dry-run`).
pub fn dry_run_report(discovery: &Discovery, plan: &Plan, mode: StartMode) -> String {
    let mut out = String::new();
    let where_from = if discovery.used_legacy_list {
        "legacy startup.conf"
    } else {
        "services directory"
    };
    out.push_str(&format!(
        "sysXinit {} — dry run (from the {where_from})\n",
        sysxinit_core::VERSION
    ));
    out.push_str(&format!(
        "mode={} services={} batches={} max-parallel={}\n\n",
        mode.as_str(),
        discovery.services.len(),
        plan.batches.len(),
        plan.max_width()
    ));

    for (n, batch) in plan.batches.iter().enumerate() {
        let suffix = if batch.len() == 1 {
            "service"
        } else {
            "services, in parallel"
        };
        out.push_str(&format!("batch {:<2} ({} {suffix})\n", n + 1, batch.len()));
        for &idx in batch {
            let svc = &discovery.services[idx];
            out.push_str(&format!(
                "    {:<20} exec={:<28} type={:<8} restart={}\n",
                svc.name,
                svc.path.display(),
                svc.kind.as_str(),
                svc.restart.as_str()
            ));
            let mut notes = Vec::new();
            if !svc.requires.is_empty() {
                notes.push(format!("requires: {}", svc.requires.join(", ")));
            }
            if !svc.after.is_empty() {
                notes.push(format!("after: {}", svc.after.join(", ")));
            }
            if !svc.before.is_empty() {
                notes.push(format!("before: {}", svc.before.join(", ")));
            }
            if !svc.args.is_empty() {
                notes.push(format!("args: {}", svc.args.join(" ")));
            }
            if !svc.environment.is_empty() {
                let env: Vec<String> = svc
                    .environment
                    .iter()
                    .map(|(k, v)| format!("{k}={v}"))
                    .collect();
                notes.push(format!("env: {}", env.join(" ")));
            }
            if !notes.is_empty() {
                out.push_str(&format!("        {}\n", notes.join("  |  ")));
            }
        }
    }
    if plan.max_width() == 1 && discovery.services.len() > 1 {
        out.push_str(
            "\nhint: every unit sits in its own numeric stage, so this is effectively serial\n      \
             order (without the old one-second sleeps). Use --parallel to start them\n      \
             all at once, or give parallel units the same prefix.\n",
        );
    }
    for warning in discovery.warnings.iter().chain(plan.warnings.iter()) {
        out.push_str(&format!("warning: {warning}\n"));
    }
    for svc in &discovery.services {
        for warning in &svc.warnings {
            out.push_str(&format!("warning: {}: {warning}\n", svc.name));
        }
    }
    out
}

/// Wire up signals + control socket and return the ready-to-run supervisor.
pub fn bootstrap(opts: Options, watcher: SignalWatcher) -> io::Result<Supervisor> {
    let (tx, rx) = channel::<Event>();

    // Bridge the sigwait thread into the unified event channel. The watcher is
    // owned by this thread; when it ends, the channel closes and the
    // supervisor exits its loop.
    //
    // NB: the loop must not end on a poll timeout — `recv_timeout` returns
    // `None` both for "nothing happened" and for "the watcher is gone", and
    // stopping on the former would shut the init down 500ms after boot.
    let signal_tx = tx.clone();
    thread::Builder::new()
        .name("signals".into())
        .spawn(move || loop {
            match watcher.recv_timeout(Duration::from_millis(500)) {
                Some(event) => {
                    if signal_tx.send(Event::Signal(event)).is_err() {
                        break;
                    }
                }
                // Timeout: keep waiting. The watcher thread only stops when this
                // thread exits, at which point `send` fails and we break.
                None => continue,
            }
        })?;

    // Control socket server.
    if opts.control_socket {
        match control::bind_server(&opts.paths.control_socket()) {
            Ok(listener) => {
                let control_tx = tx;
                thread::Builder::new()
                    .name("control".into())
                    .spawn(move || control_loop(listener, control_tx))?;
            }
            Err(e) => log::warn(format!(
                "cannot listen on {}: {e} (initctl will fall back to /proc)",
                opts.paths.control_socket().display()
            )),
        }
    }

    Ok(Supervisor::new(opts, rx))
}

/// Accept control connections and forward commands to the supervisor.
///
/// One client at a time: commands are tiny and `initctl` is interactive, so a
/// queue would only add failure modes.
fn control_loop(listener: std::os::unix::net::UnixListener, tx: Sender<Event>) {
    for stream in listener.incoming() {
        let Ok(mut stream) = stream else { continue };
        let Ok(request) = control::read_request(&mut stream) else {
            continue;
        };
        if request.is_empty() {
            continue;
        }
        let Some(command) = Command::parse(&request) else {
            let _ = control::write_response(
                &mut stream,
                &Response::err(format!("unknown command {request:?}")),
            );
            continue;
        };
        let (reply_tx, reply_rx) = channel();
        if tx.send(Event::Control(command, reply_tx)).is_err() {
            let _ = control::write_response(&mut stream, &Response::err("init is shutting down"));
            continue;
        }
        match reply_rx.recv_timeout(Duration::from_secs(30)) {
            Ok(response) => {
                let _ = control::write_response(&mut stream, &response);
            }
            Err(_) => {
                let _ = control::write_response(&mut stream, &Response::err("init did not reply"));
            }
        }
    }
}
