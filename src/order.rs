//! User-defined session order (`order_command` in config.toml).
//!
//! The command prints one terminal device per line (`/dev/ttys003`, `pts/4`),
//! in the order its sessions should be listed. This lets a script that knows
//! the window layout (terminal tabs, workspaces, tmux panes) arrange the list.
//!
//! It runs on a background thread, so a slow command never blocks the UI. A
//! failed, timed-out or empty run keeps the previous order.

use std::collections::HashMap;
use std::io::Read;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

/// Time between runs of the command.
const REFRESH_INTERVAL: Duration = Duration::from_secs(10);
/// A run that takes longer than this is killed.
const COMMAND_TIMEOUT: Duration = Duration::from_secs(5);
/// How long the first refresh waits, so the list starts out in order.
const FIRST_RUN_WAIT: Duration = Duration::from_secs(1);

pub struct SessionOrder {
    command: String,
    /// PID → position. PIDs that aren't in it have no position.
    ranks: HashMap<u32, usize>,
    /// Set while a run is in progress.
    pending: Option<mpsc::Receiver<Option<HashMap<u32, usize>>>>,
    last_started: Option<Instant>,
}

impl SessionOrder {
    pub fn new(command: &str) -> Self {
        Self {
            command: command.to_string(),
            ranks: HashMap::new(),
            pending: None,
            last_started: None,
        }
    }

    /// Pick up a finished run and start the next one when it's due.
    pub fn refresh(&mut self) {
        let first = self.last_started.is_none();
        let due = self
            .last_started
            .is_none_or(|t| t.elapsed() >= REFRESH_INTERVAL);
        if self.pending.is_none() && due {
            let (tx, rx) = mpsc::channel();
            let command = self.command.clone();
            std::thread::spawn(move || {
                let _ = tx.send(run_order_command(&command));
            });
            self.pending = Some(rx);
            self.last_started = Some(Instant::now());
        }

        let Some(rx) = &self.pending else { return };
        let wait = if first {
            FIRST_RUN_WAIT
        } else {
            Duration::ZERO
        };
        match rx.recv_timeout(wait) {
            Ok(result) => {
                if let Some(ranks) = result {
                    self.ranks = ranks;
                }
                self.pending = None;
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => self.pending = None,
        }
    }

    /// Sort key for a PID: listed ones by position, the rest after them.
    pub fn rank(&self, pid: u32) -> usize {
        self.ranks.get(&pid).copied().unwrap_or(usize::MAX)
    }
}

/// Run the command and map the processes on the ttys it prints to positions.
/// `None` when it failed or listed nothing that's running.
fn run_order_command(command: &str) -> Option<HashMap<u32, usize>> {
    let ttys = run_with_timeout(command, COMMAND_TIMEOUT)?;
    let ps = Command::new("ps")
        .args(["-e", "-o", "pid=", "-o", "tty="])
        .output()
        .ok()?;
    let ranks = ranks_by_pid(&ttys, &String::from_utf8_lossy(&ps.stdout));
    (!ranks.is_empty()).then_some(ranks)
}

/// Combine the command's output with `ps` output (`pid tty` lines).
fn ranks_by_pid(ttys: &str, ps: &str) -> HashMap<u32, usize> {
    let mut positions: HashMap<&str, usize> = HashMap::new();
    for line in ttys.lines() {
        let tty = line.trim();
        let tty = tty.strip_prefix("/dev/").unwrap_or(tty);
        if !tty.is_empty() {
            let next = positions.len();
            positions.entry(tty).or_insert(next);
        }
    }
    ps.lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            let pid = fields.next()?.parse().ok()?;
            Some((pid, *positions.get(fields.next()?)?))
        })
        .collect()
}

/// Run a shell command and return its stdout, or `None` when it can't start,
/// exits non-zero or takes longer than `timeout` (it's then killed).
fn run_with_timeout(command: &str, timeout: Duration) -> Option<String> {
    let deadline = Instant::now() + timeout;
    let mut shell = if cfg!(windows) {
        let mut c = Command::new("cmd");
        c.arg("/C");
        c
    } else {
        let mut c = Command::new("sh");
        c.arg("-c");
        c
    };
    shell
        .arg(command)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    // Its own process group, so a timeout also stops what the shell started.
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut shell, 0);

    let mut child = shell.spawn().ok()?;
    let mut stdout = child.stdout.take()?;
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut bytes = Vec::new();
        let _ = stdout.read_to_end(&mut bytes);
        let _ = tx.send(bytes);
    });

    let output = rx.recv_timeout(timeout).ok();
    // stdout can close before the command exits
    while output.is_some() && Instant::now() < deadline {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => {
                return output.map(|bytes| String::from_utf8_lossy(&bytes).into_owned());
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(10)),
            _ => return None,
        }
    }
    #[cfg(unix)]
    let _ = Command::new("kill")
        .args(["-9", &format!("-{}", child.id())])
        .stderr(Stdio::null())
        .status();
    let _ = child.kill();
    let _ = child.wait();
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranks_follow_the_listed_ttys() {
        let ps = "  10 ttys001\n  11 ttys002\n  12 ??\n  13 pts/4\n  14 ttys001\n";
        let ranks = ranks_by_pid("/dev/ttys002\n\n pts/4 \n/dev/ttys001\nttys002\n", ps);
        assert_eq!(ranks, HashMap::from([(11, 0), (13, 1), (10, 2), (14, 2)]));
    }

    #[test]
    fn unlisted_pids_rank_last() {
        let mut order = SessionOrder::new("true");
        order.ranks = HashMap::from([(5, 3)]);
        assert!(order.rank(5) < order.rank(6));
    }

    #[cfg(unix)]
    #[test]
    fn command_output_is_returned_only_on_success() {
        let wait = Duration::from_secs(5);
        assert_eq!(
            run_with_timeout("echo ttys001", wait).as_deref(),
            Some("ttys001\n")
        );
        assert_eq!(run_with_timeout("echo ttys001; exit 1", wait), None);
        assert_eq!(run_with_timeout("/no/such/command", wait), None);
    }

    #[cfg(unix)]
    #[test]
    fn slow_command_is_killed_with_its_children() {
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("pid");
        let command = format!("sleep 30 & echo $! > '{}'; wait", pid_file.display());
        let started = Instant::now();
        assert_eq!(run_with_timeout(&command, Duration::from_millis(500)), None);
        assert!(started.elapsed() < Duration::from_secs(5));

        let pid = std::fs::read_to_string(pid_file).unwrap();
        std::thread::sleep(Duration::from_millis(100));
        let alive = Command::new("ps")
            .args(["-p", pid.trim(), "-o", "stat="])
            .output()
            .unwrap();
        let stat = String::from_utf8_lossy(&alive.stdout).trim().to_string();
        assert!(
            stat.is_empty() || stat.starts_with('Z'),
            "still running: {stat}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn failed_run_keeps_the_previous_order() {
        let mut order = SessionOrder::new("exit 1");
        order.ranks = HashMap::from([(5, 3)]);
        order.refresh();
        assert!(order.pending.is_none(), "the first run is waited for");
        assert_eq!(order.rank(5), 3);
    }
}
