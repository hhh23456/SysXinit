//! Startup planning: turns a service list into a list of parallel batches.
//!
//! The C++ init started services strictly one at a time and slept one second
//! after each fork, so a nine-service `/etc/rc.d` cost at least nine seconds
//! of boot time. Here the same ordering guarantees are expressed as a DAG and
//! scheduled "as soon as possible":
//!
//! * every service is a node;
//! * `TUX-Requires:` / `TUX-After:` add an edge *dep -> service*;
//! * `TUX-Before:` adds an edge *service -> other*;
//! * in [`StartMode::Staged`] the numeric filename prefix (`10-foo`) adds a
//!   barrier edge from every unit of stage *n* to every unit of stage *n+1*,
//!   which reproduces the classic SysV "same number == parallelisable" rule.
//!
//! Every node gets `level = 1 + max(level of predecessors)`; nodes with the
//! same level form one batch and are started concurrently. Dependencies inside
//! a batch are therefore impossible by construction, and a cycle can never
//! deadlock the boot: cycles are detected, reported, and broken.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};

use crate::config::Service;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum StartMode {
    /// Legacy behaviour: one service at a time, in discovery order.
    Serial,
    /// Default: parallel within a numeric-prefix stage, stages run in order.
    #[default]
    Staged,
    /// Everything at once, only explicit dependencies are honoured.
    Parallel,
}

impl StartMode {
    pub fn as_str(self) -> &'static str {
        match self {
            StartMode::Serial => "serial",
            StartMode::Staged => "staged",
            StartMode::Parallel => "parallel",
        }
    }
}

/// A schedule: each inner vector is started concurrently, batches run in order.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Plan {
    pub batches: Vec<Vec<usize>>,
    /// Human readable notes about broken dependencies / cycles.
    pub warnings: Vec<String>,
}

impl Plan {
    pub fn total(&self) -> usize {
        self.batches.iter().map(|b| b.len()).sum()
    }

    /// Largest number of units started at the same time.
    pub fn max_width(&self) -> usize {
        self.batches.iter().map(|b| b.len()).max().unwrap_or(0)
    }

    pub fn is_serial(&self) -> bool {
        self.batches.iter().all(|b| b.len() <= 1)
    }
}

/// Build the startup plan.
pub fn plan(services: &[Service], mode: StartMode) -> Plan {
    let n = services.len();
    let mut warnings = Vec::new();
    if n == 0 {
        return Plan::default();
    }

    if mode == StartMode::Serial {
        return Plan {
            batches: (0..n).map(|i| vec![i]).collect(),
            warnings,
        };
    }

    // --- name lookup (full name and alias both resolve) ---------------------
    let mut by_name: HashMap<&str, usize> = HashMap::new();
    for (i, s) in services.iter().enumerate() {
        by_name.entry(s.name.as_str()).or_insert(i);
        by_name.entry(s.alias.as_str()).or_insert(i);
    }

    let resolve = |reference: &str| -> Option<usize> {
        if let Some(&i) = by_name.get(reference) {
            return Some(i);
        }
        let alias = crate::util::unit_alias(reference);
        by_name.get(alias.as_str()).copied()
    };

    // --- edges --------------------------------------------------------------
    let mut succ: Vec<HashSet<usize>> = vec![HashSet::new(); n];
    let mut pred_count = vec![0usize; n];
    let add_edge =
        |succ: &mut Vec<HashSet<usize>>, preds: &mut Vec<usize>, from: usize, to: usize| {
            if from != to && succ[from].insert(to) {
                preds[to] += 1;
            }
        };

    for (i, svc) in services.iter().enumerate() {
        for dep in svc.after.iter().chain(svc.requires.iter()) {
            match resolve(dep) {
                Some(j) => add_edge(&mut succ, &mut pred_count, j, i),
                None if svc.requires.iter().any(|r| r == dep) => {
                    warnings.push(format!(
                        "{} requires {:?} which is not installed — starting anyway",
                        svc.name, dep
                    ));
                }
                None => {}
            }
        }
        for target in &svc.before {
            if let Some(j) = resolve(target) {
                add_edge(&mut succ, &mut pred_count, i, j);
            }
        }
    }

    // Stage barriers (Staged mode only).
    if mode == StartMode::Staged {
        let mut stages: BTreeMap<i64, Vec<usize>> = BTreeMap::new();
        let mut unstaged: Vec<usize> = Vec::new();
        for (i, s) in services.iter().enumerate() {
            match s.stage {
                Some(st) => stages.entry(st).or_default().push(i),
                None => unstaged.push(i),
            }
        }
        // Unstaged units keep their discovery order and always run last, one
        // after another (the C++ version sorted them after the numbered ones).
        let mut ordered_stages: Vec<Vec<usize>> = stages.into_values().collect();
        ordered_stages.extend(unstaged.iter().map(|i| vec![*i]));
        for pair in ordered_stages.windows(2) {
            for &a in &pair[0] {
                for &b in &pair[1] {
                    if succ[a].contains(&b) {
                        continue;
                    }
                    // An explicit `TUX-After`/`TUX-Before` that already orders
                    // b before a wins over the filename prefix: the number is a
                    // heuristic, the directive is a statement of fact.
                    if reaches(&succ, b, a) {
                        continue;
                    }
                    add_edge(&mut succ, &mut pred_count, a, b);
                }
            }
        }
    }

    // --- ASAP levels via Kahn topological order ----------------------------
    let mut level = vec![0usize; n];
    let mut remaining = pred_count.clone();
    let mut queue: VecDeque<usize> = (0..n).filter(|&i| remaining[i] == 0).collect();
    let mut settled = 0usize;

    // `services` order is the tie-breaker so the schedule is deterministic.
    let mut ready: Vec<usize> = queue.drain(..).collect();
    ready.sort_unstable();
    queue = ready.into_iter().collect();

    while let Some(node) = queue.pop_front() {
        settled += 1;
        let mut newly_ready = Vec::new();
        for &next in &succ[node] {
            level[next] = level[next].max(level[node] + 1);
            remaining[next] -= 1;
            if remaining[next] == 0 {
                newly_ready.push(next);
            }
        }
        newly_ready.sort_unstable();
        queue.extend(newly_ready);
    }

    // --- cycles -------------------------------------------------------------
    if settled < n {
        let stuck: Vec<usize> = (0..n).filter(|&i| remaining[i] > 0).collect();
        let names: Vec<&str> = stuck.iter().map(|&i| services[i].name.as_str()).collect();
        warnings.push(format!(
            "dependency loop between {} — breaking it and starting them in file order",
            names.join(", ")
        ));
        // Give every stuck node a level after the highest settled level, in
        // discovery order, so the boot continues deterministically.
        let base = level.iter().copied().max().unwrap_or(0) + 1;
        for (rank, &i) in stuck.iter().enumerate() {
            level[i] = base + rank;
        }
    }

    // --- group into batches -------------------------------------------------
    let max_level = level.iter().copied().max().unwrap_or(0);
    let mut batches: Vec<Vec<usize>> = vec![Vec::new(); max_level + 1];
    for i in 0..n {
        batches[level[i]].push(i);
    }
    for batch in &mut batches {
        batch.sort_unstable();
    }
    batches.retain(|b| !b.is_empty());

    Plan { batches, warnings }
}

/// Is there a directed path `from -> ... -> to`?
fn reaches(succ: &[HashSet<usize>], from: usize, to: usize) -> bool {
    if from == to {
        return true;
    }
    let mut seen = vec![false; succ.len()];
    let mut stack = vec![from];
    seen[from] = true;
    while let Some(node) = stack.pop() {
        for &next in &succ[node] {
            if next == to {
                return true;
            }
            if !seen[next] {
                seen[next] = true;
                stack.push(next);
            }
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Restart, Service};
    use std::path::PathBuf;

    fn svc(name: &str) -> Service {
        Service::new(name, PathBuf::from(format!("/etc/rc.d/{name}")), 0)
    }

    fn build(names: &[&str]) -> Vec<Service> {
        names
            .iter()
            .enumerate()
            .map(|(i, n)| {
                let mut s = svc(n);
                s.order = i;
                s
            })
            .collect()
    }

    fn batch_names(plan: &Plan, services: &[Service]) -> Vec<Vec<String>> {
        plan.batches
            .iter()
            .map(|b| {
                b.iter()
                    .map(|&i| services[i].alias.clone())
                    .collect::<Vec<_>>()
            })
            .collect()
    }

    #[test]
    fn serial_mode_is_one_per_batch() {
        let services = build(&["00-udev", "10-net", "20-shell"]);
        let p = plan(&services, StartMode::Serial);
        assert_eq!(p.batches.len(), 3);
        assert!(p.is_serial());
    }

    #[test]
    fn stages_group_parallel_units() {
        // 10-a and 10-b share a stage -> same batch; 20-c waits.
        let services = build(&["10-a", "20-c", "10-b"]);
        let p = plan(&services, StartMode::Staged);
        assert_eq!(
            batch_names(&p, &services),
            vec![
                vec!["a".to_string(), "b".to_string()],
                vec!["c".to_string()]
            ]
        );
        assert_eq!(p.max_width(), 2);
    }

    #[test]
    fn parallel_mode_puts_everything_in_one_batch() {
        let services = build(&["00-udev", "10-net", "20-shell"]);
        let p = plan(&services, StartMode::Parallel);
        assert_eq!(p.batches.len(), 1);
        assert_eq!(p.max_width(), 3);
    }

    #[test]
    fn explicit_dependencies_override_stage_order() {
        // 05-early must wait for 90-late because of TUX-After.
        let mut services = build(&["05-early", "90-late"]);
        services[0].after.push("90-late".into());
        let p = plan(&services, StartMode::Staged);
        let levels: Vec<usize> = (0..2)
            .map(|i| {
                p.batches
                    .iter()
                    .position(|b| b.contains(&i))
                    .expect("every service scheduled")
            })
            .collect();
        assert!(levels[1] < levels[0], "late must precede early: {levels:?}");
    }

    #[test]
    fn before_edges_work() {
        let mut services = build(&["20-greeter", "30-session"]);
        services[1].before.push("20-greeter".into());
        let p = plan(&services, StartMode::Staged);
        let pos = |name: &str| {
            let idx = services.iter().position(|s| s.alias == name).unwrap();
            p.batches.iter().position(|b| b.contains(&idx)).unwrap()
        };
        assert!(pos("session") < pos("greeter"));
    }

    #[test]
    fn requires_by_alias_and_by_full_name() {
        let services = build(&["08-dbus", "20-net"]);
        let mut s = services[1].clone();
        s.requires.push("dbus".into());
        let services = vec![services[0].clone(), s];
        let p = plan(&services, StartMode::Parallel);
        assert_eq!(p.batches.len(), 2);
        assert_eq!(batch_names(&p, &services)[0], vec!["dbus".to_string()]);
    }

    #[test]
    fn missing_requires_is_reported_but_not_fatal() {
        let mut services = build(&["20-net"]);
        services[0].requires.push("nothing-here".into());
        services[0].restart = Restart::Never;
        let p = plan(&services, StartMode::Staged);
        assert_eq!(p.total(), 1);
        assert_eq!(p.warnings.len(), 1);
        assert!(p.warnings[0].contains("not installed"));
    }

    #[test]
    fn cycles_are_broken_not_deadlocked() {
        let mut services = build(&["a", "b"]);
        services[0].after.push("b".into());
        services[1].after.push("a".into());
        let p = plan(&services, StartMode::Staged);
        assert_eq!(p.total(), 2);
        assert!(p.warnings.iter().any(|w| w.contains("dependency loop")));
    }

    #[test]
    fn unstaged_units_run_last_in_order() {
        let services = build(&["zzz-shell", "10-net"]);
        let p = plan(&services, StartMode::Staged);
        assert_eq!(
            batch_names(&p, &services),
            vec![vec!["net".to_string()], vec!["zzz-shell".to_string()]]
        );
    }
}
