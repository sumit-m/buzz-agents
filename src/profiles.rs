//! Each agent's profile (kind 0) on its relay: its name, a line about it, and
//! `is_agent`, so clients can find it by name when mentioning and show it as
//! an agent. buzz-acp publishes none, and a desktop client that would have
//! made one isn't involved on a server. Sent once per supervisor start,
//! retried until the relay accepts it.

use std::time::Duration;

use anyhow::{Context, Result};
use buzz_ws_client::NostrWsConnection;
use nostr::{EventBuilder, Keys, Kind};
use serde_json::json;
use tracing::{info, warn};

use crate::config::{Agent, Config, Harness};

pub fn profile_content(agent: &Agent) -> String {
    let display = agent.shown_name();
    let about = agent.about.clone().unwrap_or_else(|| default_about(agent));
    json!({
        "name": display,
        "display_name": display,
        "about": about,
        "is_agent": true,
    })
    .to_string()
}

fn default_about(agent: &Agent) -> String {
    let what = match agent.harness {
        Harness::Claude => "Claude Code",
        Harness::Codex => "Codex",
        Harness::Mage => "mage image generation",
        Harness::Imagine => "Grok Imagine images and videos",
        Harness::Custom => "An agent",
    };
    match &agent.model {
        Some(model) => format!("{what} ({model}), on the server"),
        None => format!("{what}, on the server"),
    }
}

async fn publish(relay: &str, keys: &Keys, content: String) -> Result<()> {
    let mut conn = NostrWsConnection::connect_authenticated(relay, keys, None)
        .await
        .context("connecting")?;
    let event = EventBuilder::new(Kind::Custom(0), content).sign_with_keys(keys)?;
    let ok = conn.send_event(event).await?;
    anyhow::ensure!(ok.accepted, "refused: {}", ok.message);
    Ok(())
}

/// Publishes every agent's profile, each retrying with backoff until accepted.
pub fn spawn_all(config: &Config) {
    for agent in &config.agents {
        let keys = match config
            .read_secret(&agent.key_name())
            .and_then(|key| Keys::parse(&key).map_err(Into::into))
        {
            Ok(keys) => keys,
            Err(e) => {
                warn!("[{}] no profile: {e:#}", agent.name);
                continue;
            }
        };
        let relay = config.relay_for(agent).to_string();
        let name = agent.name.clone();
        let content = profile_content(agent);
        tokio::spawn(async move {
            let mut backoff = Duration::from_secs(2);
            loop {
                match publish(&relay, &keys, content.clone()).await {
                    Ok(()) => {
                        info!("[{name}] profile published");
                        return;
                    }
                    Err(e) => warn!("[{name}] profile not published: {e:#}"),
                }
                tokio::time::sleep(backoff).await;
                backoff = (backoff * 2).min(Duration::from_secs(300));
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_profile_names_the_agent_and_marks_it_as_one() {
        let agent: Agent = toml::from_str(
            r#"
            name = "mage"
            harness = "mage"
            workspace = "/tmp/mage"
            "#,
        )
        .unwrap();
        let content: serde_json::Value = serde_json::from_str(&profile_content(&agent)).unwrap();
        assert_eq!(content["name"], "mage");
        assert_eq!(content["display_name"], "mage");
        assert_eq!(content["is_agent"], true);
        assert_eq!(content["about"], "mage image generation, on the server");
    }

    #[test]
    fn a_second_community_copy_is_named_as_shown() {
        let agent: Agent = toml::from_str(
            r#"
            name = "opus-c2"
            display_name = "opus"
            harness = "claude"
            workspace = "/tmp/opus-c2"
            "#,
        )
        .unwrap();
        let content: serde_json::Value = serde_json::from_str(&profile_content(&agent)).unwrap();
        assert_eq!(content["name"], "opus");
        assert_eq!(content["display_name"], "opus");
    }
}
