//! Folders: shared, unversioned directories bound to a channel, for data that
//! doesn't belong in git. Members make, bind and delete them in the web app;
//! the web client's folder server (buzz-web `server/files/folders.ts`)
//! keeps their list (the config's `folders`) and their directories,
//! `<root>/<community>/<name>/`, all of the `buzz-folders` group (the folder
//! server and the admin user). An agent reaches a Folder only through its
//! ACL, which names the agents that are members of its channel
//! (`buzz-agents folder-access`, root, every few seconds), as the relay gates
//! repositories. buzz-acp tells an agent the Folders of the turn's channel.
//! Here they are only listed, channel first: `#research · data`.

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

/// The agents' Unix users (uids) that may read and write each Folder
/// (`<root>/<community>/<name>`); a Folder not listed gets none.
pub type Grants = BTreeMap<PathBuf, Vec<u32>>;

/// Every Folder file `OWNER`'s and the group's, readable and writable by the
/// group, whatever an agent or a restore left: the root 2755, each
/// community's folder 2750, Folders and their folders 2770. With `grants`,
/// each Folder's files and folders also get their ACL: read and write for
/// the agents listed, and, on folders, the same as the default for what is
/// made in them; a community's folder lets the agents of any of its Folders
/// pass through (`--x`), so none lists another community's Folders or the
/// names of Folders it isn't in. Without, ACLs stay as they are. `only` limits the walk to
/// those Folders. Root: `folder-access` for the Folders whose members
/// changed, the collector every minute for all, so a file an agent wrote
/// 640 or moved in is shared again shortly.
pub fn normalize(
    grants: Option<&Grants>,
    only: Option<&std::collections::BTreeSet<PathBuf>>,
) -> Result<()> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let (Some(owner), Some(group)) = (
        nix::unistd::User::from_name(OWNER)?.map(|u| u.uid.as_raw()),
        nix::unistd::Group::from_name(GROUP)?.map(|g| g.gid.as_raw()),
    ) else {
        return Ok(());
    };
    struct Walk<'a> {
        owner: u32,
        group: u32,
        grants: Option<&'a Grants>,
        only: Option<&'a std::collections::BTreeSet<PathBuf>>,
    }
    fn walk(path: &Path, depth: usize, agents: Option<&[u32]>, w: &Walk) -> Result<()> {
        let Ok(meta) = std::fs::symlink_metadata(path) else {
            return Ok(());
        };
        if meta.file_type().is_symlink() {
            return Ok(());
        }
        if depth == 2 && w.only.is_some_and(|only| !only.contains(path)) {
            return Ok(());
        }
        if meta.uid() != w.owner || meta.gid() != w.group {
            nix::unistd::chown(
                path,
                Some(nix::unistd::Uid::from_raw(w.owner)),
                Some(nix::unistd::Gid::from_raw(w.group)),
            )?;
        }
        let mode = meta.mode() & 0o7777;
        let wanted = match (meta.is_dir(), depth) {
            (true, 0) => 0o2755,
            (true, 1) => 0o2750,
            (true, _) => mode | 0o2770,
            (false, _) => mode | 0o660,
        };
        if wanted != mode {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(wanted))?;
        }
        if let (1, Some(grants)) = (depth, w.grants) {
            let through: Vec<u32> = grants
                .iter()
                .filter(|(folder, _)| folder.parent() == Some(path))
                .flat_map(|(_, uids)| uids.iter().copied())
                .collect();
            acl::set_passage(path, wanted, &through)?;
        }
        // A Folder's own folder decides for everything in it.
        let agents = match (depth, w.grants) {
            (2, Some(grants)) => Some(grants.get(path).map_or(&[][..], Vec::as_slice)),
            _ => agents,
        };
        if let Some(agents) = agents.filter(|_| depth >= 2) {
            acl::set(path, wanted, meta.is_dir(), agents)?;
        }
        if meta.is_dir() {
            for entry in std::fs::read_dir(path)? {
                walk(&entry?.path(), depth + 1, agents, w)?;
            }
        }
        Ok(())
    }
    let w = Walk {
        owner,
        group,
        grants,
        only,
    };
    walk(&root(), 0, None, &w)
}

/// A Unix user (an agent being deleted) out of every Folder's ACL, so a new
/// agent given its number later reaches nothing through it. Root.
pub fn forget(uid: u32) -> Result<()> {
    fn walk(path: &Path, depth: usize, uid: u32) -> Result<()> {
        let Ok(meta) = std::fs::symlink_metadata(path) else {
            return Ok(());
        };
        if meta.file_type().is_symlink() {
            return Ok(());
        }
        if depth >= 2 {
            acl::forget(path, uid)?;
        }
        if meta.is_dir() {
            for entry in std::fs::read_dir(path)? {
                walk(&entry?.path(), depth + 1, uid)?;
            }
        }
        Ok(())
    }
    walk(&root(), 0, uid)
}

/// POSIX ACLs as Linux keeps them, in the `system.posix_acl_access` and
/// `system.posix_acl_default` attributes: version 2, then (tag, permissions,
/// id) entries sorted by tag and id.
mod acl {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    use std::path::Path;

    use anyhow::{Context, Result};
    use nix::libc;

    const ACCESS: &str = "system.posix_acl_access";
    const DEFAULT: &str = "system.posix_acl_default";
    const USER_OBJ: u16 = 0x01;
    const USER: u16 = 0x02;
    const GROUP_OBJ: u16 = 0x04;
    const MASK: u16 = 0x10;
    const OTHER: u16 = 0x20;
    const NO_ID: u32 = u32::MAX;

    /// The ACL for `agents` on top of `mode`, each with the group's
    /// permissions; None when there are no agents (the mode alone says it
    /// all).
    pub fn encode(mode: u32, agents: &[u32]) -> Option<Vec<u8>> {
        encode_as(mode, agents, ((mode >> 3) & 7) as u16)
    }

    fn encode_as(mode: u32, agents: &[u32], perm: u16) -> Option<Vec<u8>> {
        if agents.is_empty() {
            return None;
        }
        let group = ((mode >> 3) & 7) as u16;
        let mut ids = agents.to_vec();
        ids.sort_unstable();
        ids.dedup();
        let mut entries = vec![(USER_OBJ, ((mode >> 6) & 7) as u16, NO_ID)];
        entries.extend(ids.into_iter().map(|id| (USER, perm, id)));
        entries.push((GROUP_OBJ, group, NO_ID));
        entries.push((MASK, group, NO_ID));
        entries.push((OTHER, (mode & 7) as u16, NO_ID));
        let mut bytes = 2u32.to_le_bytes().to_vec();
        for (tag, perm, id) in entries {
            bytes.extend(tag.to_le_bytes());
            bytes.extend(perm.to_le_bytes());
            bytes.extend(id.to_le_bytes());
        }
        Some(bytes)
    }

    fn read(path: &CString, name: &CString) -> Option<Vec<u8>> {
        let mut buf = vec![0u8; 4096];
        // SAFETY: the buffer outlives the call and its length is passed.
        let n = unsafe {
            libc::lgetxattr(path.as_ptr(), name.as_ptr(), buf.as_mut_ptr().cast(), buf.len())
        };
        (n >= 0).then(|| {
            buf.truncate(n as usize);
            buf
        })
    }

    fn write(path: &CString, name: &CString, value: Option<&[u8]>) -> std::io::Result<()> {
        // SAFETY: valid C strings and a slice whose length is passed.
        let done = unsafe {
            match value {
                Some(v) => libc::lsetxattr(path.as_ptr(), name.as_ptr(), v.as_ptr().cast(), v.len(), 0),
                None => libc::lremovexattr(path.as_ptr(), name.as_ptr()),
            }
        };
        if done == 0 {
            return Ok(());
        }
        let e = std::io::Error::last_os_error();
        // Removing what isn't there is done.
        if value.is_none() && e.raw_os_error() == Some(libc::ENODATA) {
            return Ok(());
        }
        Err(e)
    }

    /// A community's folder: `agents` may pass through (`--x`) but not list
    /// it; no default, so a Folder made in it gets its own.
    pub fn set_passage(path: &Path, mode: u32, agents: &[u32]) -> Result<()> {
        let c = CString::new(path.as_os_str().as_bytes())?;
        let n = CString::new(ACCESS)?;
        let value = encode_as(mode, agents, 1);
        if read(&c, &n) != value {
            write(&c, &n, value.as_deref())
                .with_context(|| format!("setting {ACCESS} on {}", path.display()))?;
        }
        Ok(())
    }

    /// `path`'s ACL for `agents` (and, on a folder, the default for what is
    /// made in it); written only when it differs.
    pub fn set(path: &Path, mode: u32, dir: bool, agents: &[u32]) -> Result<()> {
        let c = CString::new(path.as_os_str().as_bytes())?;
        let mut wanted = vec![(ACCESS, encode(mode, agents))];
        if dir {
            // What agents or the folder server make in it: shared within the
            // group and the agents, nobody else.
            wanted.push((DEFAULT, encode(0o770, agents)));
        }
        for (name, value) in wanted {
            let n = CString::new(name)?;
            if read(&c, &n) != value {
                write(&c, &n, value.as_deref())
                    .with_context(|| format!("setting {name} on {}", path.display()))?;
            }
        }
        Ok(())
    }

    /// `uid`'s entries out of `path`'s ACLs; an ACL left with no user
    /// entries goes (the mode says the rest).
    pub fn forget(path: &Path, uid: u32) -> Result<()> {
        let c = CString::new(path.as_os_str().as_bytes())?;
        for name in [ACCESS, DEFAULT] {
            let n = CString::new(name)?;
            let Some(bytes) = read(&c, &n) else { continue };
            let Some(kept) = without(&bytes, uid) else { continue };
            write(&c, &n, kept.as_deref())
                .with_context(|| format!("setting {name} on {}", path.display()))?;
        }
        Ok(())
    }

    /// The ACL without `uid`: None when it isn't in it, Some(None) when no
    /// user entries remain.
    fn without(bytes: &[u8], uid: u32) -> Option<Option<Vec<u8>>> {
        let entry = |e: &[u8]| {
            (
                u16::from_le_bytes([e[0], e[1]]),
                u32::from_le_bytes([e[4], e[5], e[6], e[7]]),
            )
        };
        let entries: Vec<&[u8]> = bytes.get(4..)?.chunks(8).filter(|e| e.len() == 8).collect();
        if !entries.iter().any(|e| entry(e) == (USER, uid)) {
            return None;
        }
        let kept: Vec<&[u8]> = entries.into_iter().filter(|e| entry(e) != (USER, uid)).collect();
        if !kept.iter().any(|e| entry(e).0 == USER) {
            return Some(None);
        }
        let mut out = bytes[..4].to_vec();
        for e in kept {
            out.extend_from_slice(e);
        }
        Some(Some(out))
    }

    #[cfg(test)]
    mod tests {
        #[test]
        fn the_kernel_takes_the_acls_and_reads_them_back() {
            let dir = tempfile::tempdir().unwrap();
            let file = dir.path().join("data.csv");
            std::fs::write(&file, "x").unwrap();
            let me = nix::unistd::geteuid().as_raw();
            // Ours to set without root; a filesystem without ACLs skips.
            if let Err(e) = super::set(dir.path(), 0o2770, true, &[me + 1]) {
                let unsupported = e
                    .chain()
                    .filter_map(|c| c.downcast_ref::<std::io::Error>())
                    .any(|io| io.raw_os_error() == Some(nix::libc::EOPNOTSUPP));
                assert!(unsupported, "{e:#}");
                return;
            }
            super::set(&file, 0o660, false, &[me + 1]).unwrap();
            let path = std::ffi::CString::new(file.to_str().unwrap()).unwrap();
            let name = std::ffi::CString::new(super::ACCESS).unwrap();
            assert_eq!(super::read(&path, &name), super::encode(0o660, &[me + 1]));
            super::forget(&file, me + 1).unwrap();
            assert_eq!(super::read(&path, &name), None);
        }

        #[test]
        fn a_community_folder_only_lets_its_agents_through() {
            let bytes = super::encode_as(0o2750, &[1001], 1).unwrap();
            let perms: Vec<u16> = bytes[4..]
                .chunks(8)
                .map(|e| u16::from_le_bytes([e[2], e[3]]))
                .collect();
            // owner rwx, the agent --x, group and mask r-x, others nothing
            assert_eq!(perms, vec![7, 1, 5, 5, 0]);
        }

        #[test]
        fn a_forgotten_user_leaves_the_acl() {
            let both = super::encode(0o660, &[1001, 1002]).unwrap();
            let one = super::encode(0o660, &[1002]).unwrap();
            assert_eq!(super::without(&both, 1001), Some(Some(one.clone())));
            assert_eq!(super::without(&one, 1002), Some(None));
            assert_eq!(super::without(&one, 1003), None);
        }

        #[test]
        fn an_acl_lists_its_agents_between_owner_and_group() {
            assert_eq!(super::encode(0o2770, &[]), None);
            let bytes = super::encode(0o660, &[1002, 1001, 1002]).unwrap();
            let entries: Vec<(u16, u16, u32)> = bytes[4..]
                .chunks(8)
                .map(|e| {
                    (
                        u16::from_le_bytes([e[0], e[1]]),
                        u16::from_le_bytes([e[2], e[3]]),
                        u32::from_le_bytes([e[4], e[5], e[6], e[7]]),
                    )
                })
                .collect();
            let none = u32::MAX;
            assert_eq!(
                entries,
                vec![(1, 6, none), (2, 6, 1001), (2, 6, 1002), (4, 6, none), (16, 6, none), (32, 0, none)]
            );
        }
    }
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
