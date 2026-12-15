//! The harnesses the web app offers (presets): each fixes how its agents run
//! and how they get the harness's sign-in. A harness is signed in once, as a
//! keyless user of its own (`buzz-signin-<id>`, the sign-in store), and every
//! agent of it gets that login at each start (`hand-over`): a fixed token is
//! copied in every time; a login the harness refreshes is copied in when the
//! store's is newer (a new sign-in), else the agent keeps its own, refreshed
//! copy; folders our own CLIs rewrite (mage, imagine, gpt-image) are bound
//! in from the store. Grok and OpenCode keep private state per Unix user
//! (0600 logins, a 0700 background service folder), so they can't share one
//! folder.
//! `buzz-harness` (scripts/) installs, signs in and removes them.

use std::path::{Path, PathBuf};

use crate::config::Harness;

pub struct Preset {
    pub id: &'static str,
    pub title: &'static str,
    pub harness: Harness,
    /// The harness's ACP command; a leading `~/` is the agent's home (or the
    /// store's, for a live ask), `%store/` the store's.
    pub command: &'static str,
    pub env: &'static [(&'static str, &'static str)],
    /// Files in the store copied into each agent's home, as `secrets`
    /// (environment variable → file).
    pub copy: &'static [(&'static str, &'static str)],
    /// Logins the harness refreshes, copied to the same place in the
    /// agent's home when the store's is newer.
    pub files: &'static [&'static str],
    /// Folders in the store bound into each agent's home.
    pub shared: &'static [&'static str],
    /// Files the sign-in leaves (home-relative, inside `shared`).
    pub requires: &'static [&'static str],
    /// What shows the harness is installed (a leading `~/` is the store's
    /// home).
    pub installed: &'static str,
    pub memory_max: &'static str,
    /// Whether it offers models to pick.
    pub models: bool,
    /// Picked for a new agent when the harness offers them.
    pub mode: Option<&'static str>,
    pub effort: Option<&'static str>,
    /// Models that lack the preferred mode or effort: (model, mode, effort).
    pub overrides: &'static [(&'static str, Option<&'static str>, Option<&'static str>)],
}

pub const PRESETS: &[Preset] = &[
    Preset {
        id: "claude",
        title: "Claude",
        harness: Harness::Claude,
        command: "claude-agent-acp",
        env: &[],
        copy: &[("CLAUDE_CODE_OAUTH_TOKEN", "claude-token")],
        files: &[],
        shared: &[],
        requires: &[],
        installed: "/opt/buzz-agents/claude/node_modules/.bin/claude-agent-acp",
        memory_max: "4G",
        models: true,
        mode: Some("auto"),
        effort: Some("high"),
        overrides: &[],
    },
    Preset {
        id: "codex",
        title: "Codex",
        harness: Harness::Codex,
        command: "/opt/buzz-agents/codex/node_modules/.bin/codex-acp",
        // The ChatGPT login comes from the store; no browser to sign in with.
        env: &[("NO_BROWSER", "1")],
        copy: &[],
        files: &[".codex/auth.json", ".codex/config.toml"],
        shared: &[],
        requires: &[".codex/auth.json"],
        installed: "/opt/buzz-agents/codex/node_modules/.bin/codex-acp",
        memory_max: "4G",
        models: true,
        // The one mode that never asks; the agent's Unix user and unit are
        // its sandbox.
        mode: Some("agent-full-access"),
        effort: Some("high"),
        overrides: &[],
    },
    Preset {
        id: "grok",
        title: "Grok",
        harness: Harness::Grok,
        command: "%store/.grok/bin/grok",
        env: &[("BUZZ_ACP_AGENT_ARGS", "agent,--always-approve,stdio")],
        copy: &[],
        files: &[".grok/auth.json"],
        shared: &[],
        requires: &[".grok/auth.json"],
        installed: "~/.grok/bin/grok",
        memory_max: "4G",
        models: true,
        mode: None,
        effort: None,
        overrides: &[],
    },
    Preset {
        id: "opencode",
        title: "OpenCode",
        harness: Harness::Opencode,
        command: "%store/.opencode/bin/opencode",
        env: &[("BUZZ_ACP_AGENT_ARGS", "acp")],
        // OpenCode 2 keeps account logins in its database; an API key from
        // the OpenCode console (Go included) works from the environment.
        copy: &[("OPENCODE_API_KEY", "opencode-api-key")],
        files: &[],
        shared: &[],
        requires: &[],
        installed: "~/.opencode/bin/opencode",
        memory_max: "4G",
        models: true,
        // plan can't edit.
        mode: Some("build"),
        effort: None,
        overrides: &[],
    },
    Preset {
        id: "mage",
        title: "Mage",
        harness: Harness::Mage,
        command: "mage-agent",
        env: &[
            ("MAGE_CLI", "~/mage/mage"),
            ("BUZZ_CLI", "/opt/buzz-agents/bin/buzz"),
        ],
        copy: &[],
        files: &[],
        shared: &["mage"],
        requires: &["mage/config.ini"],
        installed: "~/mage/mage",
        memory_max: "512M",
        models: false,
        mode: None,
        effort: None,
        overrides: &[],
    },
    Preset {
        id: "imagine",
        title: "Imagine",
        harness: Harness::Imagine,
        command: "imagine-agent",
        env: &[
            ("IMAGINE_CLI", "~/imagine/imagine"),
            ("BUZZ_CLI", "/opt/buzz-agents/bin/buzz"),
        ],
        copy: &[],
        files: &[],
        shared: &["imagine"],
        requires: &["imagine/config.ini"],
        installed: "~/imagine/imagine",
        memory_max: "512M",
        models: false,
        mode: None,
        effort: None,
        overrides: &[],
    },
    Preset {
        id: "gpt-image",
        title: "GPT Image",
        harness: Harness::GptImage,
        command: "gpt-image-agent",
        env: &[
            ("GPT_IMAGE_CLI", "~/gpt-image/gpt-image"),
            ("BUZZ_CLI", "/opt/buzz-agents/bin/buzz"),
        ],
        copy: &[],
        files: &[],
        shared: &["gpt-image"],
        requires: &["gpt-image/config.ini"],
        installed: "~/gpt-image/gpt-image",
        memory_max: "512M",
        models: false,
        mode: None,
        effort: None,
        overrides: &[],
    },
];

pub fn find(id: &str) -> Option<&'static Preset> {
    PRESETS.iter().find(|preset| preset.id == id)
}

pub fn of(harness: Harness) -> Option<&'static Preset> {
    PRESETS.iter().find(|preset| preset.harness == harness)
}

/// Its keyless Unix user, which holds the sign-in.
pub fn store_user(preset: &Preset) -> String {
    format!("buzz-signin-{}", preset.id)
}

impl Preset {
    pub fn store(&self, homes: &Path) -> PathBuf {
        homes.join(store_user(self))
    }

    /// `value` with a leading `~/` made `home`, `%store/` the store.
    pub fn expand_in(&self, value: &str, home: &Path, homes: &Path) -> String {
        match value.strip_prefix("%store/") {
            Some(rest) => self.store(homes).join(rest).to_string_lossy().into_owned(),
            None => Self::expand(value, home),
        }
    }

    /// `value` with a leading `~/` made `home`.
    pub fn expand(value: &str, home: &Path) -> String {
        match value.strip_prefix("~/") {
            Some(rest) => home.join(rest).to_string_lossy().into_owned(),
            None => value.to_string(),
        }
    }

    pub fn is_installed(&self, homes: &Path) -> bool {
        Path::new(&Self::expand(self.installed, &self.store(homes))).exists()
    }

    /// The store's login files: what `sign-in` leaves and backups keep.
    pub fn logins(&self) -> Vec<&'static str> {
        let mut logins: Vec<&'static str> = self
            .copy
            .iter()
            .map(|(_, file)| *file)
            .chain(self.files.iter().copied())
            .chain(self.requires.iter().copied())
            .collect();
        logins.dedup();
        logins
    }

    pub fn is_signed_in(&self, homes: &Path) -> bool {
        let store = self.store(homes);
        self.logins().iter().all(|file| store.join(file).exists())
    }

    pub fn state(&self, homes: &Path) -> State {
        if !self.is_installed(homes) {
            State::NotInstalled
        } else if !self.is_signed_in(homes) {
            State::NeedsSignIn
        } else {
            State::Ready
        }
    }

    /// The preferred mode and effort for `model`.
    pub fn preferred(&self, model: Option<&str>) -> (Option<&'static str>, Option<&'static str>) {
        match model.and_then(|m| self.overrides.iter().find(|(id, _, _)| *id == m)) {
            Some((_, mode, effort)) => (*mode, *effort),
            None => (self.mode, self.effort),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum State {
    Ready,
    NeedsSignIn,
    NotInstalled,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// buzz-harness and buzz-server keep their own list of harnesses (they
    /// run where this binary may not be installed yet): it must be this one.
    #[test]
    fn the_shell_scripts_list_every_harness() {
        let ids: Vec<&str> = PRESETS.iter().map(|p| p.id).collect();
        for (script, array) in [
            (include_str!("../scripts/buzz-harness"), "harnesses=("),
            (include_str!("../server/vps/buzz-server"), "harness_names=("),
        ] {
            let listed: Vec<&str> = script
                .lines()
                .find_map(|line| line.strip_prefix(array))
                .and_then(|rest| rest.strip_suffix(')'))
                .expect("the script's harness list")
                .split_whitespace()
                .collect();
            assert_eq!(listed, ids, "{array}");
        }
    }

    #[test]
    fn a_harness_is_ready_once_installed_and_signed_in() {
        let homes = tempfile::tempdir().unwrap();
        let grok = find("grok").unwrap();
        assert_eq!(grok.state(homes.path()), State::NotInstalled);
        let store = grok.store(homes.path());
        std::fs::create_dir_all(store.join(".grok/bin")).unwrap();
        std::fs::write(store.join(".grok/bin/grok"), "").unwrap();
        assert_eq!(grok.state(homes.path()), State::NeedsSignIn);
        std::fs::write(store.join(".grok/auth.json"), "{}").unwrap();
        assert_eq!(grok.state(homes.path()), State::Ready);
        assert_eq!(
            store,
            homes.path().join("buzz-signin-grok"),
            "the store is a home beside the agents'"
        );
    }
}
