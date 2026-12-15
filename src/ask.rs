//! A live ask: what a harness offers now (models, modes, a model's effort
//! levels), never kept, so a harness update shows at once. Only the sign-in
//! store's user can ask (it holds the login), so the root task unit runs
//! `buzz-acp models --json` as that user.

use std::path::Path;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use serde::Serialize;
use serde_json::Value;
use tokio::process::Command;

use crate::config::Config;
use crate::harnesses::{store_user, Preset};

const TIMEOUT: Duration = Duration::from_secs(120);

#[derive(Debug, Default, Serialize, PartialEq)]
pub struct Choice {
    pub value: String,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

#[derive(Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Offer {
    pub models: Vec<Choice>,
    /// The model it starts on.
    pub current: Option<String>,
    pub modes: Vec<Choice>,
    /// For the model asked about; empty otherwise.
    pub efforts: Vec<Choice>,
    pub preferred_mode: Option<String>,
    pub preferred_effort: Option<String>,
}

pub async fn ask(config: &Config, preset: &Preset, model: Option<&str>) -> Result<Offer> {
    let store = preset.store(&config.homes);
    let cwd = store.join("ask");
    // Everything the harness gets goes in its environment, never its
    // arguments: any user on the server can read a process's arguments, the
    // sign-in tokens among them. `-m` keeps this environment as it is.
    let mut command = Command::new("/usr/sbin/runuser");
    command
        .args(["-m", "-u", &store_user(preset), "--"])
        .env_clear()
        .env("HOME", &store)
        .env("USER", store_user(preset))
        .env("LANG", "C.UTF-8")
        .env(
            "BUZZ_ACP_AGENT_COMMAND",
            preset.expand_in(preset.command, &store, &config.homes),
        );
    for (var, value) in config.env.iter().map(|(k, v)| (k.as_str(), v.as_str())).chain(preset.env.iter().copied()) {
        command.env(var, Preset::expand(value, &store));
    }
    for (var, file) in preset.copy {
        let text = std::fs::read_to_string(store.join(file))
            .with_context(|| format!("{} isn't signed in", preset.title))?;
        command.env(var, text.trim());
    }
    command
        .arg(&config.buzz_acp)
        .args(["models", "--json"])
        .args(model.map(|m| ["--model", m]).into_iter().flatten())
        .current_dir(&cwd)
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true);
    ensure_dir(&cwd, preset)?;
    let output = tokio::time::timeout(TIMEOUT, command.output())
        .await
        .context("the harness didn't answer in time")?
        .context("running buzz-acp models")?;
    if !output.status.success() {
        bail!("{}", String::from_utf8_lossy(&output.stderr).trim());
    }
    let answer: Value =
        serde_json::from_slice(&output.stdout).context("reading buzz-acp models")?;
    Ok(offer(&answer, preset, model))
}

fn ensure_dir(dir: &Path, preset: &Preset) -> Result<()> {
    if dir.exists() {
        return Ok(());
    }
    std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    let user = nix::unistd::User::from_name(&store_user(preset))?
        .with_context(|| format!("no user {}", store_user(preset)))?;
    nix::unistd::chown(dir, Some(user.uid), Some(user.gid))?;
    Ok(())
}

fn choices(list: &Value) -> Vec<Choice> {
    list.as_array()
        .into_iter()
        .flatten()
        .filter_map(|item| {
            let value = ["value", "modelId", "id"]
                .iter()
                .find_map(|key| item[*key].as_str())?;
            Some(Choice {
                value: value.to_string(),
                name: item["name"].as_str().unwrap_or(value).to_string(),
                description: item["description"].as_str().map(str::to_string),
            })
        })
        .collect()
}

/// What buzz-acp reported, as the web app shows it.
pub fn offer(answer: &Value, preset: &Preset, model: Option<&str>) -> Offer {
    let stable = &answer["stable"];
    let options = stable["configOptions"].as_array().cloned().unwrap_or_default();
    let (models, current) = match options.first() {
        Some(option) => (
            choices(&option["options"]),
            option["currentValue"].as_str().map(str::to_string),
        ),
        None => (
            choices(&answer["unstable"]["availableModels"]),
            answer["unstable"]["currentModelId"]
                .as_str()
                .map(str::to_string),
        ),
    };
    let modes = choices(&stable["permissionModes"]);
    let efforts = choices(&stable["effortLevels"]);
    let (mode, effort) = preset.preferred(model.or(current.as_deref()));
    let offered = |list: &[Choice], want: Option<&str>| {
        want.filter(|w| list.iter().any(|c| c.value == *w))
            .map(str::to_string)
    };
    Offer {
        preferred_mode: offered(&modes, mode),
        preferred_effort: offered(&efforts, effort),
        models,
        current,
        modes,
        efforts,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_answer_becomes_an_offer_with_the_preferred_picks() {
        let answer = serde_json::json!({
            "stable": {
                "configOptions": [{"category": "model", "currentValue": "default",
                    "options": [{"value": "default", "name": "Default"}, {"value": "opus", "name": "Opus"}]}],
                "permissionModes": [{"value": "auto", "name": "Auto"}, {"value": "plan", "name": "Plan"}],
                "effortLevels": [{"value": "low", "name": "Low"}, {"value": "high", "name": "High"}]
            }
        });
        let claude = crate::harnesses::find("claude").unwrap();
        let offer = offer(&answer, claude, Some("opus"));
        assert_eq!(offer.models.len(), 2);
        assert_eq!(offer.current.as_deref(), Some("default"));
        assert_eq!(offer.preferred_mode.as_deref(), Some("auto"));
        assert_eq!(offer.preferred_effort.as_deref(), Some("high"));
        // A preference the harness doesn't offer is left to its default.
        let none = offer_without(&answer, "effortLevels");
        assert_eq!(super::offer(&none, claude, None).preferred_effort, None);
    }

    fn offer_without(answer: &Value, key: &str) -> Value {
        let mut answer = answer.clone();
        answer["stable"][key] = Value::Array(vec![]);
        answer
    }

    #[test]
    fn older_adapters_report_models_in_the_model_state() {
        let answer = serde_json::json!({
            "stable": {"configOptions": []},
            "unstable": {"currentModelId": "grok-4.7", "availableModels": [{"modelId": "grok-4.7", "name": "Grok 4.7"}]}
        });
        let offer = offer(&answer, crate::harnesses::find("grok").unwrap(), None);
        assert_eq!(offer.models[0].value, "grok-4.7");
        assert_eq!(offer.current.as_deref(), Some("grok-4.7"));
    }
}
