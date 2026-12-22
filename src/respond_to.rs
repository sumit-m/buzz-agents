//! Who each agent takes instructions from, where the other agents can read it:
//! `<ROOT>/<pubkey>/<agent>` holds `owner-only`, `allowlist` or `anyone`. Root
//! writes it before each start (`hand-over`), so it is the mode the agent runs
//! with, and no agent can change it. An owner-only agent's buzz-acp reads it to
//! refuse the owner's agents that others can instruct
//! (`BUZZ_ACP_PEER_RESPOND_TO`). A key that serves several communities has an
//! entry for each of its agents.

use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use anyhow::{Context, Result};

use crate::config::{Agent, Config};
use crate::settings::{self, Settings};

pub const ROOT: &str = "/run/buzz-agents/respond-to";

pub fn record(root: &Path, config: &Config, agent: &Agent) -> Result<()> {
    let pubkey = config
        .pubkey_of(agent)
        .with_context(|| format!("no public key recorded for {}", agent.name))?;
    let mode = settings::effective(config, agent, &Settings::of(config, agent)?).respond_to;
    let dir = root.join(pubkey);
    std::fs::create_dir_all(&dir).with_context(|| format!("making {}", dir.display()))?;
    // The unit's UMask would keep other agents out.
    for dir in [root.parent(), Some(root), Some(&dir)].into_iter().flatten() {
        std::fs::set_permissions(dir, PermissionsExt::from_mode(0o755))?;
    }
    let new = root.join(format!(".{}.new", agent.name));
    std::fs::write(&new, mode)?;
    std::fs::set_permissions(&new, PermissionsExt::from_mode(0o644))?;
    std::fs::rename(&new, dir.join(&agent.name))
        .with_context(|| format!("recording {}'s mode", agent.name))
}

pub fn forget(root: &Path, config: &Config, agent: &Agent) {
    if let Some(pubkey) = config.pubkey_of(agent) {
        let dir = root.join(pubkey);
        let _ = std::fs::remove_file(dir.join(&agent.name));
        let _ = std::fs::remove_dir(dir);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn records_the_mode_the_agent_starts_with() {
        let base = std::env::temp_dir().join(format!("respond-to-{}", std::process::id()));
        let root = base.join("run/respond-to");
        let mut config = crate::config::tests::parse(
            "[[agent]]\nname = \"opus\"\nharness = \"claude\"\n\
             [[agent]]\nname = \"opus-c2\"\nharness = \"claude\"\nkey = \"opus.key\"\n\
             relay = \"wss://other.example\"\nenv = { BUZZ_ACP_RESPOND_TO = \"anyone\" }",
        )
        .unwrap();
        config.auth = base.join("auth");
        config.instructions = base.join("instructions");
        for dir in [&root, &config.auth, &config.instructions] {
            std::fs::create_dir_all(dir).unwrap();
        }
        let pubkey = "cd".repeat(32);
        std::fs::write(config.auth.join("opus.pub"), &pubkey).unwrap();
        let opus = config.agent("opus").unwrap();
        let other = config.agent("opus-c2").unwrap();
        let recorded = |name: &str| std::fs::read_to_string(root.join(&pubkey).join(name)).ok();

        record(&root, &config, opus).unwrap();
        record(&root, &config, other).unwrap();
        assert_eq!(recorded("opus").as_deref(), Some("owner-only"));
        assert_eq!(recorded("opus-c2").as_deref(), Some("anyone"));

        std::fs::write(config.settings_of(opus), r#"{"respondTo":"allowlist"}"#).unwrap();
        record(&root, &config, opus).unwrap();
        assert_eq!(recorded("opus").as_deref(), Some("allowlist"));

        forget(&root, &config, opus);
        assert_eq!(recorded("opus"), None);
        assert_eq!(recorded("opus-c2").as_deref(), Some("anyone"));
        std::fs::remove_dir_all(&base).unwrap();
    }
}
