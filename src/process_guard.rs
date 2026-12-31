//! Ending an agent process together with everything it started.
//!
//! When a run is dropped (cancel, `/stop`, timeout, shutdown) the agent gets
//! SIGTERM first, so it can stop its own tool commands. Whatever is still
//! alive after [`GRACE`] gets SIGKILL: the agent's process group plus every
//! descendant seen when the run was dropped. Descendants are found by parent
//! pid, so commands in their own session or process group are reached too.
//! [`wait_for_terminations`] lets callers report a run as ended only once its
//! processes are gone.

use std::collections::{HashMap, HashSet};
use std::process::Output;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use tokio::process::{Child, Command};

/// How long the agent may take to stop its commands after SIGTERM.
#[cfg(not(test))]
pub(crate) const GRACE: Duration = Duration::from_secs(5);
#[cfg(test)]
pub(crate) const GRACE: Duration = Duration::from_millis(300);
const POLL: Duration = Duration::from_millis(100);

static TERMINATING: AtomicUsize = AtomicUsize::new(0);

/// Prepares an agent command: own process group, no SIGKILL-on-drop (the
/// guard handles termination).
pub(crate) fn prepare(cmd: &mut Command) {
    cmd.kill_on_drop(false);
    #[cfg(unix)]
    cmd.process_group(0);
}

/// `cmd.output()` with graceful termination when the future is dropped.
pub(crate) async fn output(mut cmd: Command) -> std::io::Result<Output> {
    cmd.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    wait(cmd.spawn()?).await
}

/// `child.wait_with_output()` with graceful termination when dropped.
pub(crate) async fn wait(child: Child) -> std::io::Result<Output> {
    let mut guard = Guard { pid: child.id() };
    let output = child.wait_with_output().await;
    guard.pid = None;
    output
}

struct Guard {
    pid: Option<u32>,
}

impl Drop for Guard {
    fn drop(&mut self) {
        if let Some(pid) = self.pid.take() {
            terminate(pid);
        }
    }
}

/// Starts terminating `pid` and its descendants in the background.
pub(crate) fn terminate(pid: u32) {
    let mut tree = descendants(pid);
    tree.insert(pid);
    signal(pid, Signal::Term);
    TERMINATING.fetch_add(1, Ordering::SeqCst);
    std::thread::spawn(move || {
        let deadline = Instant::now() + GRACE;
        while Instant::now() < deadline && any_alive(&tree) {
            std::thread::sleep(POLL);
        }
        if any_alive(&tree) {
            tracing::warn!(
                "agent process {pid} did not stop after SIGTERM; killing its process tree"
            );
            signal_group(pid);
            for &child in &tree {
                signal(child, Signal::Kill);
            }
        }
        TERMINATING.fetch_sub(1, Ordering::SeqCst);
    });
}

/// Waits until every started termination finished (at most about [`GRACE`]).
pub(crate) async fn wait_for_terminations() {
    let deadline = tokio::time::Instant::now() + GRACE + Duration::from_secs(2);
    while TERMINATING.load(Ordering::SeqCst) > 0 && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[derive(Clone, Copy)]
enum Signal {
    Term,
    Kill,
}

#[cfg(unix)]
fn signal(pid: u32, signal: Signal) {
    let number = match signal {
        Signal::Term => libc::SIGTERM,
        Signal::Kill => libc::SIGKILL,
    };
    // SAFETY: plain kill(2) on a pid we observed; errors (already gone) are fine.
    unsafe {
        libc::kill(pid as libc::pid_t, number);
    }
}

#[cfg(unix)]
fn signal_group(pid: u32) {
    // The agent was started as its own process-group leader.
    // SAFETY: kill(2) on the negative group id.
    unsafe {
        libc::kill(-(pid as libc::pid_t), libc::SIGKILL);
    }
}

#[cfg(not(unix))]
fn signal(_pid: u32, _signal: Signal) {}

#[cfg(not(unix))]
fn signal_group(_pid: u32) {}

/// pid -> (ppid, is_zombie) for all processes, from `ps`.
fn process_table() -> HashMap<u32, (u32, bool)> {
    let Ok(output) = std::process::Command::new("ps")
        .args(["-A", "-o", "pid=,ppid=,stat="])
        .output()
    else {
        return HashMap::new();
    };
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            let pid = fields.next()?.parse().ok()?;
            let ppid = fields.next()?.parse().ok()?;
            let zombie = fields.next().is_some_and(|stat| stat.starts_with('Z'));
            Some((pid, (ppid, zombie)))
        })
        .collect()
}

fn descendants(root: u32) -> HashSet<u32> {
    let table = process_table();
    let mut found = HashSet::new();
    let mut frontier = vec![root];
    while let Some(parent) = frontier.pop() {
        for (&pid, &(ppid, _)) in &table {
            if ppid == parent && pid != root && found.insert(pid) {
                frontier.push(pid);
            }
        }
    }
    found
}

fn any_alive(pids: &HashSet<u32>) -> bool {
    let table = process_table();
    pids.iter()
        .any(|pid| table.get(pid).is_some_and(|(_, zombie)| !zombie))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn alive(pid: u32) -> bool {
        any_alive(&HashSet::from([pid]))
    }

    async fn child_pid_file(path: &std::path::Path) -> u32 {
        for _ in 0..100 {
            if let Some(pid) = std::fs::read_to_string(path)
                .ok()
                .and_then(|text| text.trim().parse().ok())
            {
                return pid;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("child never wrote its pid");
    }

    /// The agent forwards SIGTERM to nothing and its command runs in its own
    /// session, like Claude Code's tool shell: the command must still end.
    /// `setsid(1)` is Linux-only.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn dropped_run_ends_a_command_in_its_own_session() {
        let dir = crate::test_support::temp_dir("process-guard");
        let pid_file = dir.join("child.pid");
        let script = format!(
            "setsid sh -c 'echo $$ > {}; exec sleep 60' & trap '' TERM; wait",
            pid_file.display()
        );
        let mut cmd = Command::new("sh");
        cmd.arg("-c").arg(script);
        prepare(&mut cmd);
        let run = tokio::spawn(output(cmd));
        let grandchild = child_pid_file(&pid_file).await;
        assert!(alive(grandchild));
        run.abort();
        let _ = run.await;
        wait_for_terminations().await;
        assert!(!alive(grandchild), "command in its own session survived");
    }

    /// The agent gets SIGTERM first, so it can stop its own commands.
    #[tokio::test]
    async fn sigterm_is_tried_first() {
        let dir = crate::test_support::temp_dir("process-guard-term");
        let marker = dir.join("got-term");
        let ready = dir.join("ready");
        let script = format!(
            "trap 'touch {}; exit 0' TERM; touch {}; while :; do sleep 0.05; done",
            marker.display(),
            ready.display()
        );
        let mut cmd = Command::new("sh");
        cmd.arg("-c").arg(script);
        prepare(&mut cmd);
        let run = tokio::spawn(output(cmd));
        for _ in 0..100 {
            if ready.exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        run.abort();
        let _ = run.await;
        wait_for_terminations().await;
        assert!(marker.exists(), "agent did not receive SIGTERM");
    }
}
