//! Agents' tokens and cost from buzz-acp's turn records (kind 44200, NIP-AM).
//! Each is NIP-44 encrypted between the agent's key and its owner's, so the
//! collector, which can read the agents' keys, decrypts them with the agent's.
//! A harness's own cost is kept as reported; turns without one (Grok, and
//! OpenCode Go, which reports $0 as it is in the subscription) keep their
//! tokens by model for the dashboard to price. A $0 turn without tokens is a
//! free one (mage in unlimited mode), kept as $0.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

pub const WINDOW_SECS: u64 = 30 * 86_400;

/// One turn, as the collector keeps it between runs.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Turn {
    pub agent: String,
    /// The community it was in: one key may be an agent in several, and each
    /// community's dashboard counts only its own turns.
    #[serde(default)]
    pub host: String,
    pub at: u64,
    pub model: Option<String>,
    #[serde(flatten)]
    pub tokens: Tokens,
    /// USD the harness reported; none when it reported none, or $0 for
    /// tokens (priced from them instead).
    pub cost: Option<f64>,
}

/// Token counts; `input` without the cache reads and writes.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Tokens {
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_write: u64,
}

impl Tokens {
    fn add(&mut self, other: &Tokens) {
        self.input += other.input;
        self.output += other.output;
        self.cache_read += other.cache_read;
        self.cache_write += other.cache_write;
    }
}

/// An agent's use over one window.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Usage {
    #[serde(flatten)]
    pub tokens: Tokens,
    /// USD the harness reported for its turns.
    pub cost: f64,
    /// Whether any turn reported a cost, so $0 means free rather than unknown.
    #[serde(default)]
    pub cost_reported: bool,
    /// Tokens of turns without a reported cost, by model, for the dashboard
    /// to price at list prices.
    pub unpriced: BTreeMap<String, Tokens>,
    pub images: u64,
    pub videos: u64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Payload {
    model: Option<String>,
    turn: Option<Counts>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Counts {
    input_tokens: Option<u64>,
    output_tokens: Option<u64>,
    cost_usd: Option<f64>,
    cache_read_tokens: Option<u64>,
    cache_write_tokens: Option<u64>,
}

/// The turn a decrypted record describes; none without per-turn counts.
/// NIP-AM's input counts the cache reads and writes.
pub fn parse(agent: &str, at: u64, payload: &str) -> Option<Turn> {
    let payload: Payload = serde_json::from_str(payload).ok()?;
    let counts = payload.turn?;
    let cache_read = counts.cache_read_tokens.unwrap_or(0);
    let cache_write = counts.cache_write_tokens.unwrap_or(0);
    let tokens = Tokens {
        input: counts
            .input_tokens
            .unwrap_or(0)
            .saturating_sub(cache_read + cache_write),
        output: counts.output_tokens.unwrap_or(0),
        cache_read,
        cache_write,
    };
    let free = tokens == Tokens::default();
    Some(Turn {
        agent: agent.to_string(),
        host: String::new(),
        at,
        model: payload.model,
        cost: counts
            .cost_usd
            .filter(|usd| usd.is_finite() && (*usd > 0.0 || (*usd == 0.0 && free))),
        tokens,
    })
}

/// A record's content, with the agent's secret key and the owner's key.
pub fn decrypt(secret: &nostr::SecretKey, owner: &str, content: &str) -> Option<String> {
    let owner = nostr::PublicKey::from_hex(owner).ok()?;
    nostr::nips::nip44::decrypt(secret, &owner, content).ok()
}

/// `agent`'s last 30 days and the 30 before, as of `now`. A turn without a
/// model takes the agent's configured one, without a provider prefix
/// (`opencode-go/kimi-k3` is `kimi-k3`).
pub fn windows<'a>(
    turns: impl IntoIterator<Item = &'a Turn>,
    agent: &str,
    model: Option<&str>,
    now: u64,
) -> (Usage, Usage) {
    let (mut recent, mut before) = (Usage::default(), Usage::default());
    for turn in turns.into_iter().filter(|t| t.agent == agent) {
        let age = now.saturating_sub(turn.at);
        let usage = match age {
            a if a < WINDOW_SECS => &mut recent,
            a if a < 2 * WINDOW_SECS => &mut before,
            _ => continue,
        };
        if turn.cost.is_none() && turn.tokens == Tokens::default() {
            continue;
        }
        usage.tokens.add(&turn.tokens);
        match turn.cost {
            Some(usd) => {
                usage.cost += usd;
                usage.cost_reported = true;
            }
            None => {
                let name = turn.model.as_deref().or(model).unwrap_or_default();
                let name = name.rsplit('/').next().unwrap_or(name).to_string();
                usage.unpriced.entry(name).or_default().add(&turn.tokens);
            }
        }
    }
    (recent, before)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn records_sum_into_windows_with_reported_and_unpriced_cost() {
        let day = 86_400;
        let now = 100 * day;
        // Claude reports its cost; OpenCode Go reports $0, so it's priced.
        let claude = r#"{"harness":"claude-agent-acp","model":null,"turn":{"inputTokens":71137,
            "outputTokens":172,"totalTokens":null,"costUsd":0.1,"cacheReadTokens":47284,
            "cacheWriteTokens":20000},"deltaReliable":true}"#;
        let opencode = r#"{"harness":"opencode","model":null,"turn":{"inputTokens":21372,
            "outputTokens":529,"totalTokens":21901,"costUsd":0,"cacheReadTokens":10240},
            "deltaReliable":true}"#;
        let first = r#"{"harness":"goose","turn":null,"deltaReliable":false}"#;
        let turns = [
            parse("a", now - day, claude).unwrap(),
            parse("b", now - day, opencode).unwrap(),
            parse("b", now - 40 * day, opencode).unwrap(),
            parse("b", now - 70 * day, opencode).unwrap(),
        ];
        assert!(parse("b", now, first).is_none());
        assert_eq!(turns[0].tokens.input, 3853);
        assert_eq!(turns[0].cost, Some(0.1));
        assert_eq!(turns[1].cost, None);

        let (recent, before) = windows(&turns, "b", Some("opencode-go/kimi-k3"), now);
        let kimi = Tokens {
            input: 11132,
            output: 529,
            cache_read: 10240,
            cache_write: 0,
        };
        assert_eq!(recent.tokens, kimi);
        assert_eq!(recent.cost, 0.0);
        assert_eq!(recent.unpriced.get("kimi-k3"), Some(&kimi));
        assert_eq!(before.tokens, kimi, "70 days ago is outside both");
        assert!(!recent.cost_reported);
        let (claude, _) = windows(&turns, "a", Some("opus"), now);
        assert_eq!(claude.cost, 0.1);
        assert!(claude.unpriced.is_empty());

        // mage reports $0 without tokens: free, not unknown.
        let mage = r#"{"harness":"mage-agent","model":null,"turn":{"inputTokens":null,
            "outputTokens":null,"totalTokens":null,"costUsd":0},"deltaReliable":true}"#;
        let mage = [parse("m", now - day, mage).unwrap()];
        let (recent, _) = windows(&mage, "m", None, now);
        assert_eq!((recent.cost, recent.cost_reported), (0.0, true));
    }

    #[test]
    fn a_record_decrypts_with_the_agent_key_and_owner() {
        let (agent, owner) = (nostr::Keys::generate(), nostr::Keys::generate());
        let content = nostr::nips::nip44::encrypt(
            agent.secret_key(),
            &owner.public_key(),
            "{}",
            nostr::nips::nip44::Version::V2,
        )
        .unwrap();
        assert_eq!(
            decrypt(agent.secret_key(), &owner.public_key().to_hex(), &content).as_deref(),
            Some("{}")
        );
    }
}
