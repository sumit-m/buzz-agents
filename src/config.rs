use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use serde::Deserialize;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub relay: String,
    pub owner: String,
    #[serde(default = "default_buzz_acp")]
    pub buzz_acp: PathBuf,
    pub secrets: PathBuf,
    pub control_socket: Option<PathBuf>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    pub status: Option<StatusBot>,
    #[serde(rename = "agent", default)]
    pub agents: Vec<Agent>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StatusBot {
    #[serde(default = "default_status_key")]
    pub key: String,
    #[serde(default = "default_status_name")]
    pub name: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Harness {
    Claude,
    Codex,
    Mage,
    Imagine,
    Custom,
}

impl Harness {
    fn default_command(self) -> Option<&'static str> {
        match self {
            Harness::Claude => Some("claude-agent-acp"),
            Harness::Codex => Some("codex-acp"),
            Harness::Mage => Some("mage-agent"),
            Harness::Imagine => Some("imagine-agent"),
            Harness::Custom => None,
        }
    }

    /// Coding harnesses ask before acting; buzz-acp has no one to ask, so any
    /// mode that still asks leaves the agent silent.
    fn takes_permission_mode(self) -> bool {
        matches!(self, Harness::Claude | Harness::Codex)
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Agent {
    pub name: String,
    pub harness: Harness,
    /// Shown in clients; `name` when unset. The profile also carries `about`.
    pub display_name: Option<String>,
    /// The community this agent works in, as its relay's WebSocket URL; the
    /// config's `relay` when unset. One key may serve several communities as
    /// separate agents, one per relay.
    pub relay: Option<String>,
    pub about: Option<String>,
    pub command: Option<String>,
    pub workspace: PathBuf,
    pub key: Option<String>,
    pub model: Option<String>,
    pub permission_mode: Option<String>,
    pub memory_max: Option<String>,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// Environment variable name → secret file name.
    #[serde(default)]
    pub secrets: BTreeMap<String, String>,
    /// Extra binaries whose update should restart this agent.
    #[serde(default)]
    pub watch: Vec<PathBuf>,
}

fn default_buzz_acp() -> PathBuf {
    "buzz-acp".into()
}

fn default_status_key() -> String {
    "status.key".into()
}

fn default_status_name() -> String {
    "agents".into()
}

const PERMISSIVE_MODES: [&str; 2] = ["auto", "bypassPermissions"];

impl Config {
    pub fn load(path: &Path) -> Result<Self> {
        let text =
            std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        let mut config: Config =
            toml::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
        config.expand();
        config.validate()?;
        Ok(config)
    }

    fn expand(&mut self) {
        self.buzz_acp = expand_home(&self.buzz_acp);
        self.secrets = expand_home(&self.secrets);
        self.control_socket = self.control_socket.as_deref().map(expand_home);
        for value in self.env.values_mut() {
            *value = expand_home_str(value);
        }
        for agent in &mut self.agents {
            agent.workspace = expand_home(&agent.workspace);
            agent.command = agent.command.as_deref().map(expand_home_str);
            for value in agent.env.values_mut() {
                *value = expand_home_str(value);
            }
            agent.watch = agent.watch.iter().map(|p| expand_home(p)).collect();
        }
    }

    fn validate(&self) -> Result<()> {
        if !is_relay_url(&self.relay) {
            bail!("relay must be a ws:// or wss:// URL");
        }
        check_hex_pubkey(&self.owner).context("owner")?;
        let mut names = std::collections::BTreeSet::new();
        for agent in &self.agents {
            if agent.name.is_empty()
                || !agent
                    .name
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
            {
                bail!("agent name `{}`: use letters, digits, - and _", agent.name);
            }
            if !names.insert(agent.name.as_str()) {
                bail!("agent `{}` is listed twice", agent.name);
            }
            if agent
                .relay
                .as_deref()
                .is_some_and(|relay| !is_relay_url(relay))
            {
                bail!(
                    "agent `{}`: relay must be a ws:// or wss:// URL",
                    agent.name
                );
            }
            if agent.harness == Harness::Custom && agent.command.is_none() {
                bail!("agent `{}`: a custom harness needs `command`", agent.name);
            }
            if agent.permission_mode.is_some() && !agent.harness.takes_permission_mode() {
                bail!(
                    "agent `{}`: permission_mode applies to claude and codex only",
                    agent.name
                );
            }
            if let Some(max) = &agent.memory_max {
                parse_size(max).with_context(|| format!("agent `{}` memory_max", agent.name))?;
            }
            for var in agent.env.keys().chain(agent.secrets.keys()) {
                if var == "BUZZ_PRIVATE_KEY" {
                    bail!("agent `{}`: the key comes from `key`, not env", agent.name);
                }
            }
        }
        Ok(())
    }

    /// The relay `agent` connects and publishes to.
    pub fn relay_for<'a>(&'a self, agent: &'a Agent) -> &'a str {
        agent.relay.as_deref().unwrap_or(&self.relay)
    }

    #[cfg(test)]
    pub fn agent(&self, name: &str) -> Option<&Agent> {
        self.agents.iter().find(|a| a.name == name)
    }

    /// A secret file's contents. systemd credentials win over the secrets
    /// folder, and a folder file anyone else can read is refused.
    pub fn read_secret(&self, name: &str) -> Result<String> {
        if name.contains('/') || name.starts_with('.') {
            bail!("secret name `{name}` must be a plain file name");
        }
        if let Some(dir) = std::env::var_os("CREDENTIALS_DIRECTORY") {
            let path = Path::new(&dir).join(name);
            if path.exists() {
                return read_trimmed(&path);
            }
        }
        let path = self.secrets.join(name);
        let mode = std::fs::metadata(&path)
            .with_context(|| format!("secret {}", path.display()))?
            .permissions()
            .mode();
        if mode & 0o077 != 0 {
            bail!(
                "secret {} is readable by others (mode {:o}); chmod 600 it",
                path.display(),
                mode & 0o777
            );
        }
        read_trimmed(&path)
    }
}

impl Agent {
    pub fn command(&self) -> String {
        self.command
            .clone()
            .or_else(|| self.harness.default_command().map(str::to_string))
            .unwrap_or_default()
    }

    pub fn shown_name(&self) -> &str {
        self.display_name.as_deref().unwrap_or(&self.name)
    }

    pub fn key_name(&self) -> String {
        self.key
            .clone()
            .unwrap_or_else(|| format!("{}.key", self.name))
    }

    pub fn permission_mode(&self) -> Option<&str> {
        if !self.harness.takes_permission_mode() {
            return None;
        }
        Some(self.permission_mode.as_deref().unwrap_or("auto"))
    }

    /// Why this agent may go silent, if its permission mode still asks.
    pub fn permission_warning(&self) -> Option<String> {
        let mode = self.permission_mode()?;
        (!PERMISSIVE_MODES.contains(&mode)).then(|| {
            format!(
                "agent `{}` uses permission mode `{mode}`: tool calls that need approval are refused",
                self.name
            )
        })
    }

    pub fn memory_max_bytes(&self) -> Option<u64> {
        self.memory_max.as_deref().and_then(|s| parse_size(s).ok())
    }
}

fn read_trimmed(path: &Path) -> Result<String> {
    let text =
        std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    let text = text.trim().to_string();
    if text.is_empty() {
        bail!("{} is empty", path.display());
    }
    Ok(text)
}

fn is_relay_url(value: &str) -> bool {
    value.starts_with("wss://") || value.starts_with("ws://")
}

pub fn check_hex_pubkey(value: &str) -> Result<()> {
    if value.len() != 64 || !value.chars().all(|c| c.is_ascii_hexdigit()) {
        bail!("expected a 64-character hex public key");
    }
    Ok(())
}

pub fn parse_size(value: &str) -> Result<u64> {
    let value = value.trim();
    let (digits, unit) = value.split_at(
        value
            .find(|c: char| !c.is_ascii_digit())
            .unwrap_or(value.len()),
    );
    let number: u64 = digits
        .parse()
        .context("expected a size such as 512M or 4G")?;
    let factor: u64 = match unit.to_ascii_uppercase().as_str() {
        "" => 1,
        "K" => 1 << 10,
        "M" => 1 << 20,
        "G" => 1 << 30,
        _ => bail!("unknown size unit `{unit}`; use K, M or G"),
    };
    Ok(number * factor)
}

fn expand_home(path: &Path) -> PathBuf {
    PathBuf::from(expand_home_str(&path.to_string_lossy()))
}

fn expand_home_str(value: &str) -> String {
    match (value.strip_prefix("~/"), std::env::var("HOME")) {
        (Some(rest), Ok(home)) => format!("{home}/{rest}"),
        _ => value.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const OWNER: &str = "abababababababababababababababababababababababababababababababab";

    fn parse(extra: &str) -> Result<Config> {
        let mut config: Config = toml::from_str(&format!(
            "relay = \"wss://relay.example\"\nowner = \"{OWNER}\"\nsecrets = \"/s\"\n{extra}"
        ))?;
        config.expand();
        config.validate()?;
        Ok(config)
    }

    #[test]
    fn coding_agents_default_to_auto() {
        let config = parse(
            "[[agent]]\nname = \"claude\"\nharness = \"claude\"\nworkspace = \"/w\"\n\
             [[agent]]\nname = \"mage\"\nharness = \"mage\"\nworkspace = \"/m\"",
        )
        .unwrap();
        let claude = config.agent("claude").unwrap();
        assert_eq!(claude.permission_mode(), Some("auto"));
        assert_eq!(claude.permission_warning(), None);
        assert_eq!(claude.command(), "claude-agent-acp");
        assert_eq!(config.agent("mage").unwrap().permission_mode(), None);
    }

    #[test]
    fn an_agent_may_work_in_another_community() {
        let config = parse(
            "[[agent]]\nname = \"opus\"\nharness = \"claude\"\nworkspace = \"/w\"\n\
             [[agent]]\nname = \"opus-c2\"\nharness = \"claude\"\nworkspace = \"/w2\"\n\
             relay = \"wss://other.example\"\nkey = \"opus.key\"",
        )
        .unwrap();
        assert_eq!(
            config.relay_for(config.agent("opus").unwrap()),
            "wss://relay.example"
        );
        assert_eq!(
            config.relay_for(config.agent("opus-c2").unwrap()),
            "wss://other.example"
        );
    }

    #[test]
    fn asking_modes_are_flagged() {
        let config = parse(
            "[[agent]]\nname = \"c\"\nharness = \"claude\"\nworkspace = \"/w\"\npermission_mode = \"default\"",
        )
        .unwrap();
        assert!(config.agents[0].permission_warning().is_some());
    }

    #[test]
    fn rejects_bad_agents() {
        for agent in [
            "name = \"a b\"\nharness = \"mage\"\nworkspace = \"/w\"",
            "name = \"a\"\nharness = \"custom\"\nworkspace = \"/w\"",
            "name = \"a\"\nharness = \"mage\"\nworkspace = \"/w\"\npermission_mode = \"auto\"",
            "name = \"a\"\nharness = \"mage\"\nworkspace = \"/w\"\nmemory_max = \"lots\"",
            "name = \"a\"\nharness = \"mage\"\nworkspace = \"/w\"\nenv = { BUZZ_PRIVATE_KEY = \"x\" }",
            "name = \"a\"\nharness = \"mage\"\nworkspace = \"/w\"\nrelay = \"https://x.example\"",
        ] {
            assert!(parse(&format!("[[agent]]\n{agent}")).is_err(), "{agent}");
        }
        assert!(parse(
            "[[agent]]\nname = \"a\"\nharness = \"mage\"\nworkspace = \"/w\"\n\
             [[agent]]\nname = \"a\"\nharness = \"mage\"\nworkspace = \"/w\""
        )
        .is_err());
    }

    #[test]
    fn sizes() {
        assert_eq!(parse_size("512M").unwrap(), 512 << 20);
        assert_eq!(parse_size("4g").unwrap(), 4 << 30);
        assert!(parse_size("4T").is_err());
    }

    #[test]
    fn secrets_readable_by_others_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("token");
        std::fs::write(&path, "abc\n").unwrap();
        let mut config = parse("").unwrap();
        config.secrets = dir.path().to_path_buf();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(config.read_secret("token").is_err());
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(config.read_secret("token").unwrap(), "abc");
        assert!(config.read_secret("../token").is_err());
    }
}
