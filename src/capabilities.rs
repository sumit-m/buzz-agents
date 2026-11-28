//! The effort levels an agent's harness offers for its model, for the web
//! app's Effort picker. Harnesses advertise them over ACP once a model is
//! selected (`buzz-acp models --json --model <id>`), so only the agent itself,
//! with its sign-ins, can ask. `run` asks once per model and buzz-acp build,
//! keeps the answer in the workspace, and prints it to the unit's journal as
//! one `PREFIX {json}` line, where the API (which can't read agent homes)
//! finds it.

use std::path::{Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::process::Command;
use tracing::warn;

pub const PREFIX: &str = "buzz-agents capabilities ";
const PROBE_TIMEOUT: Duration = Duration::from_secs(90);
const CACHE: &str = ".buzz-agents-capabilities.json";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Capabilities {
    /// What the answer was asked for: the model and buzz-acp's build.
    key: String,
    /// The model the agent runs, as the harness names it.
    pub model: Option<String>,
    /// `{value, name, description?}` per level; empty when it has none.
    pub effort_levels: Vec<Value>,
}

/// Probes (or reuses the last answer) and prints it for the API.
pub async fn report(probe: Command, workspace: PathBuf, model: Option<String>) {
    match capabilities(probe, &workspace, model).await {
        Ok(found) => match serde_json::to_string(&found) {
            Ok(json) => println!("{PREFIX}{json}"),
            Err(e) => warn!("capabilities: {e}"),
        },
        Err(e) => warn!("capabilities: {e:#}"),
    }
}

async fn capabilities(
    probe: Command,
    workspace: &Path,
    model: Option<String>,
) -> Result<Capabilities> {
    let program = PathBuf::from(probe.as_std().get_program());
    let built = std::fs::metadata(&program)
        .and_then(|meta| meta.modified())
        .ok()
        .and_then(|at| at.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |at| at.as_secs());
    let key = format!("{}@{built}", model.as_deref().unwrap_or(""));
    let cache = workspace.join(CACHE);
    if let Some(cached) = std::fs::read_to_string(&cache)
        .ok()
        .and_then(|text| serde_json::from_str::<Capabilities>(&text).ok())
        .filter(|cached| cached.key == key)
    {
        return Ok(cached);
    }
    let model = match model {
        Some(model) => model,
        None => match current_model(&ask(&probe, None).await?) {
            Some(model) => model,
            None => {
                let found = Capabilities {
                    key,
                    model: None,
                    effort_levels: vec![],
                };
                keep(&cache, &found);
                return Ok(found);
            }
        },
    };
    let answer = ask(&probe, Some(&model)).await?;
    let found = Capabilities {
        key,
        model: Some(model),
        effort_levels: answer["stable"]["effortLevels"]
            .as_array()
            .cloned()
            .unwrap_or_default(),
    };
    keep(&cache, &found);
    Ok(found)
}

fn keep(cache: &Path, found: &Capabilities) {
    if let Err(e) = serde_json::to_string(found)
        .map_err(anyhow::Error::from)
        .and_then(|json| std::fs::write(cache, json).context("writing the cache"))
    {
        warn!("capabilities: {e:#}");
    }
}

async fn ask(probe: &Command, model: Option<&str>) -> Result<Value> {
    let mut command = Command::from(clone(probe.as_std()));
    command.arg("models").arg("--json");
    if let Some(model) = model {
        command.arg("--model").arg(model);
    }
    let output = tokio::time::timeout(PROBE_TIMEOUT, command.output())
        .await
        .context("buzz-acp models timed out")?
        .context("running buzz-acp models")?;
    if !output.status.success() {
        bail!(
            "buzz-acp models: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    serde_json::from_slice(&output.stdout).context("reading buzz-acp models")
}

/// A copy of the probe's program, environment and folder, without arguments.
fn clone(base: &std::process::Command) -> std::process::Command {
    let mut command = std::process::Command::new(base.get_program());
    command.env_clear();
    for (name, value) in base.get_envs() {
        if let Some(value) = value {
            command.env(name, value);
        }
    }
    if let Some(dir) = base.get_current_dir() {
        command.current_dir(dir);
    }
    command.stdin(std::process::Stdio::null());
    command
}

/// The model a harness starts on: its model option's current value, or the
/// older model state's.
fn current_model(answer: &Value) -> Option<String> {
    answer["stable"]["configOptions"]
        .as_array()
        .into_iter()
        .flatten()
        .find_map(|option| option["currentValue"].as_str())
        .or_else(|| answer["unstable"]["currentModelId"].as_str())
        .map(str::to_string)
}

/// The latest report in journal `lines` (`journalctl -o cat`, oldest first).
pub fn latest(lines: &str) -> Option<Capabilities> {
    lines
        .lines()
        .rev()
        .find_map(|line| line.strip_prefix(PREFIX))
        .and_then(|json| serde_json::from_str(json).ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_latest_report_in_the_journal_wins() {
        let lines = format!(
            "INFO started\n{PREFIX}{}\nINFO turn\n{PREFIX}{}\n",
            r#"{"key":"a","model":"opus","effortLevels":[]}"#,
            r#"{"key":"b","model":"opus","effortLevels":[{"value":"high","name":"High"}]}"#,
        );
        let found = latest(&lines).unwrap();
        assert_eq!(found.effort_levels[0]["value"], "high");
        assert!(latest("INFO nothing\n").is_none());
    }

    #[test]
    fn the_current_model_is_read_from_either_catalog() {
        let stable =
            serde_json::json!({"stable": {"configOptions": [{"currentValue": "default"}]}});
        assert_eq!(current_model(&stable).as_deref(), Some("default"));
        let unstable = serde_json::json!({"stable": {"configOptions": []}, "unstable": {"currentModelId": "m1"}});
        assert_eq!(current_model(&unstable).as_deref(), Some("m1"));
    }
}
