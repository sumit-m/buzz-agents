//! Each agent's profile (kind 0) on its relay: its name, a line about it, and
//! `is_agent`, so clients can find it by name when mentioning and show it as
//! an agent. buzz-acp publishes none, and a desktop client that would have
//! made one isn't involved on a server. Sent each time the agent's unit
//! starts, retried until the relay accepts it.

use std::time::Duration;

use anyhow::{Context, Result};
use buzz_ws_client::NostrWsConnection;
use nostr::{EventBuilder, Keys, Kind, Tag};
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
        Harness::Grok => "Grok",
        Harness::Opencode => "OpenCode",
        Harness::Mage => "mage image generation",
        Harness::Imagine => "Grok Imagine images and videos",
        Harness::GptImage => "OpenAI images (gpt-image)",
        Harness::Custom => "An agent",
    };
    match &agent.model {
        Some(model) => format!("{what} ({model}), on the server"),
        None => format!("{what}, on the server"),
    }
}

async fn publish(relay: &str, keys: &Keys, content: String, auth: Option<Tag>) -> Result<()> {
    let mut conn = NostrWsConnection::connect_authenticated(relay, keys, auth.as_ref())
        .await
        .context("connecting")?;
    let event = EventBuilder::new(Kind::Custom(0), content)
        .tags(auth)
        .sign_with_keys(keys)?;
    let ok = conn.send_event(event).await?;
    anyhow::ensure!(ok.accepted, "refused: {}", ok.message);
    Ok(())
}

/// Publishes the agent's profile, retrying with backoff until accepted.
pub fn spawn(config: &Config, agent: &Agent, key: &str) {
    let keys = match Keys::parse(key) {
        Ok(keys) => keys,
        Err(e) => {
            warn!("no profile: {e:#}");
            return;
        }
    };
    let relay = config.relay_for(agent).to_string();
    let content = profile_content(agent);
    // The owner's attestation, so clients show the agent as theirs.
    let auth = config
        .attestation_of(agent)
        .and_then(|tag| buzz_sdk::nip_oa::parse_auth_tag(&tag).ok());
    tokio::spawn(async move {
        let mut backoff = Duration::from_secs(2);
        loop {
            match publish(&relay, &keys, content.clone(), auth.clone()).await {
                Ok(()) => {
                    info!("profile published");
                    return;
                }
                Err(e) => warn!("profile not published: {e:#}"),
            }
            tokio::time::sleep(backoff).await;
            backoff = (backoff * 2).min(Duration::from_secs(300));
        }
    });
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
            relay = "wss://relay.example"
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
            relay = "wss://relay.example"
            "#,
        )
        .unwrap();
        let content: serde_json::Value = serde_json::from_str(&profile_content(&agent)).unwrap();
        assert_eq!(content["name"], "opus");
        assert_eq!(content["display_name"], "opus");
    }
}
