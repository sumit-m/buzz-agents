//! The status bot: an identity of its own that answers the owner's mentions
//! in chat with the agents' status, and restarts agents on request.

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use buzz_sdk::ThreadRef;
use buzz_ws_client::{NostrWsConnection, RelayMessage, WsClientError};
use nostr::{Event, EventId, Keys, ToBech32};
use serde_json::json;
use tracing::{info, warn};

use crate::config::Config;
use crate::units::{self, format_table, Selection};

const MEMBERS: &str = "status-members";
const MENTIONS: &str = "status-mentions";
const MEMBERSHIP: &str = "status-membership";
const KIND_GROUP_MEMBERS: u32 = 39002;
const KIND_MEMBER_ADDED: u32 = 44100;
const KIND_MEMBER_REMOVED: u32 = 44101;
/// The relay pings every 30 s or so; this much silence means a dead socket.
const QUIET_LIMIT: Duration = Duration::from_secs(120);
const SINCE_SKEW: u64 = 10;
const SEEN_LIMIT: usize = 256;

pub struct Bot {
    pub relay: String,
    pub owner: String,
    pub name: String,
    pub keys: Keys,
    pub config: Arc<Config>,
}

impl Bot {
    pub async fn run(self) {
        info!(
            "status bot `{}` is {}",
            self.name,
            self.keys.public_key().to_bech32().unwrap_or_default()
        );
        let mut since = now();
        let mut seen = VecDeque::new();
        let mut backoff = Duration::from_secs(1);
        let mut profile_sent = false;
        loop {
            let connected = SystemTime::now();
            match self.session(&mut since, &mut seen, &mut profile_sent).await {
                Ok(()) => {}
                Err(e) => warn!("status bot disconnected: {e:#}"),
            }
            if connected.elapsed().unwrap_or_default() > Duration::from_secs(60) {
                backoff = Duration::from_secs(1);
            }
            tokio::time::sleep(backoff).await;
            backoff = (backoff * 2).min(Duration::from_secs(120));
        }
    }

    async fn session(
        &self,
        since: &mut u64,
        seen: &mut VecDeque<EventId>,
        profile_sent: &mut bool,
    ) -> Result<()> {
        let mut conn = NostrWsConnection::connect_authenticated(&self.relay, &self.keys, None)
            .await
            .context("connecting")?;
        if !*profile_sent {
            let content = json!({
                "name": self.name,
                "display_name": self.name,
                "about": "Reports the server agents' status. Mention me with `status`, `restart <agent>` or `help`.",
                "is_agent": true,
            });
            let profile = nostr::EventBuilder::new(nostr::Kind::Custom(0), content.to_string())
                .sign_with_keys(&self.keys)?;
            let ok = conn.send_event(profile).await?;
            *profile_sent = ok.accepted;
            if !ok.accepted {
                warn!("profile refused: {}", ok.message);
            }
        }
        let me = self.keys.public_key().to_hex();
        let channels = self.member_channels(&mut conn, &me).await?;
        if !channels.is_empty() {
            let filter = json!({
                "kinds": [9],
                "#h": channels,
                "#p": [me],
                "since": since.saturating_sub(SINCE_SKEW),
            });
            conn.send_raw(&json!(["REQ", MENTIONS, filter])).await?;
        }
        let filter = json!({
            "kinds": [KIND_MEMBER_ADDED, KIND_MEMBER_REMOVED],
            "#p": [me],
            "since": now(),
        });
        conn.send_raw(&json!(["REQ", MEMBERSHIP, filter])).await?;
        info!(
            "status bot listening in {} channel(s) on {}",
            channels.len(),
            self.relay
        );
        loop {
            match conn.next_event(QUIET_LIMIT).await {
                Ok(RelayMessage::Event {
                    subscription_id,
                    event,
                }) if subscription_id == MEMBERSHIP => {
                    info!(
                        "status bot membership changed ({}); resubscribing",
                        event.kind
                    );
                    return Ok(());
                }
                Ok(RelayMessage::Event { event, .. }) => {
                    *since = (*since).max(event.created_at.as_secs());
                    if seen.contains(&event.id) {
                        continue;
                    }
                    seen.push_back(event.id);
                    if seen.len() > SEEN_LIMIT {
                        seen.pop_front();
                    }
                    if let Err(e) = self.answer(&mut conn, &event).await {
                        warn!("could not answer {}: {e:#}", event.id);
                    }
                }
                Ok(RelayMessage::Closed {
                    subscription_id,
                    message,
                }) if subscription_id != MEMBERS => {
                    anyhow::bail!("subscription {subscription_id} closed: {message}")
                }
                Ok(_) => {}
                Err(WsClientError::Timeout) => anyhow::bail!("no traffic for {QUIET_LIMIT:?}"),
                Err(e) => return Err(e.into()),
            }
        }
    }

    /// The channels the bot is a member of, from the relay's NIP-29 member
    /// lists.
    async fn member_channels(&self, conn: &mut NostrWsConnection, me: &str) -> Result<Vec<String>> {
        let filter = json!({ "kinds": [KIND_GROUP_MEMBERS], "#p": [me] });
        conn.send_raw(&json!(["REQ", MEMBERS, filter])).await?;
        let mut channels = Vec::new();
        loop {
            match conn.next_event(Duration::from_secs(15)).await? {
                RelayMessage::Event {
                    subscription_id,
                    event,
                } if subscription_id == MEMBERS => {
                    channels.extend(event.tags.iter().filter_map(|tag| match tag.as_slice() {
                        [name, value, ..] if name == "d" => Some(value.clone()),
                        _ => None,
                    }));
                }
                RelayMessage::Eose { subscription_id } if subscription_id == MEMBERS => break,
                RelayMessage::Closed {
                    subscription_id,
                    message,
                } if subscription_id == MEMBERS => anyhow::bail!("member query refused: {message}"),
                _ => {}
            }
        }
        conn.send_raw(&json!(["CLOSE", MEMBERS])).await?;
        channels.sort();
        channels.dedup();
        Ok(channels)
    }

    async fn answer(&self, conn: &mut NostrWsConnection, event: &Event) -> Result<()> {
        if event.pubkey.to_hex() != self.owner {
            return Ok(());
        }
        let Some(channel) = buzz_sdk::extract_channel_id(event) else {
            return Ok(());
        };
        let reply = match command(&event.content) {
            Command::Help => HELP.to_string(),
            Command::Status => match units::status(&self.config).await {
                Ok(statuses) => format_table(&statuses),
                Err(e) => format!("{e:#}"),
            },
            Command::Restart(selection) => match units::restart(&self.config, &selection).await {
                Ok(names) if names.is_empty() => "Nothing to restart.".into(),
                Ok(names) => format!("Restarting {}.", names.join(", ")),
                Err(e) => format!("{e:#}"),
            },
        };
        let thread = ThreadRef {
            root_event_id: thread_root(event),
            parent_event_id: event.id,
        };
        let message = buzz_sdk::build_message(
            channel,
            &reply,
            Some(&thread),
            &[&self.owner],
            false,
            &[],
            &[],
        )?
        .sign_with_keys(&self.keys)?;
        let ok = conn.send_event(message).await?;
        if !ok.accepted {
            warn!("reply refused: {}", ok.message);
        }
        Ok(())
    }
}

const HELP: &str = "`status`: every agent's state, uptime, restarts and memory.\n\
`restart <agent> [<agent>…]`, `restart all` or `restart changed` (agents whose binaries were updated).";

#[derive(Debug, PartialEq)]
enum Command {
    Status,
    Help,
    Restart(Selection),
}

/// The words after the mentions decide: `restart …`, `help`, else status.
fn command(content: &str) -> Command {
    let words: Vec<String> = content
        .split_whitespace()
        .filter(|w| !w.starts_with('@') && !w.starts_with("nostr:"))
        .map(|w| w.trim_matches(|c: char| !c.is_alphanumeric() && c != '-' && c != '_'))
        .filter(|w| !w.is_empty())
        .map(str::to_lowercase)
        .collect();
    match words.first().map(String::as_str) {
        Some("restart") => Command::Restart(match words.get(1).map(String::as_str) {
            Some("all") => Selection::All,
            Some("changed") | Some("updated") => Selection::Changed,
            _ => Selection::Names(words[1..].to_vec()),
        }),
        Some("help") => Command::Help,
        _ => Command::Status,
    }
}

fn thread_root(event: &Event) -> EventId {
    let e_tags: Vec<(&str, Option<&str>)> = event
        .tags
        .iter()
        .filter_map(|tag| match tag.as_slice() {
            [kind, id, rest @ ..] if kind == "e" => {
                Some((id.as_str(), rest.get(1).map(String::as_str)))
            }
            _ => None,
        })
        .collect();
    e_tags
        .iter()
        .find(|(_, marker)| *marker == Some("root"))
        .or_else(|| e_tags.iter().find(|(_, marker)| *marker == Some("reply")))
        .and_then(|(id, _)| EventId::from_hex(id).ok())
        .unwrap_or(event.id)
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commands_follow_the_mentions() {
        assert_eq!(command("@agents"), Command::Status);
        assert_eq!(command("nostr:npub1xyz status please"), Command::Status);
        assert_eq!(command("@agents help"), Command::Help);
        assert_eq!(
            command("@agents restart Claude, mage"),
            Command::Restart(Selection::Names(vec!["claude".into(), "mage".into()]))
        );
        assert_eq!(
            command("@agents restart all"),
            Command::Restart(Selection::All)
        );
        assert_eq!(
            command("@agents restart changed"),
            Command::Restart(Selection::Changed)
        );
    }

    #[test]
    fn replies_stay_in_the_thread() {
        let keys = Keys::generate();
        let root = EventId::all_zeros();
        let top = nostr::EventBuilder::new(nostr::Kind::Custom(9), "x")
            .sign_with_keys(&keys)
            .unwrap();
        assert_eq!(thread_root(&top), top.id);
        let nested = nostr::EventBuilder::new(nostr::Kind::Custom(9), "x")
            .tags([
                nostr::Tag::parse(["e", &root.to_hex(), "", "root"]).unwrap(),
                nostr::Tag::parse(["e", &top.id.to_hex(), "", "reply"]).unwrap(),
            ])
            .sign_with_keys(&keys)
            .unwrap();
        assert_eq!(thread_root(&nested), root);
        let direct = nostr::EventBuilder::new(nostr::Kind::Custom(9), "x")
            .tags([nostr::Tag::parse(["e", &top.id.to_hex(), "", "reply"]).unwrap()])
            .sign_with_keys(&keys)
            .unwrap();
        assert_eq!(thread_root(&direct), top.id);
    }
}
