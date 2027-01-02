//! Unix process scopes that graceful shutdown signals and drains as one unit.

use std::{collections::HashMap, io};

use tracing::debug;

use super::ProcessScope;

#[derive(Debug, Clone, Copy)]
pub(in crate::child) struct TargetIdentity {
    pub(in crate::child) process_group_id: libc::pid_t,
    pub(in crate::child) session_id: libc::pid_t,
}

fn target_identity(target_pid: libc::pid_t) -> io::Result<TargetIdentity> {
    let process_group_id = unsafe { libc::getpgid(target_pid) };
    if process_group_id == -1 {
        return Err(io::Error::last_os_error());
    }

    let session_id = unsafe { libc::getsid(target_pid) };
    if session_id == -1 {
        return Err(io::Error::last_os_error());
    }

    Ok(TargetIdentity {
        process_group_id,
        session_id,
    })
}

pub(in crate::child) fn capture_target_identity(pid: Option<u32>) -> Option<TargetIdentity> {
    pid.and_then(|pid| match target_identity(pid as libc::pid_t) {
        Ok(identity) => Some(identity),
        Err(err) => {
            debug!("failed to capture target identity for process {pid}: {err}");
            None
        }
    })
}

#[cfg(target_os = "linux")]
fn is_zombie(pid: libc::pid_t) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|stat| {
        stat.rsplit_once(')')
            .and_then(|(_, rest)| rest.split_whitespace().next())
            .is_some_and(|state| matches!(state, "Z" | "X" | "x"))
    })
}

pub(crate) fn has_live_member_in_process_group(pgid: libc::pid_t) -> bool {
    let result = unsafe { libc::kill(-pgid, 0) };
    let exists = result == 0 || io::Error::last_os_error().raw_os_error() == Some(libc::EPERM);
    if !exists {
        return false;
    }

    // In containers whose PID 1 does not promptly reap orphaned descendants,
    // `kill(-pgid, 0)` still succeeds while only zombies remain in the group.
    let Some(processes) = process_table() else {
        return true;
    };
    processes
        .iter()
        .any(|process| process.pgid == pgid && !process.zombie)
}

struct ProcessInfo {
    pid: libc::pid_t,
    ppid: libc::pid_t,
    pgid: libc::pid_t,
    zombie: bool,
}

#[cfg(target_os = "linux")]
fn process_table() -> Option<Vec<ProcessInfo>> {
    let entries = std::fs::read_dir("/proc").ok()?;
    let mut processes = Vec::new();
    for entry in entries.flatten() {
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        if name.is_empty() || !name.bytes().all(|byte| byte.is_ascii_digit()) {
            continue;
        }
        let Ok(pid) = name.parse::<libc::pid_t>() else {
            continue;
        };
        let Ok(stat) = std::fs::read_to_string(entry.path().join("stat")) else {
            continue;
        };
        let Some((_, rest)) = stat.rsplit_once(')') else {
            continue;
        };
        let mut fields = rest.split_whitespace();
        let Some(state) = fields.next() else {
            continue;
        };
        let Some(ppid) = fields.next().and_then(|value| value.parse().ok()) else {
            continue;
        };
        let Some(pgid) = fields.next().and_then(|value| value.parse().ok()) else {
            continue;
        };
        processes.push(ProcessInfo {
            pid,
            ppid,
            pgid,
            zombie: matches!(state, "Z" | "X" | "x"),
        });
    }
    Some(processes)
}

#[cfg(not(target_os = "linux"))]
fn process_table() -> Option<Vec<ProcessInfo>> {
    let ps = ["/bin/ps", "/usr/bin/ps"]
        .into_iter()
        .find(|path| std::path::Path::new(path).is_file())
        .unwrap_or("ps");
    let output = std::process::Command::new(ps)
        .args(["-axo", "pid=,ppid=,pgid=,stat="])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8(output.stdout).ok()?;
    let mut processes = Vec::new();
    for line in text.lines() {
        let mut fields = line.split_whitespace();
        let Some(pid) = fields.next().and_then(|value| value.parse().ok()) else {
            continue;
        };
        let Some(ppid) = fields.next().and_then(|value| value.parse().ok()) else {
            continue;
        };
        let Some(pgid) = fields.next().and_then(|value| value.parse().ok()) else {
            continue;
        };
        let Some(stat) = fields.next() else {
            continue;
        };
        let zombie = matches!(stat.as_bytes().first(), Some(b'Z' | b'X' | b'x'));
        processes.push(ProcessInfo {
            pid,
            ppid,
            pgid,
            zombie,
        });
    }
    Some(processes)
}

pub(in crate::child) fn process_group_matches_identity(
    target_pid: libc::pid_t,
    identity: TargetIdentity,
) -> bool {
    let process_group_id = unsafe { libc::getpgid(target_pid) };
    if process_group_id != -1 {
        if process_group_id != identity.process_group_id {
            return false;
        }

        let session_id = unsafe { libc::getsid(target_pid) };
        if session_id == -1 || session_id != identity.session_id {
            return false;
        }

        #[cfg(target_os = "linux")]
        if is_zombie(target_pid) {
            return has_live_member_in_process_group(identity.process_group_id);
        }

        return true;
    }

    has_live_member_in_process_group(identity.process_group_id)
}

pub(in crate::child) fn signal_process_group(
    process_group_id: libc::pid_t,
    signal: libc::c_int,
) -> bool {
    unsafe { libc::kill(-process_group_id, signal) == 0 }
}

fn descendant_pids(root_pid: libc::pid_t) -> Vec<libc::pid_t> {
    let Some(processes) = process_table() else {
        return Vec::new();
    };
    let mut children: HashMap<libc::pid_t, Vec<libc::pid_t>> = HashMap::new();
    for process in &processes {
        children.entry(process.ppid).or_default().push(process.pid);
    }

    let mut descendants = Vec::new();
    let mut stack = vec![root_pid];
    while let Some(parent_pid) = stack.pop() {
        if let Some(children) = children.get(&parent_pid) {
            for &pid in children {
                stack.push(pid);
                descendants.push(pid);
            }
        }
    }
    descendants
}

pub(crate) fn is_pid_alive(pid: libc::pid_t) -> bool {
    let result = unsafe { libc::kill(pid, 0) };
    let exists = result == 0 || io::Error::last_os_error().raw_os_error() == Some(libc::EPERM);
    if !exists {
        return false;
    }
    #[cfg(target_os = "linux")]
    if is_zombie(pid) {
        return false;
    }
    true
}

/// Per-descendant bookkeeping captured immediately before the initial graceful
/// interrupt.
///
/// We remember which captured descendants the initial interrupt already
/// targeted (directly or through their process group) so the
/// remaining-descendant fallback does not deliver a duplicate signal to them
/// while still draining every captured survivor.
#[derive(Debug, Clone, Copy)]
pub(in crate::child) struct GracefulDescendant {
    pub(in crate::child) pid: libc::pid_t,
    /// The descendant's process group at capture time, when resolvable. `None`
    /// leaves the descendant eligible for the direct fallback.
    pub(in crate::child) process_group_id: Option<libc::pid_t>,
    /// Whether a successful initial signal request targeted this descendant.
    /// This does not imply its signal handler has run.
    pub(in crate::child) initially_signaled: bool,
}

impl GracefulDescendant {
    fn captured(pid: libc::pid_t) -> Self {
        let process_group_id = unsafe { libc::getpgid(pid) };
        Self {
            pid,
            process_group_id: (process_group_id != -1).then_some(process_group_id),
            initially_signaled: false,
        }
    }

    fn mark_initially_signaled(&mut self) {
        self.initially_signaled = true;
    }

    /// Record a direct PID delivery. The flag is only set when the kill
    /// syscall was accepted, so a failed delivery stays eligible for the
    /// fallback.
    pub(in crate::child) fn record_direct_delivery(&mut self, delivered: bool) {
        if delivered {
            self.mark_initially_signaled();
        }
    }
}

fn capture_descendants(root_pid: libc::pid_t) -> Vec<GracefulDescendant> {
    descendant_pids(root_pid)
        .into_iter()
        .map(GracefulDescendant::captured)
        .collect()
}

/// Mark the captured descendants that belong to the process group that just
/// accepted the initial signal.
///
/// This must only run after the group kill syscall succeeds and only against
/// the membership snapshot taken before delivery, so a failed delivery leaves
/// every descendant eligible for the fallback.
pub(in crate::child) fn mark_group_targets(
    descendants: &mut [GracefulDescendant],
    delivered_process_group_id: libc::pid_t,
) {
    for descendant in descendants {
        if descendant.process_group_id == Some(delivered_process_group_id) {
            descendant.mark_initially_signaled();
        }
    }
}

/// Surviving captured descendants that the initial interrupt did not target,
/// and which the fallback should therefore signal directly.
pub(in crate::child) fn descendants_needing_fallback(
    descendants: &[GracefulDescendant],
    mut is_alive: impl FnMut(libc::pid_t) -> bool,
) -> Vec<libc::pid_t> {
    descendants
        .iter()
        .filter(|descendant| !descendant.initially_signaled && is_alive(descendant.pid))
        .map(|descendant| descendant.pid)
        .collect()
}

fn resolve_process_group_id(
    pid: Option<libc::pid_t>,
    identity: Option<TargetIdentity>,
) -> Option<libc::pid_t> {
    identity.map(|identity| identity.process_group_id).or(pid)
}

fn has_running_process_group(pid: Option<libc::pid_t>, identity: Option<TargetIdentity>) -> bool {
    let Some(pid) = pid else {
        return false;
    };

    if let Some(identity) = identity {
        return process_group_matches_identity(pid, identity);
    }

    let Some(process_group_id) = resolve_process_group_id(Some(pid), identity) else {
        return false;
    };
    has_live_member_in_process_group(process_group_id)
}

fn kill_process_group(pid: Option<libc::pid_t>, identity: Option<TargetIdentity>) {
    let Some(process_group_id) = resolve_process_group_id(pid, identity) else {
        return;
    };
    debug!("killing process group {}", process_group_id);
    signal_process_group(process_group_id, libc::SIGKILL);
}

/// Scope for a child spawned in its own process group.
pub(in crate::child) struct ProcessGroupScope {
    pid: Option<libc::pid_t>,
    identity: Option<TargetIdentity>,
}

impl ProcessGroupScope {
    pub(in crate::child) fn new(pid: Option<u32>, identity: Option<TargetIdentity>) -> Self {
        Self {
            pid: pid.map(|pid| pid as libc::pid_t),
            identity,
        }
    }
}

impl ProcessScope for ProcessGroupScope {
    fn interrupt(&mut self) {
        let process_group_id = resolve_process_group_id(self.pid, self.identity);
        let Some(process_group_id) = process_group_id else {
            debug!("missing process group id for graceful interrupt");
            return;
        };

        debug!(
            "sending signal {} to process group -{process_group_id}",
            libc::SIGINT
        );
        if !signal_process_group(process_group_id, libc::SIGINT) {
            debug!(
                "failed to send signal {} to process group -{process_group_id}",
                libc::SIGINT
            );
        }
    }

    fn interrupt_survivors(&mut self) {}

    fn is_drained(&self) -> bool {
        !has_running_process_group(self.pid, self.identity)
    }

    fn kill(&self) {
        kill_process_group(self.pid, self.identity);
    }
}

/// Scope for a pseudoterminal child, whose foreground process group may differ
/// from the child's own process group.
pub(in crate::child) struct PtyProcessScope {
    pid: Option<libc::pid_t>,
    identity: Option<TargetIdentity>,
    pty_controller_fd: Option<libc::c_int>,
    descendants: Vec<GracefulDescendant>,
}

impl PtyProcessScope {
    pub(in crate::child) fn new(
        pid: Option<u32>,
        identity: Option<TargetIdentity>,
        pty_controller_fd: Option<libc::c_int>,
    ) -> Self {
        Self {
            pid: pid.map(|pid| pid as libc::pid_t),
            identity,
            pty_controller_fd,
            descendants: Vec::new(),
        }
    }

    fn process_group_id(&self) -> Option<libc::pid_t> {
        resolve_process_group_id(self.pid, self.identity)
    }

    fn foreground_process_group_id(&self) -> Option<libc::pid_t> {
        self.pty_controller_fd
            .and_then(|fd| match unsafe { libc::tcgetpgrp(fd) } {
                process_group_id if process_group_id > 0 => Some(process_group_id),
                _ => None,
            })
    }

    /// Deliver the initial graceful signal to a resolved process group.
    ///
    /// Descendant membership was snapshotted before this call. Descendants are
    /// marked as already targeted only after the kernel accepts the group
    /// signal; a failed delivery leaves them unmarked so the
    /// remaining-descendant fallback can retry them directly.
    fn signal_initial_process_group(
        &mut self,
        process_group_id: Option<libc::pid_t>,
        signal: libc::c_int,
    ) {
        let Some(process_group_id) = process_group_id else {
            debug!("missing process group id for graceful interrupt");
            return;
        };

        debug!("sending signal {signal} to process group -{process_group_id}");
        if !signal_process_group(process_group_id, signal) {
            debug!("failed to send signal {signal} to process group -{process_group_id}");
            return;
        }

        mark_group_targets(&mut self.descendants, process_group_id);
    }

    fn has_running_descendants(&self) -> bool {
        self.descendants
            .iter()
            .any(|descendant| is_pid_alive(descendant.pid))
    }

    fn kill_remaining_descendants(&self) {
        for descendant in &self.descendants {
            if is_pid_alive(descendant.pid) {
                debug!("killing remaining descendant process {}", descendant.pid);
                let _ = unsafe { libc::kill(descendant.pid, libc::SIGKILL) };
            }
        }
    }
}

impl ProcessScope for PtyProcessScope {
    fn interrupt(&mut self) {
        let Some(pid) = self.pid else {
            debug!("missing pid for graceful interrupt");
            return;
        };
        let child_process_group_id = self.process_group_id();
        let foreground_process_group_id = self.foreground_process_group_id();
        let graceful_process_group_id = foreground_process_group_id.or(child_process_group_id);
        self.descendants = capture_descendants(pid);
        let captured_pids = self
            .descendants
            .iter()
            .map(|descendant| descendant.pid)
            .collect::<Vec<_>>();

        debug!(
            "graceful interrupt target=DirectChild, child pid={pid}, child pgid={:?}, pty \
             foreground pgid={:?}, descendant pids={:?}",
            child_process_group_id, foreground_process_group_id, captured_pids
        );

        if self.descendants.len() > 1 {
            debug!("sending SIGINT to process group because PTY child has nested descendants");
            self.signal_initial_process_group(graceful_process_group_id, libc::SIGINT);
            return;
        }

        if !self.descendants.is_empty() {
            debug!("sending SIGINT to descendant processes {:?}", captured_pids);
            for descendant in &mut self.descendants {
                let delivered = unsafe { libc::kill(descendant.pid, libc::SIGINT) } == 0;
                descendant.record_direct_delivery(delivered);
                if !delivered {
                    debug!("failed to send SIGINT to descendant {}", descendant.pid);
                }
            }
            return;
        }

        if let (Some(foreground_process_group_id), Some(child_process_group_id)) =
            (foreground_process_group_id, child_process_group_id)
            && foreground_process_group_id != child_process_group_id
        {
            debug!("sending SIGINT to foreground process group -{foreground_process_group_id}");
            signal_process_group(foreground_process_group_id, libc::SIGINT);
            return;
        }

        debug!("sending SIGINT to child {pid}");
        if unsafe { libc::kill(pid, libc::SIGINT) } == -1 {
            debug!("failed to send SIGINT to {pid}");
        }
    }

    fn interrupt_survivors(&mut self) {
        let remaining_descendants = descendants_needing_fallback(&self.descendants, is_pid_alive);

        if !remaining_descendants.is_empty() {
            debug!(
                "sending SIGINT to remaining descendant processes {:?}",
                remaining_descendants
            );
            for pid in remaining_descendants {
                let _ = unsafe { libc::kill(pid, libc::SIGINT) };
            }
        }
    }

    fn is_drained(&self) -> bool {
        !self.has_running_descendants() && !has_running_process_group(self.pid, self.identity)
    }

    fn kill(&self) {
        kill_process_group(self.pid, self.identity);
        self.kill_remaining_descendants();
    }
}
