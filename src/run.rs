//! One agent inside its unit (`buzz-agent@<name>`): publishes its profile,
//! then runs buzz-acp until it exits, passing on its exit code. systemd does
//! the restarts, the memory ceiling and the sandbox.

use std::path::{Path, PathBuf};
use std::process::Stdio;

use anyhow::{Context, Result};
use tokio::process::Command;
use tokio::signal::unix::{signal, SignalKind};
use tracing::{info, warn};

use crate::config::{Agent, Config};
use crate::profiles;

/// Variables buzz-acp inherits from the unit; everything else is set
/// explicitly.
const INHERITED_ENV: [&str; 8] = [
    "HOME",
    "USER",
    "LOGNAME",
    "LANG",
    "LC_ALL",
    "TZ",
    "INVOCATION_ID",
    "JOURNAL_STREAM",
];

pub async fn run(config: &Config, name: &str) -> Result<i32> {
    let agent = config.agent(name)?;
    if config.removed_marker(agent).exists() {
        // A clean exit: systemd doesn't start it again.
        warn!("removed in the web app; add it there again to start it");
        return Ok(0);
    }
    if let Some(warning) = agent.permission_warning() {
        warn!("{warning}");
    }
    let workspace = config.workspace_for(agent);
    std::fs::create_dir_all(&workspace)
        .with_context(|| format!("creating workspace {}", workspace.display()))?;
    if let Some(effort) = &agent.effort {
        set_effort(&workspace, effort)?;
    }
    let key = config.read_secret(&agent.key_name())?;
    profiles::spawn(config, agent, &key);

    let mut child = command(config, agent, &workspace, &key)?
        .spawn()
        .context("starting buzz-acp")?;
    info!(pid = child.id().unwrap_or_default(), "buzz-acp started");
    let mut term = signal(SignalKind::terminate())?;
    let mut int = signal(SignalKind::interrupt())?;
    // systemd signals every process in the unit at once; buzz-acp gets its
    // own SIGTERM, so this only waits for it.
    let status = tokio::select! {
        status = child.wait() => status?,
        _ = term.recv() => child.wait().await?,
        _ = int.recv() => child.wait().await?,
    };
    info!("buzz-acp exited: {status}");
    Ok(status.code().unwrap_or(1))
}

fn command(config: &Config, agent: &Agent, workspace: &Path, key: &str) -> Result<Command> {
    let path = agent
        .env
        .get("PATH")
        .or_else(|| config.env.get("PATH"))
        .cloned()
        .unwrap_or_else(|| "/usr/local/bin:/usr/bin:/bin".into());
    let agent_command = resolve(&config.expand(agent, &agent.command()), &path)
        .with_context(|| format!("harness command `{}` not found", agent.command()))?;
    let buzz_acp = resolve(&config.buzz_acp.to_string_lossy(), &path)
        .with_context(|| format!("buzz-acp not found at `{}`", config.buzz_acp.display()))?;

    let mut command = Command::new(buzz_acp);
    command.env_clear();
    for name in INHERITED_ENV {
        if let Some(value) = std::env::var_os(name) {
            command.env(name, value);
        }
    }
    // Its session, encrypted to the owner, for the web app's Activity tab;
    // `env` may turn it off.
    command.env("BUZZ_ACP_RELAY_OBSERVER", "true");
    for (var, value) in config.env.iter().chain(&agent.env) {
        command.env(var, config.expand(agent, value));
    }
    command
        .env("NO_COLOR", "1")
        // `pool::prompt` logs each turn's start and end.
        .env("RUST_LOG", "buzz_acp=info,pool::prompt=info")
        .env("PATH", &path)
        .env("BUZZ_RELAY_URL", config.relay_for(agent))
        .env("BUZZ_ACP_AGENT_OWNER", &config.owner)
        .env("BUZZ_ACP_AGENT_COMMAND", agent_command)
        // Its name in chat: harnesses strip `@name` from prompts, and
        // buzz-acp signs git commits with it.
        .env("BUZZ_ACP_DISPLAY_NAME", agent.shown_name())
        .env("BUZZ_PRIVATE_KEY", key);
    // Shows the agent as its owner's, in Agents and to the relay.
    if let Some(tag) = config.attestation_of(agent) {
        command.env("BUZZ_AUTH_TAG", tag);
    }
    if let Some(mode) = agent.permission_mode() {
        command.env("BUZZ_ACP_PERMISSION_MODE", mode);
    }
    if let Some(model) = &agent.model {
        command.env("BUZZ_ACP_MODEL", model);
    }
    // The owner's instructions from the web app are the agent's.
    if let Ok(text) = std::fs::read_to_string(config.instructions_of(agent)) {
        if !text.trim().is_empty() {
            command
                .env_remove("BUZZ_ACP_SYSTEM_PROMPT_FILE")
                .env("BUZZ_ACP_SYSTEM_PROMPT", text);
        }
    }
    for (var, file) in &agent.secrets {
        command.env(var, config.read_home_secret(agent, file)?);
    }
    command
        .args(&agent.args)
        .current_dir(workspace)
        .stdin(Stdio::null())
        .kill_on_drop(true);
    Ok(command)
}

/// Claude Code's effort, in the workspace's project settings (the agent's
/// working directory), keeping any other settings there.
fn set_effort(workspace: &Path, effort: &str) -> Result<()> {
    let path = workspace.join(".claude/settings.json");
    let mut settings: serde_json::Map<String, serde_json::Value> = std::fs::read_to_string(&path)
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default();
    if settings.get("effortLevel").and_then(|v| v.as_str()) == Some(effort) {
        return Ok(());
    }
    settings.insert("effortLevel".into(), effort.into());
    std::fs::create_dir_all(path.parent().expect("has a parent"))?;
    std::fs::write(&path, serde_json::to_string_pretty(&settings)? + "\n")
        .with_context(|| format!("writing {}", path.display()))
}

/// `command` as a file: itself when it names a path, else the first match on
/// `path`.
pub fn resolve(command: &str, path: &str) -> Option<PathBuf> {
    let command = Path::new(command);
    if command.components().count() > 1 {
        return command.is_file().then(|| command.to_path_buf());
    }
    std::env::split_paths(path)
        .map(|dir| dir.join(command))
        .find(|candidate| candidate.is_file())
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
        assert_eq!(resolve("tool", &path), Some(bin.clone()));
        assert_eq!(resolve(&bin.to_string_lossy(), ""), Some(bin));
        assert_eq!(resolve("missing", &path), None);
    }

    #[test]
    fn effort_is_set_and_other_settings_kept() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".claude/settings.json");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, r#"{"effortLevel":"low","theme":"dark"}"#).unwrap();
        set_effort(dir.path(), "high").unwrap();
        let settings: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(settings["effortLevel"], "high");
        assert_eq!(settings["theme"], "dark");
    }
}
