use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use nix::sys::signal::{killpg, Signal};
use nix::unistd::Pid;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncRead, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::{mpsc, Mutex};
use tracing::{error, info, warn};

use crate::cgroup::{self, Tree, Usage};
use crate::config::{Agent, Config};

const FIRST_BACKOFF: Duration = Duration::from_secs(1);
const MAX_BACKOFF: Duration = Duration::from_secs(300);
/// A run this long counts as healthy, so the next failure starts the
/// backoff over.
const HEALTHY_RUN: Duration = Duration::from_secs(120);
const STOP_GRACE: Duration = Duration::from_secs(15);

/// Variables an agent inherits from the supervisor; everything else is set
/// explicitly, so one agent's secrets never reach another.
const INHERITED_ENV: [&str; 11] = [
    "PATH",
    "HOME",
    "USER",
    "LOGNAME",
    "LANG",
    "LC_ALL",
    "TZ",
    "TMPDIR",
    "XDG_RUNTIME_DIR",
    "SSL_CERT_FILE",
    "NODE_EXTRA_CA_CERTS",
];

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentStatus {
    pub name: String,
    pub harness: String,
    pub state: String,
    pub pid: Option<u32>,
    pub since: Option<u64>,
    pub restarts: u32,
    pub last_exit: Option<String>,
    pub next_start_secs: Option<u64>,
    pub updated: bool,
    pub memory: Usage,
}

#[derive(Debug, Clone, Default)]
struct State {
    running: Option<(u32, SystemTime)>,
    waiting_until: Option<SystemTime>,
    stopped: bool,
    restarts: u32,
    last_exit: Option<String>,
}

enum Control {
    Restart,
    Stop,
}

struct Slot {
    agent: Agent,
    state: Mutex<State>,
    control: mpsc::Sender<Control>,
}

pub struct Supervisor {
    config: Arc<Config>,
    tree: Option<Arc<Tree>>,
    slots: Vec<Arc<Slot>>,
    tasks: Mutex<Vec<tokio::task::JoinHandle<()>>>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Selection {
    Names(Vec<String>),
    Changed,
    All,
}

impl Supervisor {
    pub fn start(config: Arc<Config>, tree: Option<Tree>) -> Arc<Self> {
        let tree = tree.map(Arc::new);
        let mut slots = Vec::new();
        let mut receivers = Vec::new();
        for agent in &config.agents {
            let (tx, rx) = mpsc::channel(4);
            slots.push(Arc::new(Slot {
                agent: agent.clone(),
                state: Mutex::new(State::default()),
                control: tx,
            }));
            receivers.push(rx);
        }
        let supervisor = Arc::new(Supervisor {
            config,
            tree,
            slots,
            tasks: Mutex::new(Vec::new()),
        });
        let tasks = supervisor
            .slots
            .iter()
            .zip(receivers)
            .map(|(slot, rx)| tokio::spawn(supervise(supervisor.clone(), slot.clone(), rx)))
            .collect();
        *supervisor.tasks.try_lock().expect("fresh mutex") = tasks;
        supervisor
    }

    pub async fn status(&self) -> Vec<AgentStatus> {
        let mut out = Vec::new();
        for slot in &self.slots {
            let state = slot.state.lock().await.clone();
            let now = SystemTime::now();
            let (status, pid, since) = match (state.running, state.waiting_until, state.stopped) {
                (Some((pid, since)), _, _) => ("running", Some(pid), Some(since)),
                (None, Some(_), _) => ("waiting", None, None),
                (None, None, true) => ("stopped", None, None),
                (None, None, false) => ("starting", None, None),
            };
            let updated = since.is_some_and(|since| self.binaries_newer_than(&slot.agent, since));
            out.push(AgentStatus {
                name: slot.agent.name.clone(),
                harness: format!("{:?}", slot.agent.harness).to_lowercase(),
                state: status.into(),
                pid,
                since: since.map(unix_secs),
                restarts: state.restarts,
                last_exit: state.last_exit,
                next_start_secs: state
                    .waiting_until
                    .map(|t| t.duration_since(now).unwrap_or_default().as_secs()),
                updated,
                memory: self
                    .tree
                    .as_ref()
                    .map(|t| t.usage(&slot.agent.name))
                    .unwrap_or_default(),
            });
        }
        out
    }

    /// Restarts the selected agents and returns their names. Unknown names
    /// are an error, so a typo is not silently ignored.
    pub async fn restart(&self, selection: &Selection) -> Result<Vec<String>> {
        let chosen: Vec<&Arc<Slot>> = match selection {
            Selection::All => self.slots.iter().collect(),
            Selection::Names(names) => {
                let mut chosen = Vec::new();
                for name in names {
                    let slot = self
                        .slots
                        .iter()
                        .find(|s| &s.agent.name == name)
                        .with_context(|| format!("no agent named `{name}`"))?;
                    chosen.push(slot);
                }
                chosen
            }
            Selection::Changed => {
                let mut chosen = Vec::new();
                for slot in &self.slots {
                    let since = slot.state.lock().await.running.map(|(_, since)| since);
                    if since.is_some_and(|since| self.binaries_newer_than(&slot.agent, since)) {
                        chosen.push(slot);
                    }
                }
                chosen
            }
        };
        for slot in &chosen {
            let _ = slot.control.send(Control::Restart).await;
        }
        Ok(chosen.iter().map(|s| s.agent.name.clone()).collect())
    }

    pub async fn shutdown(&self) {
        for slot in &self.slots {
            let _ = slot.control.send(Control::Stop).await;
        }
        let tasks = std::mem::take(&mut *self.tasks.lock().await);
        for task in tasks {
            let _ = task.await;
        }
    }

    fn binaries_newer_than(&self, agent: &Agent, since: SystemTime) -> bool {
        let path = self.child_path(agent);
        std::iter::once(self.config.buzz_acp.clone())
            .chain(std::iter::once(PathBuf::from(agent.command())))
            .chain(agent.watch.iter().cloned())
            .filter_map(|p| resolve(&p, &path))
            .filter_map(|p| std::fs::metadata(p).and_then(|m| m.modified()).ok())
            .any(|modified| modified > since)
    }

    fn child_path(&self, agent: &Agent) -> String {
        agent
            .env
            .get("PATH")
            .or_else(|| self.config.env.get("PATH"))
            .cloned()
            .or_else(|| std::env::var("PATH").ok())
            .unwrap_or_default()
    }

    fn command_for(&self, agent: &Agent) -> Result<(Command, Option<std::fs::File>)> {
        let path = self.child_path(agent);
        let agent_command = resolve(Path::new(&agent.command()), &path)
            .with_context(|| format!("harness command `{}` not found", agent.command()))?;
        let buzz_acp = resolve(&self.config.buzz_acp, &path).with_context(|| {
            format!("buzz-acp not found at `{}`", self.config.buzz_acp.display())
        })?;
        std::fs::create_dir_all(&agent.workspace)
            .with_context(|| format!("creating workspace {}", agent.workspace.display()))?;

        let mut command = Command::new(buzz_acp);
        command.env_clear();
        for name in INHERITED_ENV {
            if let Some(value) = std::env::var_os(name) {
                command.env(name, value);
            }
        }
        command
            .env("NO_COLOR", "1")
            // `pool::prompt` logs each turn's start and end.
            .env("RUST_LOG", "buzz_acp=info,pool::prompt=info")
            .envs(&self.config.env)
            .envs(&agent.env)
            .env("PATH", &path)
            .env("BUZZ_RELAY_URL", self.config.relay_for(agent))
            .env("BUZZ_ACP_AGENT_OWNER", &self.config.owner)
            .env("BUZZ_ACP_AGENT_COMMAND", agent_command)
            // Its name in chat: harnesses strip `@name` from prompts, and
            // buzz-acp signs git commits with it.
            .env("BUZZ_ACP_DISPLAY_NAME", agent.shown_name())
            .env(
                "BUZZ_PRIVATE_KEY",
                self.config.read_secret(&agent.key_name())?,
            );
        if let Some(mode) = agent.permission_mode() {
            command.env("BUZZ_ACP_PERMISSION_MODE", mode);
        }
        if let Some(model) = &agent.model {
            command.env("BUZZ_ACP_MODEL", model);
        }
        for (var, secret) in &agent.secrets {
            command.env(var, self.config.read_secret(secret)?);
        }
        command
            .args(&agent.args)
            .current_dir(&agent.workspace)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0);

        let procs = match &self.tree {
            Some(tree) => Some(tree.prepare(&agent.name, agent.memory_max_bytes())?),
            None => None,
        };
        if let Some(file) = &procs {
            let fd = cgroup::raw(file);
            // SAFETY: the closure only makes one raw write(2) on an fd opened
            // before the fork, which is async-signal-safe.
            unsafe {
                command.pre_exec(move || cgroup::join_from_child(fd));
            }
        }
        Ok((command, procs))
    }

    async fn spawn(&self, agent: &Agent) -> Result<Child> {
        let (mut command, _procs) = self.command_for(agent)?;
        let mut child = command.spawn().context("starting buzz-acp")?;
        if let Some(out) = child.stdout.take() {
            tokio::spawn(forward(agent.name.clone(), out));
        }
        if let Some(err) = child.stderr.take() {
            tokio::spawn(forward(agent.name.clone(), err));
        }
        Ok(child)
    }

    async fn terminate(&self, agent: &Agent, child: &mut Child) -> Option<ExitStatus> {
        if let Some(pid) = child.id() {
            let _ = killpg(Pid::from_raw(pid as i32), Signal::SIGTERM);
        }
        let status = match tokio::time::timeout(STOP_GRACE, child.wait()).await {
            Ok(status) => status.ok(),
            Err(_) => {
                warn!(agent = %agent.name, "did not stop within {STOP_GRACE:?}; killing");
                if let Some(pid) = child.id() {
                    let _ = killpg(Pid::from_raw(pid as i32), Signal::SIGKILL);
                }
                child.wait().await.ok()
            }
        };
        self.reap_leftovers(agent);
        status
    }

    /// Kills whatever the agent's tree left behind after buzz-acp exited.
    fn reap_leftovers(&self, agent: &Agent) {
        if let Some(tree) = &self.tree {
            if !tree.is_empty(&agent.name) {
                warn!(agent = %agent.name, "killing processes left in the agent's cgroup");
                tree.kill(&agent.name);
            }
        }
    }
}

async fn supervise(sup: Arc<Supervisor>, slot: Arc<Slot>, mut control: mpsc::Receiver<Control>) {
    let agent = &slot.agent;
    if let Some(warning) = agent.permission_warning() {
        warn!("{warning}");
    }
    if agent.memory_max.is_some() && sup.tree.is_none() {
        warn!(agent = %agent.name, "memory_max ignored: not running in a delegated cgroup");
    }
    let mut backoff = FIRST_BACKOFF;
    loop {
        let started = SystemTime::now();
        let outcome = match sup.spawn(agent).await {
            Ok(mut child) => {
                let pid = child.id().unwrap_or_default();
                info!(agent = %agent.name, pid, "started");
                {
                    let mut state = slot.state.lock().await;
                    state.running = Some((pid, started));
                    state.waiting_until = None;
                }
                tokio::select! {
                    status = child.wait() => {
                        sup.reap_leftovers(agent);
                        Outcome::Exited(describe_exit(status.ok(), sup.tree.as_deref(), agent))
                    }
                    ctl = control.recv() => {
                        let status = sup.terminate(agent, &mut child).await;
                        info!(agent = %agent.name, "stopped ({})", describe(status));
                        match ctl {
                            Some(Control::Restart) => Outcome::Restart,
                            Some(Control::Stop) | None => Outcome::Stop,
                        }
                    }
                }
            }
            Err(e) => Outcome::Exited(format!("could not start: {e:#}")),
        };

        let mut state = slot.state.lock().await;
        state.running = None;
        match outcome {
            Outcome::Stop => {
                state.stopped = true;
                return;
            }
            Outcome::Restart => {
                state.restarts += 1;
                backoff = FIRST_BACKOFF;
                continue;
            }
            Outcome::Exited(why) => {
                if started.elapsed().unwrap_or_default() >= HEALTHY_RUN {
                    backoff = FIRST_BACKOFF;
                }
                error!(agent = %agent.name, "exited: {why}; restarting in {backoff:?}");
                state.last_exit = Some(why);
                state.restarts += 1;
                state.waiting_until = Some(SystemTime::now() + backoff);
            }
        }
        drop(state);

        let wait = backoff;
        backoff = (backoff * 2).min(MAX_BACKOFF);
        tokio::select! {
            _ = tokio::time::sleep(wait) => {}
            ctl = control.recv() => match ctl {
                Some(Control::Restart) => backoff = FIRST_BACKOFF,
                Some(Control::Stop) | None => {
                    let mut state = slot.state.lock().await;
                    state.waiting_until = None;
                    state.stopped = true;
                    return;
                }
            },
        }
    }
}

enum Outcome {
    Exited(String),
    Restart,
    Stop,
}

fn describe_exit(status: Option<ExitStatus>, tree: Option<&Tree>, agent: &Agent) -> String {
    let base = describe(status);
    match tree.map(|t| t.usage(&agent.name)) {
        Some(Usage {
            oom_kills: Some(n),
            max: Some(max),
            ..
        }) if n > 0 => format!(
            "{base}; memory limit {} MiB hit ({n} OOM kills so far)",
            max >> 20
        ),
        _ => base,
    }
}

fn describe(status: Option<ExitStatus>) -> String {
    use std::os::unix::process::ExitStatusExt;
    match status {
        Some(s) if s.code().is_some() => format!("exit code {}", s.code().unwrap_or_default()),
        Some(s) => format!("signal {}", s.signal().unwrap_or_default()),
        None => "unknown status".into(),
    }
}

async fn forward(name: String, stream: impl AsyncRead + Unpin) {
    let mut lines = BufReader::new(stream).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        println!("[{name}] {line}");
    }
}

/// `command` as a file: itself when it names a path, else the first match on
/// `path`.
fn resolve(command: &Path, path: &str) -> Option<PathBuf> {
    if command.components().count() > 1 {
        return command.is_file().then(|| command.to_path_buf());
    }
    std::env::split_paths(path)
        .map(|dir| dir.join(command))
        .find(|candidate| candidate.is_file())
}

fn unix_secs(t: SystemTime) -> u64 {
    t.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs()
}

pub fn format_table(statuses: &[AgentStatus]) -> String {
    let now = unix_secs(SystemTime::now());
    let mut out = String::from(
        "| Agent | State | Up | Restarts | Memory | Last exit |\n|---|---|---|---|---|---|\n",
    );
    for s in statuses {
        let state = match (s.state.as_str(), s.next_start_secs, s.updated) {
            ("waiting", Some(secs), _) => format!("waiting, retry in {secs}s"),
            ("running", _, true) => "running (update pending)".into(),
            (state, _, _) => state.into(),
        };
        let up = s
            .since
            .map(|since| human_duration(now.saturating_sub(since)))
            .unwrap_or_else(|| "–".into());
        let memory = match (s.memory.current, s.memory.max) {
            (Some(cur), Some(max)) if max < u64::MAX => {
                format!("{} / {} MiB", cur >> 20, max >> 20)
            }
            (Some(cur), _) => format!("{} MiB", cur >> 20),
            _ => "–".into(),
        };
        let memory = match s.memory.oom_kills {
            Some(n) if n > 0 => format!("{memory}, {n} killed over the limit"),
            _ => memory,
        };
        out.push_str(&format!(
            "| {} ({}) | {} | {} | {} | {} | {} |\n",
            s.name,
            s.harness,
            state,
            up,
            s.restarts,
            memory,
            s.last_exit.as_deref().unwrap_or("–")
        ));
    }
    out
}

fn human_duration(secs: u64) -> String {
    match secs {
        s if s < 60 => format!("{s}s"),
        s if s < 3600 => format!("{}m", s / 60),
        s if s < 86_400 => format!("{}h {}m", s / 3600, s % 3600 / 60),
        s => format!("{}d {}h", s / 86_400, s % 86_400 / 3600),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_finds_commands_on_path_and_by_path() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("tool");
        std::fs::write(&bin, "").unwrap();
        let path = format!("/nonexistent:{}", dir.path().display());
        assert_eq!(resolve(Path::new("tool"), &path), Some(bin.clone()));
        assert_eq!(resolve(&bin, ""), Some(bin));
        assert_eq!(resolve(Path::new("missing"), &path), None);
    }
}
