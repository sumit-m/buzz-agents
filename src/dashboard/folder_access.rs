//! `buzz-agents folder-access` (root, every 10 seconds): who may reach each
//! Folder, by its role in the Folder's channel in the relay database, as the
//! relay decides for repositories: it reads, and unless it is there for
//! viewing only, or the channel is archived, it writes. The Folder's ACL names
//! those agents' Unix users (`folders::normalize`). Each run asks the database and rewrites only the
//! Folders whose members changed since the last (`FOLDER_GRANTS`); the
//! collector walks every Folder each minute from that same list. Computed
//! afresh, never restored from a backup, so a restore on a new machine
//! (other user numbers) grants by name.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use anyhow::Result;

use super::server::{read_json, write_json};
use super::FOLDER_GRANTS;
use crate::config::Config;
use crate::folders::{self, Grants, Reach, Registry};

pub async fn run(config: &Config) -> Result<()> {
    if let Err(e) = super::members::refresh(config).await {
        tracing::warn!("communities' members unknown, left as they are: {e:#}");
    }
    let grants = match grants(config).await {
        Ok(grants) => grants,
        Err(e) => {
            // ACLs stay as they are until the database answers.
            tracing::warn!("folder access unknown, ACLs left as they are: {e:#}");
            return Ok(());
        }
    };
    let state = super::path(FOLDER_GRANTS);
    let last: Grants = read_json(&state).unwrap_or_default();
    let changed: BTreeSet<PathBuf> = grants
        .iter()
        .filter(|(folder, uids)| last.get(*folder) != Some(*uids))
        .map(|(folder, _)| folder.clone())
        .collect();
    if !changed.is_empty() {
        folders::normalize(Some(&grants), Some(&changed))?;
    }
    if last != grants {
        if let Some(dir) = state.parent() {
            std::fs::create_dir_all(dir)?;
        }
        write_json(&state, &grants, 0o600)?;
    }
    Ok(())
}

/// The member agents as last applied, for the collector's walk.
pub fn last() -> Option<Grants> {
    read_json(&super::path(FOLDER_GRANTS))
}

/// The agents that reach each Folder (sorted), from the relay database.
async fn grants(config: &Config) -> Result<Grants> {
    let registry = Registry::load(&config.folders)?;
    let database = super::collect::setup()?.database;
    let root = folders::root();
    let mut grants = Grants::new();
    let communities: BTreeSet<&str> = registry.folders.iter().map(|f| f.community.as_str()).collect();
    for community in communities {
        // This server's agents there, by key: their Unix users.
        let users: BTreeMap<String, u32> = config
            .agents
            .iter()
            .filter(|a| folders::community_of(config.relay_for(a)).ok().as_deref() == Some(community))
            .filter_map(|a| {
                let uid = nix::unistd::User::from_name(&config.user_for(a)).ok()??.uid.as_raw();
                Some((config.pubkey_of(a)?, uid))
            })
            .collect();
        let readers = database.readers(community).await?;
        for folder in registry.folders.iter().filter(|f| f.community == community) {
            let agents: BTreeSet<Reach> = readers
                .iter()
                .filter(|reader| reader.channel == folder.channel)
                .filter_map(|reader| {
                    let uid = *users.get(&reader.key)?;
                    Some(Reach { uid, writes: reader.writes })
                })
                .collect();
            grants.insert(
                root.join(&folder.community).join(&folder.name),
                agents.into_iter().collect(),
            );
        }
    }
    Ok(grants)
}
