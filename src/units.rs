//! The agents as systemd units: one `buzz-agent@<name>` per agent, run as its
//! key's Unix user, plus the web app's API. `install` writes these files;
//! status and restarts go through `systemctl` (a polkit rule lets the admin
//! group and the API restart agents without sudo).

use std::collections::BTreeMap;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use tokio::process::Command;

use crate::config::{parse_size, Agent, Config, DEFAULT_CONFIG};

pub const ADMIN_GROUP: &str = "buzz-agents-admin";
pub const TARGET: &str = "buzz-agents.target";
/// The web app's requests (`buzz-agents api`), as its own keyless user.
pub const API_USER: &str = "buzz-agents-api";
pub const API_SOCKET: &str = "buzz-agents-api.socket";
pub const API_UNIT: &str = "buzz-agents-api.service";
pub const TASK_UNIT: &str = "buzz-agents-task.service";
pub const UNIT_DIR: &str = "/etc/systemd/system";
pub const POLKIT_RULE: &str = "/etc/polkit-1/rules.d/50-buzz-agents.rules";
pub const BIN: &str = "/opt/buzz-agents/bin/buzz-agents";
/// When `install.sh` last replaced something each agent runs: `<agent>
/// <unix seconds>` lines, compared with each unit's start.
pub const UPDATED: &str = "/etc/buzz-agents/updated";

pub fn unit_name(agent: &str) -> String {
    format!("buzz-agent@{agent}.service")
}

/// Hardening every agent unit and the API share: the host is
/// read-only and `/home` is gone; only the unit's own home is writable.
const HARDENING: &str = "\
NoNewPrivileges=yes
ProtectSystem=strict
ProtectHome=yes
PrivateTmp=yes
ProtectProc=invisible
ProtectKernelTunables=yes
ProtectKernelModules=yes
ProtectControlGroups=yes
RestrictSUIDSGID=yes
LockPersonality=yes
# An empty /mnt hides WSL's Windows drives; WSL's resolver config, which
# /etc/resolv.conf points at, is bound back.
TemporaryFileSystem=/mnt:ro
BindReadOnlyPaths=-/mnt/wsl/resolv.conf
# Cloud instance metadata (credentials on most VPS providers), IPv4 and
# AWS's IPv6 address.
IPAddressDeny=169.254.169.254 fd00:ec2::254
";

pub fn template(config_path: &Path) -> String {
    format!(
        "# Written by `buzz-agents install`; one instance per agent in {config}.
[Unit]
Description=Buzz agent %i
After=network-online.target
Wants=network-online.target
PartOf={TARGET}

[Service]
Type=exec
ExecStart={BIN} --config {config} run %i
WorkingDirectory=~
Restart=on-failure
RestartSec=2
RestartSteps=8
RestartMaxDelaySec=300
TimeoutStopSec=30
# The admin group reads and fixes what agents write; no one else does.
UMask=0007
# Folders (folders.rs): their root; each Folder's ACL lets in only the
# agents in its channel (buzz-agents folder-access).
ReadWritePaths=-{folders_root}
{HARDENING}
[Install]
WantedBy={TARGET}
",
        config = config_path.display(),
        folders_root = crate::folders::ROOT,
    )
}

/// What differs per agent: its user, home, key, memory ceiling and its own
/// instructions and settings.
pub fn drop_in(config: &Config, agent: &crate::config::Agent) -> String {
    let user = config.user_for(agent);
    let mut text = format!(
        "# Written by `buzz-agents install` for agent `{name}`.
[Service]
User={user}
Group={user}
ReadWritePaths={home}
LoadCredential={key}:{secrets}/{key}
# Only its own instructions and settings: every agent's are in one folder.
TemporaryFileSystem={instructions}:ro
BindReadOnlyPaths=-{instructions_file} -{settings_file}
",
        name = agent.name,
        home = config.home_of(&user).display(),
        key = agent.key_name(),
        secrets = config.secrets.display(),
        instructions = config.instructions.display(),
        instructions_file = config.instructions_of(agent).display(),
        settings_file = config.settings_of(agent).display(),
    );
    if let Some(max) = agent
        .memory_max
        .as_deref()
        .or(agent.preset().map(|p| p.memory_max))
    {
        text.push_str(&format!(
            "MemoryMax={}\n",
            parse_size(max).expect("validated")
        ));
    }
    text.push_str(&format!(
        "ExecStartPre=+{BIN} --config {config} hand-over {name}\n",
        config = default_config_path().display(),
        name = agent.name,
    ));
    // The harness's sign-in, from its store: copied in as root before each
    // start, its rewritten folders bound in (crate::harnesses).
    if let Some(preset) = agent.preset() {
        let store = preset.store(&config.homes);
        let home = config.home_of(&user);
        text.push_str(&format!(
            "SupplementaryGroups={group}\n",
            group = crate::harnesses::store_user(preset),
        ));
        for dir in preset.shared {
            text.push_str(&format!(
                "BindPaths=-{}:{}\n",
                store.join(dir).display(),
                home.join(dir).display()
            ));
        }
    }
    text
}

/// The web app's work that needs root, one request at a time: live asks as a
/// harness's sign-in user, and creating, editing and deleting agents
/// (crate::task). The API writes the request and starts it.
pub fn task_unit(config_path: &Path) -> String {
    format!(
        "# Written by `buzz-agents install`: the web app's agent changes.
[Unit]
Description=Buzz agents task

[Service]
Type=oneshot
ExecStart={BIN} --config {config} task
TimeoutStartSec=15min
",
        config = config_path.display(),
    )
}

/// systemd holds the API's socket; only Caddy (which mounts its folder) and
/// root reach it.
pub fn api_socket() -> String {
    "# Written by `buzz-agents install`: the web app's requests.
[Unit]
Description=Buzz agents API (socket)

[Socket]
ListenStream=/run/buzz-agents-api/api.sock
SocketMode=0660
DirectoryMode=0750

[Install]
WantedBy=sockets.target
"
    .to_string()
}

/// The API holds no key: it checks the owner's signatures, keeps their
/// attestations in `auth` and their instructions in `instructions`, restarts
/// agents through polkit and reads their journals (`systemd-journal`).
pub fn api_unit(config: &Config, config_path: &Path) -> String {
    format!(
        "# Written by `buzz-agents install`: the web app's requests.
[Unit]
Description=Buzz agents API
Requires={API_SOCKET}

[Service]
Type=exec
User={API_USER}
Group={API_USER}
SupplementaryGroups=systemd-journal
ExecStart={BIN} --config {config} api
ReadWritePaths={auth} {instructions} {state}
Restart=on-failure
RestartSec=5
UMask=0022
{HARDENING}",
        config = config_path.display(),
        auth = config.auth.display(),
        instructions = config.instructions.display(),
        state = crate::dashboard::STATE_DIR,
    )
}

/// The owner's dashboard as root: the collector every minute, and the job
/// unit the API starts for a download or a restore. `admin` owns the
/// server checkout and its backups.
pub fn dashboard_units(config_path: &Path, admin: &str) -> Vec<(String, String)> {
    let config = config_path.display();
    vec![
        (
            crate::dashboard::COLLECT_UNIT.to_string(),
            format!(
                "# Written by `buzz-agents install`: the owner's dashboard figures.
[Unit]
Description=Buzz dashboard metrics
After=docker.service

[Service]
Type=oneshot
Environment=BUZZ_ADMIN={admin}
ExecStart={BIN} --config {config} collect
Nice=10
IOSchedulingClass=idle
TimeoutStartSec=5min
"
            ),
        ),
        (
            "buzz-admin-collect.timer".to_string(),
            "# Written by `buzz-agents install`.
[Unit]
Description=Buzz dashboard metrics (every minute)

[Timer]
OnBootSec=1min
OnUnitInactiveSec=1min
AccuracySec=5s

[Install]
WantedBy=timers.target
"
            .to_string(),
        ),
        (
            crate::dashboard::FOLDER_ACCESS_UNIT.to_string(),
            format!(
                "# Written by `buzz-agents install`: who may reach each Folder.
[Unit]
Description=Buzz Folder access
After=docker.service

[Service]
Type=oneshot
Environment=BUZZ_ADMIN={admin}
ExecStart={BIN} --config {config} folder-access
Nice=10
TimeoutStartSec=2min
# Every 10 seconds: no start and finish lines in the journal, only what it
# warns about.
SyslogLevel=warning
LogLevelMax=notice
"
            ),
        ),
        (
            "buzz-folder-access.timer".to_string(),
            "# Written by `buzz-agents install`: a channel's members reach its
# Folders within seconds of joining, and lose them as soon after leaving.
[Unit]
Description=Buzz Folder access (every 10 seconds)

[Timer]
OnBootSec=30s
OnUnitInactiveSec=10s
AccuracySec=1s

[Install]
WantedBy=timers.target
"
            .to_string(),
        ),
        (
            crate::dashboard::JOB_UNIT.to_string(),
            format!(
                "# Written by `buzz-agents install`: a download or restore the dashboard asked for.
[Unit]
Description=Buzz dashboard job

[Service]
Type=oneshot
Environment=BUZZ_ADMIN={admin}
ExecStart={BIN} --config {config} admin-job
TimeoutStartSec=12h
"
            ),
        ),
    ]
}

/// The nightly backup as the admin user (server/backup.sh), skipped while
/// the owner has it switched off in the dashboard.
pub fn backup_units(admin: &str, home: &Path) -> Vec<(String, String)> {
    vec![
        (
            "buzz-backup.service".to_string(),
            format!(
                "# Written by `buzz-agents install`: the nightly backup.
[Unit]
Description=Buzz server backup
ConditionPathExists=!{marker}
After=docker.service

[Service]
Type=oneshot
User={admin}
ExecStart={script}
Nice=10
IOSchedulingClass=idle
",
                marker = crate::dashboard::backups::OFF_MARKER,
                script = home.join("src/buzz-agents/server/backup.sh").display(),
            ),
        ),
        (
            "buzz-backup.timer".to_string(),
            "# Written by `buzz-agents install`.
[Unit]
Description=Buzz server backup (nightly)

[Timer]
OnCalendar=*-*-* 03:30 UTC
Persistent=true
RandomizedDelaySec=10m

[Install]
WantedBy=timers.target
"
            .to_string(),
        ),
    ]
}

/// The daily refresh of the Codex sign-in (login_refresh.rs), installed and
/// removed with Codex (`buzz-harness`).
pub fn login_refresh_units(config_path: &Path) -> Vec<(String, String)> {
    vec![
        (
            LOGIN_REFRESH_UNIT.to_string(),
            format!(
                "# Written by `buzz-agents install`: keeps the Codex sign-in fresh.
[Unit]
Description=Buzz agents sign-in refresh
After=network-online.target
Wants=network-online.target

[Service]
Type=oneshot
ExecStart={BIN} --config {config} refresh-logins
TimeoutStartSec=2min
",
                config = config_path.display(),
            ),
        ),
        (
            LOGIN_REFRESH_TIMER.to_string(),
            "# Written by `buzz-agents install`.
[Unit]
Description=Buzz agents sign-in refresh (daily)

[Timer]
OnBootSec=5min
OnCalendar=daily
Persistent=true
RandomizedDelaySec=1h

[Install]
WantedBy=timers.target
"
            .to_string(),
        ),
    ]
}

pub const LOGIN_REFRESH_UNIT: &str = "buzz-agents-refresh-logins.service";
pub const LOGIN_REFRESH_TIMER: &str = "buzz-agents-refresh-logins.timer";

pub fn target() -> String {
    format!(
        "# Written by `buzz-agents install`: every agent.
[Unit]
Description=Buzz agents
Wants=network-online.target

[Install]
WantedBy={}
",
        "multi-user.target"
    )
}

/// The admin group and the API may start, stop and restart the agent units;
/// nothing else, and no other units.
pub fn polkit_rule(users: &[String]) -> String {
    let others: String = users
        .iter()
        .map(|u| format!(" || subject.user == \"{u}\""))
        .collect();
    format!(
        "// Written by `buzz-agents install`.
polkit.addRule(function (action, subject) {{
  if (action.id != \"org.freedesktop.systemd1.manage-units\") return;
  var unit = action.lookup(\"unit\") || \"\";
  var verb = action.lookup(\"verb\") || \"\";
  var ours = unit.indexOf(\"buzz-agent@\") == 0 || unit == \"{TARGET}\" || unit == \"{API_UNIT}\"
    || unit == \"{collect}\" || unit == \"{job}\" || unit == \"{task}\";
  var verbs = [\"start\", \"stop\", \"restart\", \"try-restart\"];
  if (ours && verbs.indexOf(verb) >= 0 && (subject.isInGroup(\"{ADMIN_GROUP}\"){others})) {{
    return polkit.Result.YES;
  }}
}});
",
        collect = crate::dashboard::COLLECT_UNIT,
        job = crate::dashboard::JOB_UNIT,
        task = TASK_UNIT,
    )
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct Usage {
    pub current: Option<u64>,
    pub peak: Option<u64>,
    pub max: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentStatus {
    pub name: String,
    pub harness: String,
    pub state: String,
    pub pid: Option<u32>,
    pub since: Option<u64>,
    pub restarts: u32,
    pub last_exit: Option<String>,
    pub updated: bool,
    pub memory: Usage,
    /// Why it isn't meant to run: not added in the web app yet, disabled,
    /// or its harness isn't signed in. None: it should be running.
    pub waiting: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Selection {
    Names(Vec<String>),
    Changed,
    All,
}

const SHOWN: &str = "Id,ActiveState,SubState,MainPID,ActiveEnterTimestamp,NRestarts,\
MemoryCurrent,MemoryPeak,MemoryMax,Result,ExecMainCode,ExecMainStatus";

/// `systemctl show` blocks, one property map per unit, in order.
fn parse_show(text: &str) -> Vec<BTreeMap<String, String>> {
    text.split("\n\n")
        .filter(|block| !block.trim().is_empty())
        .map(|block| {
            block
                .lines()
                .filter_map(|line| line.split_once('='))
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect()
        })
        .collect()
}

fn number(props: &BTreeMap<String, String>, key: &str) -> Option<u64> {
    props.get(key).and_then(|v| v.parse().ok())
}

fn status_of(
    name: &str,
    harness: &str,
    props: &BTreeMap<String, String>,
    updated_at: Option<u64>,
) -> AgentStatus {
    let active = props.get("ActiveState").map(String::as_str).unwrap_or("");
    let sub = props.get("SubState").map(String::as_str).unwrap_or("");
    let state = match (active, sub) {
        ("active", "running") => "running",
        ("activating", "auto-restart") => "waiting",
        ("activating", _) => "starting",
        ("deactivating", _) => "stopping",
        ("failed", _) => "failed",
        _ => "stopped",
    };
    let since = props
        .get("ActiveEnterTimestamp")
        .and_then(|v| v.strip_prefix('@'))
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|_| state == "running");
    let result = props.get("Result").map(String::as_str).unwrap_or("success");
    let last_exit = (result != "success").then(|| {
        match (
            props.get("ExecMainCode").map(String::as_str),
            props.get("ExecMainStatus"),
        ) {
            (Some("1"), Some(code)) => format!("{result}, exit code {code}"),
            (Some("2") | Some("3"), Some(signal)) => format!("{result}, signal {signal}"),
            _ => result.to_string(),
        }
    });
    let limit = number(props, "MemoryMax").filter(|&m| m < u64::MAX);
    AgentStatus {
        name: name.to_string(),
        harness: harness.to_string(),
        state: state.into(),
        pid: number(props, "MainPID")
            .filter(|&p| p > 0)
            .map(|p| p as u32),
        since,
        restarts: number(props, "NRestarts").unwrap_or_default() as u32,
        last_exit,
        updated: matches!((since, updated_at), (Some(s), Some(u)) if u > s),
        memory: Usage {
            current: number(props, "MemoryCurrent").filter(|&m| m < u64::MAX),
            peak: number(props, "MemoryPeak").filter(|&m| m < u64::MAX),
            max: limit,
        },
        waiting: None,
    }
}

/// Why `agent` isn't meant to run, if so (what `run` refuses on).
pub fn waiting(config: &Config, agent: &crate::config::Agent) -> Option<String> {
    if config.attestation_of(agent).is_none() {
        return Some("not added in the web app".into());
    }
    if config.disabled_marker(agent).exists() {
        return Some("disabled".into());
    }
    match agent.preset() {
        Some(preset) if !preset.is_signed_in(&config.homes) => {
            Some(format!("{} not signed in", preset.id))
        }
        _ => None,
    }
}

fn read_updated() -> BTreeMap<String, u64> {
    std::fs::read_to_string(UPDATED)
        .unwrap_or_default()
        .lines()
        .filter_map(|line| {
            let (name, at) = line.split_once(' ')?;
            Some((name.to_string(), at.trim().parse().ok()?))
        })
        .collect()
}

/// Records that what `names` run was just replaced.
pub fn mark_updated(names: &[String]) -> Result<()> {
    let mut updated = read_updated();
    let now = unix_now();
    for name in names {
        updated.insert(name.clone(), now);
    }
    let text: String = updated
        .iter()
        .map(|(name, at)| format!("{name} {at}\n"))
        .collect();
    let tmp = format!("{UPDATED}.new");
    std::fs::write(&tmp, text).with_context(|| format!("writing {tmp}"))?;
    std::fs::rename(&tmp, UPDATED).with_context(|| format!("writing {UPDATED}"))
}

pub async fn status(config: &Config) -> Result<Vec<AgentStatus>> {
    statuses(config, &config.agents.iter().collect::<Vec<_>>()).await
}

/// One agent's status, asking systemd about its unit only.
pub async fn agent_status(config: &Config, agent: &Agent) -> Result<AgentStatus> {
    statuses(config, &[agent])
        .await?
        .pop()
        .with_context(|| format!("{}: no unit status", agent.name))
}

async fn statuses(config: &Config, agents: &[&Agent]) -> Result<Vec<AgentStatus>> {
    if agents.is_empty() {
        return Ok(Vec::new());
    }
    let units: Vec<String> = agents.iter().map(|a| unit_name(&a.name)).collect();
    let output = Command::new("systemctl")
        .args(["show", "--timestamp=unix", "-p", SHOWN])
        .args(&units)
        .output()
        .await
        .context("running systemctl show")?;
    if !output.status.success() {
        bail!(
            "systemctl show: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    let blocks = parse_show(&String::from_utf8_lossy(&output.stdout));
    let updated = read_updated();
    Ok(agents
        .iter()
        .zip(blocks)
        .map(|(agent, props)| AgentStatus {
            waiting: waiting(config, agent),
            ..status_of(
                &agent.name,
                agent.harness.name(),
                &props,
                updated.get(&agent.name).copied(),
            )
        })
        .collect())
}

/// Restarts the selected agents and returns their names. Unknown names are
/// an error, so a typo is not silently ignored.
pub async fn restart(config: &Config, selection: &Selection) -> Result<Vec<String>> {
    let names: Vec<String> = match selection {
        Selection::All => config.agents.iter().map(|a| a.name.clone()).collect(),
        Selection::Names(names) => {
            for name in names {
                config.agent(name)?;
            }
            names.clone()
        }
        Selection::Changed => status(config)
            .await?
            .into_iter()
            .filter(|s| s.updated)
            .map(|s| s.name)
            .collect(),
    };
    if names.is_empty() {
        return Ok(names);
    }
    let output = Command::new("systemctl")
        .arg("restart")
        .args(names.iter().map(|n| unit_name(n)))
        .output()
        .await
        .context("running systemctl restart")?;
    if !output.status.success() {
        bail!(
            "systemctl restart: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(names)
}

pub async fn stop(name: &str) -> Result<()> {
    systemctl("stop", name).await
}

pub async fn start(name: &str) -> Result<()> {
    systemctl("start", name).await
}

/// Restarts it only if it runs: a stopped agent stays stopped.
pub async fn try_restart(name: &str) -> Result<()> {
    systemctl("try-restart", name).await
}

async fn systemctl(verb: &str, name: &str) -> Result<()> {
    let output = Command::new("systemctl")
        .args([verb, &unit_name(name)])
        .output()
        .await
        .with_context(|| format!("running systemctl {verb}"))?;
    if !output.status.success() {
        bail!(
            "systemctl {verb}: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(())
}

pub fn default_config_path() -> &'static Path {
    Path::new(DEFAULT_CONFIG)
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

pub fn format_table(statuses: &[AgentStatus]) -> String {
    let now = unix_now();
    let mut out = String::from(
        "| Agent | State | Up | Restarts | Memory | Last exit |\n|---|---|---|---|---|---|\n",
    );
    for s in statuses {
        let state = match (s.state.as_str(), s.updated, &s.waiting) {
            ("running", true, _) => "running (update pending)".into(),
            (state, _, Some(why)) if state != "running" => format!("{state}: {why}"),
            (state, _, _) => state.to_string(),
        };
        let up = s
            .since
            .map(|since| human_duration(now.saturating_sub(since)))
            .unwrap_or_else(|| "–".into());
        let memory = match (s.memory.current, s.memory.max) {
            (Some(cur), Some(max)) => format!("{} / {} MiB", cur >> 20, max >> 20),
            (Some(cur), None) => format!("{} MiB", cur >> 20),
            _ => "–".into(),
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
    use crate::config::tests::parse;

    #[test]
    fn a_drop_in_runs_the_agent_as_its_key_user() {
        let config = parse(
            "[[agent]]\nname = \"opus-c2\"\nharness = \"claude\"\nkey = \"opus.key\"\n\
             memory_max = \"3G\"",
        )
        .unwrap();
        let text = drop_in(&config, &config.agents[0]);
        assert!(text.contains("User=buzz-opus\n"));
        assert!(text.contains("ReadWritePaths=/var/lib/buzz-agents/buzz-opus\n"));
        assert!(text.contains("LoadCredential=opus.key:/etc/buzz-agents/secrets/opus.key\n"));
        assert!(text.contains(&format!("MemoryMax={}\n", 3u64 << 30)));
        assert!(text.contains(
            "TemporaryFileSystem=/etc/buzz-agents/instructions:ro\n\
             BindReadOnlyPaths=-/etc/buzz-agents/instructions/opus-c2.md \
             -/etc/buzz-agents/instructions/opus-c2.settings.json\n"
        ));
        let template = template(Path::new("/etc/buzz-agents/agents.toml"));
        assert!(template.contains("ExecStart=/opt/buzz-agents/bin/buzz-agents --config /etc/buzz-agents/agents.toml run %i\n"));
        assert!(template.contains("ProtectHome=yes\n"));
    }

    #[test]
    fn the_rule_names_only_agent_units() {
        let rule = polkit_rule(&[API_USER.into()]);
        assert!(rule.contains(
            "subject.isInGroup(\"buzz-agents-admin\") || subject.user == \"buzz-agents-api\""
        ));
        assert!(rule.contains("unit.indexOf(\"buzz-agent@\") == 0"));
    }

    #[test]
    fn show_output_becomes_status() {
        let text = "Id=buzz-agent@opus.service\nActiveState=active\nSubState=running\nMainPID=42\n\
ActiveEnterTimestamp=@1000\nNRestarts=3\nMemoryCurrent=1048576\nMemoryPeak=2097152\n\
MemoryMax=infinity\nResult=success\nExecMainCode=0\nExecMainStatus=0\n\n\
Id=buzz-agent@mage.service\nActiveState=activating\nSubState=auto-restart\nMainPID=0\n\
ActiveEnterTimestamp=\nNRestarts=1\nMemoryCurrent=[not set]\nMemoryMax=536870912\n\
Result=exit-code\nExecMainCode=1\nExecMainStatus=2\n";
        let blocks = parse_show(text);
        assert_eq!(blocks.len(), 2);
        let opus = status_of("opus", "claude", &blocks[0], Some(2000));
        assert_eq!(opus.state, "running");
        assert_eq!(opus.pid, Some(42));
        assert_eq!(opus.since, Some(1000));
        assert_eq!(opus.restarts, 3);
        assert!(opus.updated);
        assert_eq!(opus.memory.current, Some(1 << 20));
        assert_eq!(opus.memory.max, None);
        let mage = status_of("mage", "mage", &blocks[1], None);
        assert_eq!(mage.state, "waiting");
        assert_eq!(mage.pid, None);
        assert_eq!(mage.last_exit.as_deref(), Some("exit-code, exit code 2"));
        assert_eq!(mage.memory.max, Some(512 << 20));
    }
}
