//! Folders: shared, unversioned directories bound to a channel, for data that
//! doesn't belong in git. Members make, bind and delete them in the web app;
//! the web client's folder server (buzz-web `server/files/folders.ts`)
//! keeps their list (the config's `folders`) and their directories,
//! `<root>/<community>/<name>/`, all of the `buzz-folders` group, which every
//! agent's unit adds. buzz-acp tells an agent the Folders of the turn's
//! channel. Here they are only listed, channel first: `#research · data`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result};
use buzz_ws_client::{NostrWsConnection, RelayMessage};
use serde::Deserialize;
use serde_json::json;

use crate::config::Config;

pub const GROUP: &str = "buzz-folders";
pub const ROOT: &str = "/srv/buzz-folders";

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Folder {
    /// The community's host, as in its relay URL (`buzz.example.org`).
    pub community: String,
    pub name: String,
    /// The bound channel's UUID.
    pub channel: String,
    /// Who made it, if made in the app.
    #[serde(default)]
    pub owner: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
pub struct Registry {
    pub folders: Vec<Folder>,
}

/// Who owns every Folder file: the web client's file server, never the
/// agent that wrote it (who wrote what isn't tracked).
pub const OWNER: &str = "buzz-files";

/// Every Folder file `OWNER`'s and the group's, readable and writable by the
/// group, whatever an agent or a restore left: the root and each
/// community's folder 2755, Folders and their folders 2770. Root; the
/// collector runs it every minute, so a file an agent wrote 640 is shared
/// again shortly.
pub fn normalize() -> Result<()> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let (Some(owner), Some(group)) = (
        nix::unistd::User::from_name(OWNER)?.map(|u| u.uid.as_raw()),
        nix::unistd::Group::from_name(GROUP)?.map(|g| g.gid.as_raw()),
    ) else {
        return Ok(());
    };
    fn walk(path: &Path, depth: usize, owner: u32, group: u32) -> Result<()> {
        let Ok(meta) = std::fs::symlink_metadata(path) else {
            return Ok(());
        };
        if meta.file_type().is_symlink() {
            return Ok(());
        }
        if meta.uid() != owner || meta.gid() != group {
            nix::unistd::chown(
                path,
                Some(nix::unistd::Uid::from_raw(owner)),
                Some(nix::unistd::Gid::from_raw(group)),
            )?;
        }
        let mode = meta.mode() & 0o7777;
        let wanted = match (meta.is_dir(), depth) {
            (true, 0 | 1) => 0o2755,
            (true, _) => mode | 0o2770,
            (false, _) => mode | 0o660,
        };
        if wanted != mode {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(wanted))?;
        }
        if meta.is_dir() {
            for entry in std::fs::read_dir(path)? {
                walk(&entry?.path(), depth + 1, owner, group)?;
            }
        }
        Ok(())
    }
    walk(Path::new(ROOT), 0, owner, group)
}

pub fn root() -> PathBuf {
    std::env::var_os("BUZZ_FOLDERS_ROOT")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(ROOT))
}

impl Registry {
    pub fn load(path: &Path) -> Result<Self> {
        match std::fs::read_to_string(path) {
            Ok(text) => {
                serde_json::from_str(&text).with_context(|| format!("reading {}", path.display()))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
        }
    }
}

/// A relay URL's host (with its port), the community's name on disk.
pub fn community_of(relay: &str) -> Result<String> {
    let rest = relay
        .strip_prefix("wss://")
        .or_else(|| relay.strip_prefix("ws://"))
        .context("relay must be a ws:// or wss:// URL")?;
    let host = rest.split(['/', '?']).next().unwrap_or_default();
    anyhow::ensure!(!host.is_empty() && !host.contains(".."), "no host in {relay}");
    Ok(host.to_lowercase())
}

/// The communities on this server, sorted.
fn communities(config: &Config) -> Vec<String> {
    let mut all = config.hosts();
    all.sort();
    all
}

/// `#name · folder` with the channel's name when known, else its UUID.
pub fn label(folder: &Folder, names: &BTreeMap<String, String>) -> String {
    match names.get(&folder.channel) {
        Some(name) => format!("#{name} · {}", folder.name),
        None => format!("#{} · {}", folder.channel, folder.name),
    }
}

/// Sorted channel first, then name, as they are shown.
fn sorted<'a>(folders: &'a [Folder], names: &BTreeMap<String, String>) -> Vec<&'a Folder> {
    let mut list: Vec<&Folder> = folders.iter().collect();
    list.sort_by_key(|f| {
        (
            f.community.clone(),
            names
                .get(&f.channel)
                .cloned()
                .unwrap_or_else(|| f.channel.clone())
                .to_lowercase(),
            f.name.to_lowercase(),
        )
    });
    list
}

/// Channel names (kind 39000, which the relay signs) as one of the
/// community's agents sees them: channels it can't read stay unnamed.
async fn channel_names(config: &Config, community: &str) -> BTreeMap<String, String> {
    let lookup = async {
        let agent = config
            .agents
            .iter()
            .find(|a| community_of(config.relay_for(a)).ok().as_deref() == Some(community))
            .context("no agent works in this community")?;
        let keys = nostr::Keys::parse(&config.read_secret(&agent.key_name())?)?;
        let auth = config
            .attestation_of(agent)
            .and_then(|tag| buzz_sdk::nip_oa::parse_auth_tag(&tag).ok());
        let mut conn =
            NostrWsConnection::connect_authenticated(config.relay_for(agent), &keys, auth.as_ref())
                .await?;
        conn.send_raw(&json!(["REQ", "names", {"kinds": [39000], "limit": 5000}]))
            .await?;
        let mut names = BTreeMap::new();
        loop {
            match conn.next_event(Duration::from_secs(5)).await? {
                RelayMessage::Event { event, .. } => {
                    let tag = |key: &str| {
                        event.tags.iter().find_map(|t| {
                            let t = t.as_slice();
                            (t.first().map(String::as_str) == Some(key))
                                .then(|| t.get(1).cloned())
                                .flatten()
                        })
                    };
                    if let (Some(id), Some(name)) = (tag("d"), tag("name")) {
                        names.insert(id, name);
                    }
                }
                RelayMessage::Eose { .. } => break,
                RelayMessage::Closed { .. } => break,
                _ => {}
            }
        }
        let _ = conn.disconnect().await;
        anyhow::Ok(names)
    };
    match tokio::time::timeout(Duration::from_secs(15), lookup).await {
        Ok(Ok(names)) => names,
        Ok(Err(e)) => {
            eprintln!("channel names unavailable ({e:#}); showing channel IDs");
            BTreeMap::new()
        }
        Err(_) => {
            eprintln!("channel names timed out; showing channel IDs");
            BTreeMap::new()
        }
    }
}

fn folder_dir(community: &str, name: &str) -> PathBuf {
    root().join(community).join(name)
}

pub async fn list(config: &Config, registry_path: &Path) -> Result<()> {
    let registry = Registry::load(registry_path)?;
    if registry.folders.is_empty() {
        println!("no Folders");
        return Ok(());
    }
    let mut names = BTreeMap::new();
    for community in communities(config) {
        if registry.folders.iter().any(|f| f.community == community) {
            names.extend(channel_names(config, &community).await);
        }
    }
    let rows: Vec<(String, String)> = sorted(&registry.folders, &names)
        .into_iter()
        .map(|f| {
            (
                label(f, &names),
                folder_dir(&f.community, &f.name).display().to_string(),
            )
        })
        .collect();
    let width = rows.iter().map(|(l, _)| l.chars().count()).max().unwrap_or(0);
    for (label, path) in rows {
        println!("{label:width$}  {path}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn folder(community: &str, name: &str, channel: &str) -> Folder {
        Folder {
            community: community.into(),
            name: name.into(),
            channel: channel.into(),
            owner: None,
        }
    }

    #[test]
    fn a_community_is_its_relay_host() {
        assert_eq!(community_of("wss://Buzz.Example.org").unwrap(), "buzz.example.org");
        assert_eq!(community_of("wss://localhost:8443/").unwrap(), "localhost:8443");
        assert!(community_of("https://x").is_err());
    }

    #[test]
    fn folders_are_shown_and_sorted_channel_first() {
        let a = "11111111-1111-1111-1111-111111111111";
        let b = "22222222-2222-2222-2222-222222222222";
        let folders = vec![
            folder("c", "zeta", a),
            folder("c", "data", b),
            folder("c", "alpha", a),
        ];
        let names = BTreeMap::from([(a.to_string(), "research".to_string())]);
        let shown: Vec<String> = sorted(&folders, &names)
            .into_iter()
            .map(|f| label(f, &names))
            .collect();
        assert_eq!(
            shown,
            [
                format!("#{b} · data"),
                "#research · alpha".to_string(),
                "#research · zeta".to_string(),
            ]
        );
    }
}
