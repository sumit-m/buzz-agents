//! What the owner sets for an agent in the web app's profile, kept beside its
//! instructions (`<agent>.settings.json`, written by the API) and laid over
//! `agents.toml` when `run` starts it: who may instruct it, how its
//! conversations are scoped, how many sessions run at once, and its effort.
//! A setting the owner never saved keeps the config's.

use std::path::Path;

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};

use crate::config::{Agent, Config};

#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Settings {
    /// `owner-only`, `allowlist` or `anyone` (buzz-acp's `--respond-to`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub respond_to: Option<String>,
    /// Hex public keys `allowlist` admits besides the owner.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allowlist: Option<Vec<String>>,
    /// `channel` (one conversation per channel) or `thread`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_policy: Option<String>,
    /// Sessions at once, 1–32.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parallel: Option<u32>,
    /// An effort level the agent advertises; empty for its own default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
}

const RESPOND_TO: [&str; 3] = ["owner-only", "allowlist", "anyone"];
const SESSION_POLICY: [&str; 2] = ["channel", "thread"];

impl Settings {
    pub fn validate(&self) -> Result<()> {
        if let Some(mode) = &self.respond_to {
            if !RESPOND_TO.contains(&mode.as_str()) {
                bail!("unknown respondTo `{mode}`");
            }
        }
        if let Some(keys) = &self.allowlist {
            if keys.len() > 200 {
                bail!("allowlist holds at most 200 people");
            }
            if let Some(key) = keys.iter().find(|key| !is_hex_key(key)) {
                bail!("allowlist entry `{key}` isn't a hex public key");
            }
        }
        if let Some(policy) = &self.session_policy {
            if !SESSION_POLICY.contains(&policy.as_str()) {
                bail!("unknown sessionPolicy `{policy}`");
            }
        }
        if let Some(parallel) = self.parallel {
            if !(1..=32).contains(&parallel) {
                bail!("parallel must be 1–32");
            }
        }
        if let Some(effort) = &self.effort {
            if effort.len() > 64
                || !effort
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
            {
                bail!("effort `{effort}` isn't a level");
            }
        }
        Ok(())
    }

    /// The agent's saved settings; none when the owner never saved any.
    pub fn of(config: &Config, agent: &Agent) -> Result<Self> {
        read(&config.settings_of(agent))
    }
}

fn read(path: &Path) -> Result<Settings> {
    match std::fs::read_to_string(path) {
        Ok(text) => {
            serde_json::from_str(&text).with_context(|| format!("reading {}", path.display()))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Settings::default()),
        Err(e) => Err(anyhow::Error::from(e).context(format!("reading {}", path.display()))),
    }
}

fn is_hex_key(key: &str) -> bool {
    key.len() == 64
        && key
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

/// `env` as the agent's `run` sets it: the agent's own over the config's.
pub fn env_of<'a>(config: &'a Config, agent: &'a Agent, name: &str) -> Option<&'a str> {
    agent
        .env
        .get(name)
        .or_else(|| config.env.get(name))
        .map(String::as_str)
}

/// What the agent runs with: the owner's settings over `agents.toml`.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Effective {
    pub respond_to: String,
    pub allowlist: Vec<String>,
    pub session_policy: String,
    pub parallel: u32,
    /// None: the agent's own default.
    pub effort: Option<String>,
}

pub fn effective(config: &Config, agent: &Agent, saved: &Settings) -> Effective {
    let env = |name| env_of(config, agent, name);
    Effective {
        respond_to: saved
            .respond_to
            .clone()
            .or_else(|| env("BUZZ_ACP_RESPOND_TO").map(str::to_string))
            .unwrap_or_else(|| "owner-only".into()),
        allowlist: saved.allowlist.clone().unwrap_or_else(|| {
            env("BUZZ_ACP_RESPOND_TO_ALLOWLIST")
                .map(|list| {
                    list.split(',')
                        .map(str::trim)
                        .filter(|key| !key.is_empty())
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default()
        }),
        session_policy: saved
            .session_policy
            .clone()
            .or_else(|| env("BUZZ_ACP_SESSION_POLICY").map(str::to_string))
            .unwrap_or_else(|| "channel".into()),
        parallel: saved
            .parallel
            .or_else(|| env("BUZZ_ACP_AGENTS").and_then(|n| n.parse().ok()))
            .unwrap_or(1),
        effort: match &saved.effort {
            Some(level) if level.is_empty() => None,
            Some(level) => Some(level.clone()),
            None => agent
                .effort
                .clone()
                .or_else(|| env("BUZZ_ACP_EFFORT").map(str::to_string)),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_what_buzz_acp_would_refuse() {
        let ok = Settings {
            respond_to: Some("allowlist".into()),
            allowlist: Some(vec!["a".repeat(64)]),
            session_policy: Some("thread".into()),
            parallel: Some(4),
            effort: Some("xhigh".into()),
        };
        assert!(ok.validate().is_ok());
        for bad in [
            Settings {
                respond_to: Some("nobody".into()),
                ..Default::default()
            },
            Settings {
                allowlist: Some(vec!["A".repeat(64)]),
                ..Default::default()
            },
            Settings {
                session_policy: Some("dm".into()),
                ..Default::default()
            },
            Settings {
                parallel: Some(0),
                ..Default::default()
            },
            Settings {
                effort: Some("high; rm".into()),
                ..Default::default()
            },
        ] {
            assert!(bad.validate().is_err(), "{bad:?}");
        }
    }
}
