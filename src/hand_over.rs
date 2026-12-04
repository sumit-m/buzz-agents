//! `buzz-agents hand-over <agent>`: root, before each start of an agent of a
//! preset harness (its unit's `ExecStartPre=+`). Copies the store's login
//! files into the agent's home, its own, and keeps the store's shared folders
//! writable by the harness's group, whatever mode the harness wrote them
//! with. A login the store no longer has is taken from the agent too, so it
//! stays down until the harness is signed in again.

use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::Path;

use anyhow::{Context, Result};
use nix::unistd::{chown, Gid, User};

use crate::config::Config;
use crate::harnesses::store_user;

pub fn hand_over(config: &Config, name: &str) -> Result<()> {
    let agent = config.agent(name)?;
    let Some(preset) = agent.preset() else {
        return Ok(());
    };
    let store = preset.store(&config.homes);
    // Never signed in or installed here: nothing to hand over, and `run`
    // says what's missing.
    let Some(store_owner) = User::from_name(&store_user(preset))? else {
        return Ok(());
    };
    let user = User::from_name(&config.user_for(agent))?
        .with_context(|| format!("no user {}", config.user_for(agent)))?;
    let home = config.home_for(agent);
    for (_, file) in preset.copy {
        let from = store.join(file);
        let to = home.join(file);
        if !from.exists() {
            let _ = std::fs::remove_file(&to);
            continue;
        }
        let tmp = to.with_extension("new");
        std::fs::copy(&from, &tmp).with_context(|| format!("copying {}", from.display()))?;
        chown(&tmp, Some(user.uid), Some(user.gid))?;
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600))?;
        std::fs::rename(&tmp, &to)?;
    }
    // A login the harness refreshes: the store's when it's newer (a new
    // sign-in), else the agent's own, refreshed copy stays.
    for file in preset.files {
        let from = store.join(file);
        let to = home.join(file);
        let Ok(made) = std::fs::metadata(&from).and_then(|m| m.modified()) else {
            continue;
        };
        if std::fs::metadata(&to)
            .and_then(|m| m.modified())
            .is_ok_and(|own| own >= made)
        {
            continue;
        }
        let mut dir = home.clone();
        for part in Path::new(file).parent().into_iter().flat_map(|p| p.components()) {
            dir.push(part);
            if !dir.exists() {
                std::fs::create_dir(&dir)?;
                chown(&dir, Some(user.uid), Some(user.gid))?;
                std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))?;
            }
        }
        let tmp = to.with_extension("handover");
        std::fs::copy(&from, &tmp).with_context(|| format!("copying {}", from.display()))?;
        chown(&tmp, Some(user.uid), Some(user.gid))?;
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600))?;
        std::fs::rename(&tmp, &to)?;
    }
    let group = store_owner.gid;
    for dir in preset.shared {
        let path = store.join(dir);
        if path.exists() {
            group_writable(&path, group)?;
        }
    }
    Ok(())
}

/// Everything under `path` in `group`, readable and writable by it; folders
/// setgid so what's added later joins the group.
pub fn group_writable(path: &Path, group: Gid) -> Result<()> {
    let meta = std::fs::symlink_metadata(path)?;
    if meta.file_type().is_symlink() {
        return Ok(());
    }
    if meta.gid() != group.as_raw() {
        chown(path, None, Some(group))?;
    }
    let mode = meta.mode() & 0o7777;
    // Folders others may pass through (not list), so `status` sees the login.
    let wanted = if meta.is_dir() {
        mode | 0o2071
    } else {
        mode | 0o060
    };
    if wanted != mode {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(wanted))?;
    }
    if meta.is_dir() {
        for entry in std::fs::read_dir(path)? {
            group_writable(&entry?.path(), group)?;
        }
    }
    Ok(())
}
