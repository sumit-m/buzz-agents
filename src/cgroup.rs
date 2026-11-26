//! Per-agent memory limits through a cgroup v2 subtree that systemd delegates
//! to the service (`Delegate=yes`). The supervisor moves itself into a
//! `supervisor` leaf, then puts each agent's process tree in its own
//! `agent-<name>` leaf with `memory.max`. Over the limit the kernel kills the
//! biggest process in that leaf, normally the runaway build, so the agent
//! itself lives to report it, and the relay and other agents are untouched.

use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::os::fd::{AsRawFd, RawFd};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

const ROOT: &str = "/sys/fs/cgroup";

pub struct Tree {
    base: PathBuf,
}

#[derive(Debug, Default, Clone, serde::Serialize, serde::Deserialize)]
pub struct Usage {
    pub current: Option<u64>,
    pub peak: Option<u64>,
    pub max: Option<u64>,
    pub oom_kills: Option<u64>,
}

impl Tree {
    /// The delegated subtree, or `None` when not running as a systemd service
    /// that owns its cgroup.
    pub fn delegated() -> Result<Option<Tree>> {
        if std::env::var_os("INVOCATION_ID").is_none() {
            return Ok(None);
        }
        let own = fs::read_to_string("/proc/self/cgroup").context("reading /proc/self/cgroup")?;
        let Some(path) = own.lines().find_map(|l| l.strip_prefix("0::")) else {
            return Ok(None);
        };
        let base = Path::new(ROOT).join(path.trim_start_matches('/'));
        let base = match base.file_name().and_then(|n| n.to_str()) {
            Some("supervisor") => base.parent().map(Path::to_path_buf).unwrap_or(base),
            Some(name) if name.ends_with(".service") => base,
            _ => return Ok(None),
        };
        if !writable(&base.join("cgroup.subtree_control")) {
            return Ok(None);
        }
        let tree = Tree { base };
        tree.enter_supervisor_leaf()?;
        Ok(Some(tree))
    }

    fn enter_supervisor_leaf(&self) -> Result<()> {
        let leaf = self.base.join("supervisor");
        fs::create_dir_all(&leaf).with_context(|| format!("creating {}", leaf.display()))?;
        write(&leaf.join("cgroup.procs"), &std::process::id().to_string())?;
        write(&self.base.join("cgroup.subtree_control"), "+memory +pids")
    }

    /// Prepares the agent's leaf and returns the open `cgroup.procs` the
    /// child joins between fork and exec.
    pub fn prepare(&self, agent: &str, memory_max: Option<u64>) -> Result<File> {
        let leaf = self.leaf(agent);
        fs::create_dir_all(&leaf).with_context(|| format!("creating {}", leaf.display()))?;
        let max = memory_max.map_or("max".to_string(), |b| b.to_string());
        write(&leaf.join("memory.max"), &max)?;
        let swap = leaf.join("memory.swap.max");
        if swap.exists() {
            write(&swap, if memory_max.is_some() { "0" } else { "max" })?;
        }
        OpenOptions::new()
            .write(true)
            .open(leaf.join("cgroup.procs"))
            .context("opening cgroup.procs")
    }

    pub fn usage(&self, agent: &str) -> Usage {
        let leaf = self.leaf(agent);
        let number = |file: &str| {
            fs::read_to_string(leaf.join(file))
                .ok()
                .and_then(|s| s.trim().parse::<u64>().ok())
        };
        let oom_kills = fs::read_to_string(leaf.join("memory.events"))
            .ok()
            .and_then(|events| {
                events
                    .lines()
                    .find_map(|l| l.strip_prefix("oom_kill "))
                    .and_then(|n| n.trim().parse().ok())
            });
        Usage {
            current: number("memory.current"),
            peak: number("memory.peak"),
            max: number("memory.max"),
            oom_kills,
        }
    }

    /// Kills everything left in the agent's leaf.
    pub fn kill(&self, agent: &str) {
        let _ = write(&self.leaf(agent).join("cgroup.kill"), "1");
    }

    pub fn is_empty(&self, agent: &str) -> bool {
        fs::read_to_string(self.leaf(agent).join("cgroup.procs"))
            .map(|s| s.trim().is_empty())
            .unwrap_or(true)
    }

    fn leaf(&self, agent: &str) -> PathBuf {
        self.base.join(format!("agent-{agent}"))
    }
}

/// Runs in the child between fork and exec, so it only makes a raw write:
/// `0` moves the writing process into the cgroup.
pub fn join_from_child(fd: RawFd) -> std::io::Result<()> {
    let n = unsafe { libc::write(fd, b"0".as_ptr().cast(), 1) };
    if n == 1 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

pub fn raw(file: &File) -> RawFd {
    file.as_raw_fd()
}

fn writable(path: &Path) -> bool {
    OpenOptions::new().write(true).open(path).is_ok()
}

fn write(path: &Path, value: &str) -> Result<()> {
    OpenOptions::new()
        .write(true)
        .open(path)
        .and_then(|mut f| f.write_all(value.as_bytes()))
        .with_context(|| format!("writing `{value}` to {}", path.display()))
}
