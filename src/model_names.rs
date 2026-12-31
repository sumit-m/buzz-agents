//! What each harness calls its models ("Opus 5.6" for `opus`), for the line
//! about an agent. An alias moves with the harness, so the names are kept from
//! each live ask and the collector asks again every day. Public, beside
//! agents.toml: every agent reads its own for its profile.

use std::collections::BTreeMap;
use std::path::PathBuf;

use anyhow::Result;

use crate::ask::Choice;
use crate::config::{Agent, Config};
use crate::dashboard::server::{read_json, write_json};
use crate::harnesses::Preset;

/// By the harness's id, then the model's.
type Names = BTreeMap<String, BTreeMap<String, String>>;

fn file(config: &Config) -> PathBuf {
    config.auth.with_file_name("model-names.json")
}

pub fn keep(config: &Config, preset: &Preset, models: &[Choice]) -> Result<()> {
    if models.is_empty() {
        return Ok(());
    }
    let mut names: Names = read_json(&file(config)).unwrap_or_default();
    let offered = models.iter().map(|m| (m.value.clone(), shown(m))).collect();
    if names.get(preset.id) == Some(&offered) {
        return Ok(());
    }
    names.insert(preset.id.to_string(), offered);
    write_json(&file(config), &names, 0o644)
}

/// `agent`'s model as its harness calls it, or its id until that is known.
pub fn of(config: &Config, agent: &Agent) -> Option<String> {
    let model = agent.model.as_deref()?;
    Some(known(config, agent).unwrap_or_else(|| model.to_string()))
}

fn known(config: &Config, agent: &Agent) -> Option<String> {
    let names: Names = read_json(&file(config))?;
    names
        .get(agent.preset()?.id)?
        .get(agent.model.as_deref()?)
        .cloned()
}

/// The presets of the configured agents with a model, and whether one of
/// those models has no name yet.
pub fn wanted(config: &Config) -> (Vec<&'static Preset>, bool) {
    let mut presets: Vec<&'static Preset> = Vec::new();
    let mut unnamed = false;
    for agent in config.agents.iter().filter(|a| a.model.is_some()) {
        let Some(preset) = agent.preset().filter(|p| p.models) else {
            continue;
        };
        unnamed |= known(config, agent).is_none();
        if presets.iter().all(|p| p.id != preset.id) {
            presets.push(preset);
        }
    }
    (presets, unnamed)
}

fn shown(model: &Choice) -> String {
    // Claude's `default` says which model it is only in its description.
    if model.value == "default" {
        if let Some(text) = &model.description {
            return text.split(" · ").next().unwrap_or(text).to_string();
        }
    }
    // OpenCode puts its own provider first ("OpenCode Go / Kimi K3").
    let name = model.name.rsplit(" / ").next().unwrap_or(&model.name);
    // Codex leaves out the GPT ("6.2 Sol").
    if model.value.starts_with("gpt-") && name.starts_with(|c: char| c.is_ascii_digit()) {
        return format!("GPT-{name}");
    }
    name.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn models_go_by_the_name_their_harness_gives_them() {
        let base = tempfile::tempdir().unwrap();
        let mut config = crate::config::tests::parse(
            "[[agent]]\nname = \"opus\"\nharness = \"claude\"\nmodel = \"opus\"\n\
             [[agent]]\nname = \"sol\"\nharness = \"codex\"\nmodel = \"gpt-6.2-sol\"\n\
             [[agent]]\nname = \"kimi\"\nharness = \"opencode\"\nmodel = \"opencode-go/kimi-k3\"\n\
             [[agent]]\nname = \"any\"\nharness = \"claude\"\nmodel = \"default\"",
        )
        .unwrap();
        config.auth = base.path().join("auth");
        let name = |agent: &str| of(&config, config.agent(agent).unwrap()).unwrap();
        assert_eq!(name("opus"), "opus");
        assert!(wanted(&config).1);

        let model = |value: &str, name: &str, description: Option<&str>| Choice {
            value: value.into(),
            name: name.into(),
            description: description.map(str::to_string),
        };
        for (harness, models) in [
            (
                "claude",
                vec![
                    model("opus", "Opus 5.6", None),
                    model("default", "Default (recommended)", Some("Sonnet 5.6 · Fast")),
                ],
            ),
            ("codex", vec![model("gpt-6.2-sol", "6.2 Sol", None)]),
            (
                "opencode",
                vec![model("opencode-go/kimi-k3", "OpenCode Go / Kimi K3", None)],
            ),
        ] {
            keep(&config, crate::harnesses::find(harness).unwrap(), &models).unwrap();
        }
        assert_eq!(
            ["opus", "sol", "kimi", "any"].map(name),
            ["Opus 5.6", "GPT-6.2 Sol", "Kimi K3", "Sonnet 5.6"]
        );
        assert!(!wanted(&config).1);
    }
}
