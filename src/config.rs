use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use serde::Deserialize;

pub const DEFAULT_CONFIG: &str = "/etc/buzz-agents/agents.toml";

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// Every community this server serves, as its relay's WebSocket URL. No
    /// one is the default: each agent names its own, so any community can be
    /// removed (`buzz-agents community`).
    pub communities: Vec<String>,
    pub owner: String,
    #[serde(default = "default_buzz_acp")]
    pub buzz_acp: PathBuf,
    /// The Nostr keys, readable by the admin group only; each agent's unit
    /// gets its own as a systemd credential.
    #[serde(default = "default_secrets")]
    pub secrets: PathBuf,
    /// Where each agent user's home is: `<homes>/buzz-<key>`.
    #[serde(default = "default_homes")]
    pub homes: PathBuf,
    /// Public, per key: `<key stem>.pub` (written by install) and the
    /// owner's attestation `<key stem>.tag` (written by the API when the
    /// owner adds the agent to Agents in the web app).
    #[serde(default = "default_auth")]
    pub auth: PathBuf,
    /// Each agent's instructions, `<agent>.md`, as the owner sets them in
    /// the web app (written by the API). buzz-acp gives them to the agent
    /// as its instructions every session.
    #[serde(default = "default_instructions")]
    pub instructions: PathBuf,
    /// The Folders list (folders.rs): each Folder's community, name, channel
    /// and owner. The web client's folder server keeps it; buzz-acp reads it.
    #[serde(default = "default_folders")]
    pub folders: PathBuf,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(rename = "agent", default)]
    pub agents: Vec<Agent>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Harness {
    Claude,
    Codex,
    Grok,
    Opencode,
    Mage,
    Imagine,
    #[serde(rename = "gpt-image")]
    GptImage,
    Custom,
}

impl Harness {
    fn default_command(self) -> Option<&'static str> {
        match self {
            Harness::Custom => None,
            preset => crate::harnesses::of(preset).map(|p| p.command),
        }
    }

    /// Coding harnesses ask before acting. buzz-acp has no one to ask and
    /// approves every request, so the mode decides only what is asked.
    fn takes_permission_mode(self) -> bool {
        matches!(
            self,
            Harness::Claude | Harness::Codex | Harness::Grok | Harness::Opencode
        )
    }

    /// Modes the agent gets when none is set. A mode the harness doesn't
    /// offer leaves its own default, every request approved (buzz-acp warns).
    fn default_permission_mode(self) -> Option<&'static str> {
        match self {
            Harness::Claude => Some("auto"),
            Harness::Codex => Some("agent-full-access"),
            _ => None,
        }
    }

    /// Harnesses with models, whose models may offer effort levels.
    fn takes_effort(self) -> bool {
        self.takes_permission_mode()
    }

    pub fn name(self) -> &'static str {
        match self {
            Harness::Claude => "claude",
            Harness::Codex => "codex",
            Harness::Grok => "grok",
            Harness::Opencode => "opencode",
            Harness::Mage => "mage",
            Harness::Imagine => "imagine",
            Harness::GptImage => "gpt-image",
            Harness::Custom => "custom",
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Agent {
    pub name: String,
    pub harness: Harness,
    /// Shown in clients; `name` when unset. The profile also carries `about`.
    pub display_name: Option<String>,
    /// The community this agent works in, as its relay's WebSocket URL, one
    /// of `communities`. One key may serve several communities as separate
    /// agents, one per relay; they share one Unix user.
    pub relay: String,
    pub about: Option<String>,
    /// The harness; a leading `~/` is the agent's home.
    pub command: Option<String>,
    /// The Nostr key's file name in `secrets`; `<name>.key` when unset. It
    /// also names the Unix user: `buzz-<key without .key>`.
    pub key: Option<String>,
    pub model: Option<String>,
    pub permission_mode: Option<String>,
    /// Claude Code's `effortLevel`, kept in the workspace's settings.
    pub effort: Option<String>,
    /// The unit's `MemoryMax=`.
    pub memory_max: Option<String>,
    #[serde(default)]
    pub args: Vec<String>,
    /// A leading `~/` in a value is the agent's home.
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// Environment variable name → file in the agent's home (a harness
    /// login, such as the Claude token).
    #[serde(default)]
    pub secrets: BTreeMap<String, String>,
    /// Files the harness's sign-in leaves in the agent's home (`~/`-relative),
    /// such as grok's `~/.grok/auth.json`. Missing one, like a missing
    /// `secrets` file, the agent isn't signed in and stays down.
    #[serde(default)]
    pub requires: Vec<String>,
}

fn default_buzz_acp() -> PathBuf {
    "/opt/buzz-agents/bin/buzz-acp".into()
}

fn default_secrets() -> PathBuf {
    "/etc/buzz-agents/secrets".into()
}

fn default_homes() -> PathBuf {
    "/var/lib/buzz-agents".into()
}

fn default_auth() -> PathBuf {
    "/etc/buzz-agents/auth".into()
}

fn default_instructions() -> PathBuf {
    "/etc/buzz-agents/instructions".into()
}

fn default_folders() -> PathBuf {
    "/var/lib/buzz-folders/folders.json".into()
}

const PERMISSIVE_MODES: [&str; 3] = ["auto", "bypassPermissions", "agent-full-access"];

/// A model, level or mode as harnesses name them (`xhigh`, `acceptEdits`,
/// `opencode-go/kimi-k3`).
pub fn is_choice(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_./:@".contains(c))
}

impl Config {
    pub fn load(path: &Path) -> Result<Self> {
        let text =
            std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        let config: Config =
            toml::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
        config.validate()?;
        Ok(config)
    }

    pub fn validate(&self) -> Result<()> {
        if self.communities.is_empty() {
            bail!("communities: list at least one relay URL");
        }
        let mut hosts = std::collections::BTreeSet::new();
        for relay in &self.communities {
            let host = crate::folders::community_of(relay)
                .with_context(|| format!("communities: `{relay}`"))?;
            if !hosts.insert(host) {
                bail!("communities: `{relay}` is listed twice");
            }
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
            user_for_key(&agent.key_name()).with_context(|| format!("agent `{}`", agent.name))?;
            if let Some(why) = reserved(&agent.key_stem()) {
                bail!("agent `{}`: {why}", agent.name);
            }
            if !self.communities.contains(&agent.relay) {
                bail!(
                    "agent `{}`: relay `{}` isn't one of `communities`",
                    agent.name,
                    agent.relay
                );
            }
            if agent.harness == Harness::Custom && agent.command.is_none() {
                bail!("agent `{}`: a custom harness needs `command`", agent.name);
            }
            if let Some(mode) = &agent.permission_mode {
                if !agent.harness.takes_permission_mode() || !is_choice(mode) {
                    bail!(
                        "agent `{}`: permission_mode is for coding harnesses (claude, codex, grok, opencode)",
                        agent.name
                    );
                }
            }
            if let Some(effort) = &agent.effort {
                if !agent.harness.takes_effort() || !is_choice(effort) {
                    bail!(
                        "agent `{}`: effort is for coding harnesses, a level the model offers",
                        agent.name
                    );
                }
            }
            if let Some(max) = &agent.memory_max {
                parse_size(max).with_context(|| format!("agent `{}` memory_max", agent.name))?;
            }
            for var in agent.env.keys().chain(agent.secrets.keys()) {
                if var == "BUZZ_PRIVATE_KEY" {
                    bail!("agent `{}`: the key comes from `key`, not env", agent.name);
                }
            }
            for file in agent.secrets.values().map(String::as_str).chain(
                agent.preset().into_iter().flat_map(|p| p.copy.iter().map(|(_, f)| *f)),
            ) {
                plain_file_name(file).with_context(|| format!("agent `{}`", agent.name))?;
            }
        }
        Ok(())
    }

    /// The relay `agent` connects and publishes to.
    pub fn relay_for<'a>(&'a self, agent: &'a Agent) -> &'a str {
        &agent.relay
    }

    /// Each community's host (`buzz.example.org`, `localhost:8444`), in the
    /// order listed.
    pub fn hosts(&self) -> Vec<String> {
        self.communities
            .iter()
            .filter_map(|relay| crate::folders::community_of(relay).ok())
            .collect()
    }

    pub fn agent(&self, name: &str) -> Result<&Agent> {
        self.agents
            .iter()
            .find(|a| a.name == name)
            .with_context(|| format!("no agent named `{name}`"))
    }

    /// The agent's Unix user.
    pub fn user_for(&self, agent: &Agent) -> String {
        user_for_key(&agent.key_name()).expect("validated")
    }

    /// Every Unix user the config needs, each once.
    pub fn users(&self) -> Vec<String> {
        let mut users: Vec<String> = self.agents.iter().map(|a| self.user_for(a)).collect();
        users.sort();
        users.dedup();
        users
    }

    pub fn home_of(&self, user: &str) -> PathBuf {
        self.homes.join(user)
    }

    pub fn home_for(&self, agent: &Agent) -> PathBuf {
        self.home_of(&self.user_for(agent))
    }

    pub fn workspace_for(&self, agent: &Agent) -> PathBuf {
        self.home_for(agent).join("workspaces").join(&agent.name)
    }

    /// `value` with a leading `~/` made the agent's home, `%store/` its
    /// harness's sign-in store.
    pub fn expand(&self, agent: &Agent, value: &str) -> String {
        if let Some(preset) = agent.preset().filter(|_| value.starts_with("%store/")) {
            return preset.expand_in(value, &self.home_for(agent), &self.homes);
        }
        match value.strip_prefix("~/") {
            Some(rest) => self
                .home_for(agent)
                .join(rest)
                .to_string_lossy()
                .into_owned(),
            None => value.to_string(),
        }
    }

    /// A Nostr key: the unit's credential when there is one, else the secrets
    /// folder (the admin's `check`). A file anyone can read is refused.
    pub fn read_secret(&self, name: &str) -> Result<String> {
        plain_file_name(name)?;
        if let Some(dir) = std::env::var_os("CREDENTIALS_DIRECTORY") {
            let path = Path::new(&dir).join(name);
            if path.exists() {
                return read_trimmed(&path);
            }
        }
        read_private(&self.secrets.join(name))
    }

    /// The agent's public key, as install recorded it.
    pub fn pubkey_of(&self, agent: &Agent) -> Option<String> {
        let path = self.auth.join(format!("{}.pub", agent.key_stem()));
        let text = std::fs::read_to_string(path).ok()?;
        let pubkey = text.trim();
        check_hex_pubkey(pubkey).ok()?;
        Some(pubkey.to_lowercase())
    }

    /// The owner's attestation of the agent's key (NIP-OA `auth` tag JSON),
    /// when one is kept and it is the configured owner's and valid.
    pub fn attestation_of(&self, agent: &Agent) -> Option<String> {
        let pubkey = self.pubkey_of(agent)?;
        let path = self.auth.join(format!("{}.tag", agent.key_stem()));
        let tag = std::fs::read_to_string(path).ok()?;
        self.check_attestation(&pubkey, tag.trim()).ok()
    }

    /// `tag` (NIP-OA `auth` tag JSON) when the configured owner signed it for
    /// `pubkey`.
    pub fn check_attestation(&self, pubkey: &str, tag: &str) -> Result<String> {
        let agent = nostr::PublicKey::from_hex(pubkey).context("agent public key")?;
        let owner = buzz_sdk::nip_oa::verify_auth_tag(tag, &agent)
            .map_err(|e| anyhow::anyhow!("attestation: {e}"))?;
        if owner.to_hex() != self.owner.to_lowercase() {
            bail!("the attestation is not the owner's");
        }
        Ok(tag.to_string())
    }

    /// Kept while the owner has the agent disabled in the web app (here, so
    /// backups keep it with the agent).
    pub fn disabled_marker(&self, agent: &Agent) -> PathBuf {
        self.auth.join(format!("{}.disabled", agent.name))
    }


    /// Where the agent's instructions from the web app are kept.
    pub fn instructions_of(&self, agent: &Agent) -> PathBuf {
        self.instructions.join(format!("{}.md", agent.name))
    }

    /// Where the agent's settings from the web app are kept.
    pub fn settings_of(&self, agent: &Agent) -> PathBuf {
        self.instructions
            .join(format!("{}.settings.json", agent.name))
    }

    /// The first sign-in file the agent lacks (a `secrets` file or a
    /// `requires` path), if any.
    pub fn missing_sign_in(&self, agent: &Agent) -> Option<PathBuf> {
        let home = self.home_for(agent);
        agent
            .all_secrets()
            .into_values()
            .map(|file| home.join(file))
            .chain(
                agent
                    .all_requires()
                    .iter()
                    .map(|path| home.join(path.strip_prefix("~/").unwrap_or(path))),
            )
            .find(|path| !path.exists())
    }

    pub fn read_home_secret(&self, agent: &Agent, file: &str) -> Result<String> {
        plain_file_name(file)?;
        read_private(&self.home_for(agent).join(file))
    }
}

impl Agent {
    pub fn preset(&self) -> Option<&'static crate::harnesses::Preset> {
        crate::harnesses::of(self.harness)
    }

    /// The preset's variables under the agent's own.
    pub fn all_env(&self) -> BTreeMap<String, String> {
        let mut env: BTreeMap<String, String> = self
            .preset()
            .into_iter()
            .flat_map(|p| p.env.iter())
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        env.extend(self.env.clone());
        env
    }

    pub fn all_secrets(&self) -> BTreeMap<String, String> {
        let mut secrets: BTreeMap<String, String> = self
            .preset()
            .into_iter()
            .flat_map(|p| p.copy.iter())
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        secrets.extend(self.secrets.clone());
        secrets
    }

    pub fn all_requires(&self) -> Vec<String> {
        self.preset()
            .into_iter()
            .flat_map(|p| p.requires.iter().map(|r| format!("~/{r}")))
            .chain(self.requires.iter().cloned())
            .collect()
    }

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

    /// The key file's name without `.key`: `opus` for `opus.key`.
    pub fn key_stem(&self) -> String {
        let key = self.key_name();
        key.strip_suffix(".key").unwrap_or(&key).to_string()
    }

    pub fn permission_mode(&self) -> Option<&str> {
        if !self.harness.takes_permission_mode() {
            return None;
        }
        self.permission_mode
            .as_deref()
            .or(self.harness.default_permission_mode())
    }

    /// Why this agent may go silent, if its permission mode still asks.
    pub fn permission_warning(&self) -> Option<String> {
        // Other harnesses' modes (OpenCode's build, plan) ask over ACP,
        // which buzz-acp approves.
        if !matches!(self.harness, Harness::Claude | Harness::Codex) {
            return None;
        }
        let mode = self.permission_mode()?;
        (!PERMISSIVE_MODES.contains(&mode)).then(|| {
            format!(
                "agent `{}` uses permission mode `{mode}`: tool calls that need approval are refused",
                self.name
            )
        })
    }
}

/// Why key `stem` can't be an agent's: its Unix user `buzz-<stem>` is one
/// the server keeps for itself.
pub fn reserved(stem: &str) -> Option<&'static str> {
    let user = format!("buzz-{stem}");
    if stem.starts_with("signin-") {
        Some("`signin-` names the harnesses' sign-in users")
    } else if [
        crate::units::API_USER,
        crate::units::ADMIN_GROUP,
        crate::folders::GROUP,
        crate::folders::OWNER,
    ]
    .contains(&user.as_str())
    {
        Some("it names one of the server's own users")
    } else {
        None
    }
}

/// `buzz-<key file name without .key>`, a valid Unix user name.
fn user_for_key(key: &str) -> Result<String> {
    plain_file_name(key)?;
    let stem = key.strip_suffix(".key").unwrap_or(key);
    let user = format!("buzz-{stem}");
    if user.len() > 32
        || !stem
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_')
    {
        bail!("key `{key}` must be a short lowercase name (it names the Unix user `{user}`)");
    }
    Ok(user)
}

fn plain_file_name(name: &str) -> Result<()> {
    if name.is_empty() || name.contains('/') || name.starts_with('.') {
        bail!("`{name}` must be a plain file name");
    }
    Ok(())
}

fn read_private(path: &Path) -> Result<String> {
    let mode = std::fs::metadata(path)
        .with_context(|| format!("secret {}", path.display()))?
        .permissions()
        .mode();
    if mode & 0o007 != 0 {
        bail!(
            "secret {} is readable by anyone (mode {:o}); chmod 640 it",
            path.display(),
            mode & 0o777
        );
    }
    read_trimmed(path)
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
    number
        .checked_mul(factor)
        .with_context(|| format!("size `{value}` is too large"))
}

#[cfg(test)]
pub mod tests {
    use super::*;

    const OWNER: &str = "abababababababababababababababababababababababababababababababab";

    /// A config with two communities; agents name `wss://relay.example`
    /// unless they set `relay`.
    pub fn parse(extra: &str) -> Result<Config> {
        let extra: Vec<String> = extra
            .split("[[agent]]\n")
            .enumerate()
            .map(|(i, block)| {
                if i == 0 || block.contains("relay = ") {
                    block.to_string()
                } else {
                    format!("relay = \"wss://relay.example\"\n{block}")
                }
            })
            .collect();
        let extra = extra.join("[[agent]]\n");
        let config: Config = toml::from_str(&format!(
            "communities = [\"wss://relay.example\", \"wss://other.example\"]\n\
             owner = \"{OWNER}\"\n{extra}"
        ))?;
        config.validate()?;
        Ok(config)
    }

    #[test]
    fn coding_agents_default_to_auto() {
        let config = parse(
            "[[agent]]\nname = \"claude\"\nharness = \"claude\"\n\
             [[agent]]\nname = \"mage\"\nharness = \"mage\"",
        )
        .unwrap();
        let claude = config.agent("claude").unwrap();
        assert_eq!(claude.permission_mode(), Some("auto"));
        assert_eq!(claude.permission_warning(), None);
        assert_eq!(claude.command(), "claude-agent-acp");
        assert_eq!(config.agent("mage").unwrap().permission_mode(), None);
    }

    #[test]
    fn one_user_per_key_and_a_home_each() {
        let config = parse(
            "[[agent]]\nname = \"opus\"\nharness = \"claude\"\n\
             [[agent]]\nname = \"opus-c2\"\nharness = \"claude\"\nkey = \"opus.key\"\n\
             relay = \"wss://other.example\"\n\
             [[agent]]\nname = \"grok\"\nharness = \"custom\"\ncommand = \"~/.grok/bin/grok\"",
        )
        .unwrap();
        let opus = config.agent("opus").unwrap();
        let c2 = config.agent("opus-c2").unwrap();
        assert_eq!(config.user_for(opus), "buzz-opus");
        assert_eq!(config.user_for(c2), "buzz-opus");
        assert_eq!(config.users(), ["buzz-grok", "buzz-opus"]);
        assert_eq!(
            config.workspace_for(c2),
            Path::new("/var/lib/buzz-agents/buzz-opus/workspaces/opus-c2")
        );
        assert_eq!(config.relay_for(opus), "wss://relay.example");
        assert_eq!(config.relay_for(c2), "wss://other.example");
        let grok = config.agent("grok").unwrap();
        assert_eq!(
            config.expand(grok, &grok.command()),
            "/var/lib/buzz-agents/buzz-grok/.grok/bin/grok"
        );
    }

    #[test]
    fn an_agent_without_its_sign_in_files_isnt_signed_in() {
        let homes = std::env::temp_dir().join(format!("buzz-agents-signin-{}", std::process::id()));
        let config = parse(&format!(
            "homes = \"{}\"\n[[agent]]\nname = \"grok\"\nharness = \"custom\"\n\
             command = \"~/.grok/bin/grok\"\nrequires = [\"~/.grok/auth.json\"]\n\
             secrets = {{ T = \"token\" }}",
            homes.display()
        ))
        .unwrap();
        let grok = config.agent("grok").unwrap();
        let home = homes.join("buzz-grok");
        assert_eq!(config.missing_sign_in(grok), Some(home.join("token")));
        std::fs::create_dir_all(home.join(".grok")).unwrap();
        std::fs::write(home.join("token"), "t").unwrap();
        assert_eq!(
            config.missing_sign_in(grok),
            Some(home.join(".grok/auth.json"))
        );
        std::fs::write(home.join(".grok/auth.json"), "{}").unwrap();
        assert_eq!(config.missing_sign_in(grok), None);
        std::fs::remove_dir_all(&homes).unwrap();
    }

    #[test]
    fn asking_modes_are_flagged() {
        let config =
            parse("[[agent]]\nname = \"c\"\nharness = \"claude\"\npermission_mode = \"default\"")
                .unwrap();
        assert!(config.agents[0].permission_warning().is_some());
    }

    #[test]
    fn rejects_bad_agents() {
        for agent in [
            "name = \"a b\"\nharness = \"mage\"",
            "name = \"a\"\nharness = \"custom\"",
            "name = \"a\"\nharness = \"mage\"\npermission_mode = \"auto\"",
            "name = \"a\"\nharness = \"mage\"\nmemory_max = \"lots\"",
            "name = \"a\"\nharness = \"mage\"\nenv = { BUZZ_PRIVATE_KEY = \"x\" }",
            "name = \"a\"\nharness = \"mage\"\nrelay = \"https://x.example\"",
            "name = \"a\"\nharness = \"mage\"\nkey = \"Opus.key\"",
            "name = \"a\"\nharness = \"mage\"\nkey = \"../x.key\"",
            "name = \"a\"\nharness = \"mage\"\neffort = \"high\"",
            "name = \"a\"\nharness = \"claude\"\neffort = \"ex treme\"",
            "name = \"signin-claude\"\nharness = \"claude\"",
            "name = \"files\"\nharness = \"mage\"",
            "name = \"a\"\nharness = \"mage\"\nkey = \"agents-api.key\"",
            "name = \"a\"\nharness = \"claude\"\nsecrets = { T = \"../token\" }",
        ] {
            assert!(parse(&format!("[[agent]]\n{agent}")).is_err(), "{agent}");
        }
        assert!(parse(
            "[[agent]]\nname = \"a\"\nharness = \"mage\"\n\
             [[agent]]\nname = \"a\"\nharness = \"mage\""
        )
        .is_err());
    }

    #[test]
    fn every_agent_works_in_a_listed_community() {
        assert!(
            parse("[[agent]]\nname = \"a\"\nharness = \"mage\"\nrelay = \"wss://gone.example\"")
                .is_err()
        );
        for communities in ["[]", "[\"wss://a.example\", \"wss://a.example/\"]", "[\"https://a.example\"]"] {
            let text = format!("communities = {communities}\nowner = \"{OWNER}\"");
            let config: Config = toml::from_str(&text).unwrap();
            assert!(config.validate().is_err(), "{communities}");
        }
        assert_eq!(
            parse("").unwrap().hosts(),
            ["relay.example", "other.example"]
        );
    }

    #[test]
    fn sizes() {
        assert_eq!(parse_size("512M").unwrap(), 512 << 20);
        assert_eq!(parse_size("4g").unwrap(), 4 << 30);
        assert!(parse_size("4T").is_err());
        assert!(parse_size("20000000000G").is_err());
    }

    #[test]
    fn secrets_anyone_can_read_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("opus.key");
        std::fs::write(&path, "abc\n").unwrap();
        let mut config = parse("").unwrap();
        config.secrets = dir.path().to_path_buf();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(config.read_secret("opus.key").is_err());
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640)).unwrap();
        assert_eq!(config.read_secret("opus.key").unwrap(), "abc");
        assert!(config.read_secret("../opus.key").is_err());
    }
}
