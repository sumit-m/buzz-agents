//! `buzz-agents restore-agents <restored>` (root): the agents back as the
//! snapshot had them, after a restore put the data back. `<restored>` is the
//! snapshot as restic restored it (server/restore.sh).
//!
//! 1. Every current agent is deleted (its unit, user, home and key).
//! 2. `/etc/buzz-agents` comes back: agents.toml, keys, attestations,
//!    markers, settings and instructions.
//! 3. Harnesses, only what differs: one a restored agent uses that is
//!    missing is installed (its latest version) and gets the snapshot's
//!    login; one no restored agent uses is uninstalled; one that stays keeps
//!    its login, which is newer (refreshing logins invalidate older ones).
//!    A failed install doesn't stop the restore: its agents wait.
//! 4. Users, homes, owners (by name) and units, as `install`.
//! 5. The agents start; those waiting for a sign-in exit at once.

use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;

use anyhow::{Context, Result};
use nix::unistd::{chown, User};

use crate::config::{Config, DEFAULT_CONFIG};
use crate::harnesses::{self, State};

const HARNESS: &str = "/opt/buzz-agents/bin/buzz-harness";

/// `admin`: the server's admin user, whose `~/src` holds the harness
/// releases and who joins the admin group (sudo's caller, or the dashboard's).
pub async fn restore_agents(restored: &Path, admin: Option<String>) -> Result<()> {
    let src = match &admin {
        Some(name) => Some(User::from_name(name)?.with_context(|| format!("no user {name}"))?.dir.join("src")),
        None => None,
    };
    let harness = |args: &[&str]| harness(args, src.as_deref());
    let config_path = Path::new(DEFAULT_CONFIG);
    let snapshot_config = restored.join(config_path.strip_prefix("/")?);
    anyhow::ensure!(
        snapshot_config.exists(),
        "the snapshot has no {}",
        config_path.display()
    );
    if let Ok(current) = Config::load(config_path) {
        for agent in &current.agents {
            let config = Config::load(config_path)?;
            crate::task::delete(config_path, &config, &agent.name).await?;
            println!("removed {}", agent.name);
        }
    }

    let etc = config_path.parent().context("config folder")?;
    let from = restored.join(etc.strip_prefix("/")?);
    for dir in ["secrets", "auth", "instructions"] {
        let target = etc.join(dir);
        if let Ok(entries) = std::fs::read_dir(&target) {
            for entry in entries {
                let path = entry?.path();
                if path.is_file() {
                    std::fs::remove_file(&path)?;
                }
            }
        }
        copy_files(&from.join(dir), &target)?;
    }
    std::fs::copy(&snapshot_config, config_path).context("putting back agents.toml")?;
    let config = Config::load(config_path)?;

    let mut missing = Vec::new();
    for preset in harnesses::PRESETS {
        let used: Vec<&str> = config
            .agents
            .iter()
            .filter(|a| a.harness == preset.harness)
            .map(|a| a.name.as_str())
            .collect();
        let installed = preset.state(&config.homes) != State::NotInstalled;
        if used.is_empty() {
            if installed && !harness(&["uninstall", preset.id]) {
                println!("{}: couldn't uninstall it", preset.id);
            }
            continue;
        }
        if installed {
            continue;
        }
        if !harness(&["install", preset.id]) {
            missing.push(format!("{} ({})", preset.id, used.join(", ")));
            continue;
        }
        let store = preset.store(&config.homes);
        let user = User::from_name(&harnesses::store_user(preset))?
            .context("the harness's sign-in user")?;
        for login in preset.logins() {
            let saved = restored.join(store.strip_prefix("/")?).join(login);
            if !saved.exists() {
                continue;
            }
            let to = store.join(login);
            // The harness writes beside its login: folders its user's.
            let mut dir = store.clone();
            for part in Path::new(login).parent().into_iter().flat_map(Path::components) {
                dir.push(part);
                if !dir.exists() {
                    std::fs::create_dir(&dir)?;
                    chown(&dir, Some(user.uid), Some(user.gid))?;
                    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o2770))?;
                }
            }
            std::fs::copy(&saved, &to)?;
            chown(&to, Some(user.uid), Some(user.gid))?;
        }
    }

    crate::install::install(&config, config_path, admin)?;
    let units: Vec<String> = config
        .agents
        .iter()
        .map(|a| crate::units::unit_name(&a.name))
        .collect();
    if !units.is_empty() {
        let _ = Command::new("systemctl").arg("start").args(&units).status();
    }
    println!(
        "agents back as in the snapshot: {}",
        config
            .agents
            .iter()
            .map(|a| a.name.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    );
    if !missing.is_empty() {
        println!(
            "not installed (their agents wait; buzz-server sign-in <harness>): {}",
            missing.join("; ")
        );
    }
    Ok(())
}

fn harness(args: &[&str], src: Option<&Path>) -> bool {
    let mut command = Command::new(HARNESS);
    command.args(args);
    if let Some(src) = src {
        command.env("SRC", src);
    }
    command.status().is_ok_and(|status| status.success())
}

fn copy_files(from: &Path, to: &Path) -> Result<()> {
    let Ok(entries) = std::fs::read_dir(from) else {
        return Ok(());
    };
    std::fs::create_dir_all(to)?;
    for entry in entries {
        let path = entry?.path();
        if path.is_file() {
            std::fs::copy(&path, to.join(path.file_name().context("a file name")?))?;
        }
    }
    Ok(())
}
