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
use serde::{Deserialize, Serialize};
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

/// An agent's Unix user in a Folder, and whether it may change what is there
/// or only read it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Reach {
    pub uid: u32,
    pub writes: bool,
}

/// The agents that reach each Folder (`<root>/<community>/<name>`); a Folder
/// not listed gets none.
pub type Grants = BTreeMap<PathBuf, Vec<Reach>>;

/// Every Folder file `OWNER`'s and the group's, readable and writable by the
/// group, whatever an agent or a restore left: the root 2755, each
/// community's folder 2750, Folders and their folders 2770. With `grants`,
/// each Folder's files and folders also get their ACL: read, and write where
/// they may, for the agents listed, and, on folders, the same as the default
/// for what is made in them; a community's folder lets the agents of any of its Folders
/// pass through (`--x`), so none lists another community's Folders or the
/// names of Folders it isn't in. Without, ACLs stay as they are. `only` limits the walk to
/// those Folders. Root: `folder-access` for the Folders whose members
/// changed, the collector every minute for all, so a file an agent wrote
/// 640 or moved in is shared again shortly.
pub fn normalize(
    grants: Option<&Grants>,
    only: Option<&std::collections::BTreeSet<PathBuf>>,
) -> Result<()> {
    let (Some(owner), Some(group)) = (
        nix::unistd::User::from_name(OWNER)?.map(|u| u.uid.as_raw()),
        nix::unistd::Group::from_name(GROUP)?.map(|g| g.gid.as_raw()),
    ) else {
        return Ok(());
    };
    normalize_in(&root(), owner, group, grants, only)
}

fn normalize_in(
    root: &Path,
    owner: u32,
    group: u32,
    grants: Option<&Grants>,
    only: Option<&std::collections::BTreeSet<PathBuf>>,
) -> Result<()> {
    struct Walk<'a> {
        owner: u32,
        group: u32,
        grants: Option<&'a Grants>,
        only: Option<&'a std::collections::BTreeSet<PathBuf>>,
    }
    fn walk(
        entry: Entry,
        path: &Path,
        depth: usize,
        agents: Option<&[Reach]>,
        w: &Walk,
    ) -> Result<()> {
        if depth == 2 && w.only.is_some_and(|only| !only.contains(path)) {
            return Ok(());
        }
        let stat = entry.stat;
        if stat.st_uid != w.owner || stat.st_gid != w.group {
            nix::unistd::fchown(
                &entry.fd,
                Some(nix::unistd::Uid::from_raw(w.owner)),
                Some(nix::unistd::Gid::from_raw(w.group)),
            )
            .with_context(|| format!("owning {}", path.display()))?;
        }
        let mode = stat.st_mode & 0o7777;
        let wanted = match (entry.is_dir(), depth) {
            (true, 0) => 0o2755,
            (true, 1) => 0o2750,
            (true, _) => mode | 0o2770,
            (false, _) => mode | 0o660,
        };
        if wanted != mode {
            nix::sys::stat::fchmod(&entry.fd, nix::sys::stat::Mode::from_bits_truncate(wanted))
                .with_context(|| format!("setting the mode of {}", path.display()))?;
        }
        if let (1, Some(grants)) = (depth, w.grants) {
            let through: Vec<u32> = grants
                .iter()
                .filter(|(folder, _)| folder.parent() == Some(path))
                .flat_map(|(_, agents)| agents.iter().map(|agent| agent.uid))
                .collect();
            acl::set_passage(&entry.fd, path, wanted, &through)?;
        }
        // A Folder's own folder decides for everything in it.
        let agents = match (depth, w.grants) {
            (2, Some(grants)) => Some(grants.get(path).map_or(&[][..], Vec::as_slice)),
            _ => agents,
        };
        if let Some(agents) = agents.filter(|_| depth >= 2) {
            acl::set(&entry.fd, path, wanted, entry.is_dir(), agents)?;
        }
        if entry.is_dir() {
            for name in entry.names()? {
                if let Some(child) = entry.child(&name)? {
                    walk(child, &path.join(name), depth + 1, agents, w)?;
                }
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
    match Entry::open(None, root)? {
        Some(entry) => walk(entry, root, 0, None, &w),
        None => Ok(()),
    }
}

/// A Unix user (an agent being deleted) out of every Folder's ACL, so a new
/// agent given its number later reaches nothing through it. Root.
pub fn forget(uid: u32) -> Result<()> {
    fn walk(entry: Entry, path: &Path, depth: usize, uid: u32) -> Result<()> {
        if depth >= 2 {
            acl::forget(&entry.fd, path, uid)?;
        }
        if entry.is_dir() {
            for name in entry.names()? {
                if let Some(child) = entry.child(&name)? {
                    walk(child, &path.join(name), depth + 1, uid)?;
                }
            }
        }
        Ok(())
    }
    let root = root();
    match Entry::open(None, &root)? {
        Some(entry) => walk(entry, &root, 0, uid),
        None => Ok(()),
    }
}

/// A file or folder of a Folder tree, held open. Agents can rename and
/// replace what is in their Folders at any moment, so root changes only
/// what it opened, never a path looked up again: a symlink is never opened,
/// and a folder swapped for one after its listing is not followed.
pub(crate) struct Entry {
    pub(crate) fd: std::os::fd::OwnedFd,
    pub(crate) stat: nix::sys::stat::FileStat,
}

impl Entry {
    /// `name` in `dir` (or a path, without one); None when it is gone, a
    /// symlink, or neither a file nor a folder.
    pub(crate) fn open(dir: Option<&std::os::fd::OwnedFd>, name: &Path) -> Result<Option<Self>> {
        use nix::errno::Errno;
        use nix::fcntl::OFlag;
        let flags = OFlag::O_RDONLY
            | OFlag::O_NOFOLLOW
            | OFlag::O_NONBLOCK
            | OFlag::O_NOCTTY
            | OFlag::O_CLOEXEC;
        let none = nix::sys::stat::Mode::empty();
        let opened = match dir {
            Some(dir) => nix::fcntl::openat(dir, name, flags, none),
            None => nix::fcntl::open(name, flags, none),
        };
        let fd = match opened {
            Ok(fd) => fd,
            Err(Errno::ENOENT | Errno::ELOOP | Errno::ENXIO | Errno::ENOTDIR) => return Ok(None),
            Err(e) => return Err(e).with_context(|| format!("opening {}", name.display())),
        };
        let stat = nix::sys::stat::fstat(&fd)?;
        let kind = stat.st_mode & nix::libc::S_IFMT;
        if kind != nix::libc::S_IFDIR && kind != nix::libc::S_IFREG {
            return Ok(None);
        }
        Ok(Some(Self { fd, stat }))
    }

    pub(crate) fn is_dir(&self) -> bool {
        self.stat.st_mode & nix::libc::S_IFMT == nix::libc::S_IFDIR
    }

    /// The names in this folder now; each is opened relative to it only
    /// when its turn comes, so a large folder holds one descriptor at a time.
    pub(crate) fn names(&self) -> Result<Vec<std::ffi::OsString>> {
        use std::os::unix::ffi::OsStrExt;
        let mut names = Vec::new();
        for item in nix::dir::Dir::from_fd(self.fd.try_clone()?)? {
            let name = item?.file_name().to_bytes().to_vec();
            if name != b"." && name != b".." {
                names.push(std::ffi::OsString::from(std::ffi::OsStr::from_bytes(&name)));
            }
        }
        Ok(names)
    }

    pub(crate) fn child(&self, name: &std::ffi::OsStr) -> Result<Option<Entry>> {
        Self::open(Some(&self.fd), Path::new(name))
    }
}

/// POSIX ACLs as Linux keeps them, in the `system.posix_acl_access` and
/// `system.posix_acl_default` attributes: version 2, then (tag, permissions,
/// id) entries sorted by tag and id.
mod acl {
    use std::collections::BTreeMap;
    use std::ffi::CString;
    use std::os::fd::{AsFd, AsRawFd, BorrowedFd};
    use std::path::Path;

    use anyhow::{Context, Result};
    use nix::libc;

    use super::Reach;

    const ACCESS: &str = "system.posix_acl_access";
    const DEFAULT: &str = "system.posix_acl_default";
    const USER_OBJ: u16 = 0x01;
    const USER: u16 = 0x02;
    const GROUP_OBJ: u16 = 0x04;
    const MASK: u16 = 0x10;
    const OTHER: u16 = 0x20;
    const NO_ID: u32 = u32::MAX;

    const WRITE: u16 = 2;

    /// The ACL for `agents` on top of `mode`, each with the group's
    /// permissions, less writing for those that only read; None when there
    /// are no agents (the mode alone says it all).
    pub fn encode(mode: u32, agents: &[Reach]) -> Option<Vec<u8>> {
        let group = ((mode >> 3) & 7) as u16;
        let users = agents
            .iter()
            .map(|agent| (agent.uid, if agent.writes { group } else { group & !WRITE }));
        encode_as(mode, users)
    }

    fn encode_as(mode: u32, users: impl Iterator<Item = (u32, u16)>) -> Option<Vec<u8>> {
        let users: BTreeMap<u32, u16> = users.collect();
        if users.is_empty() {
            return None;
        }
        let group = ((mode >> 3) & 7) as u16;
        let mut entries = vec![(USER_OBJ, ((mode >> 6) & 7) as u16, NO_ID)];
        entries.extend(users.into_iter().map(|(id, perm)| (USER, perm, id)));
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

    fn read(fd: BorrowedFd, name: &CString) -> Option<Vec<u8>> {
        let mut buf = vec![0u8; 4096];
        // SAFETY: the buffer outlives the call and its length is passed.
        let n = unsafe {
            libc::fgetxattr(
                fd.as_raw_fd(),
                name.as_ptr(),
                buf.as_mut_ptr().cast(),
                buf.len(),
            )
        };
        (n >= 0).then(|| {
            buf.truncate(n as usize);
            buf
        })
    }

    fn write(fd: BorrowedFd, name: &CString, value: Option<&[u8]>) -> std::io::Result<()> {
        // SAFETY: a valid C string and a slice whose length is passed.
        let done = unsafe {
            match value {
                Some(v) => {
                    libc::fsetxattr(fd.as_raw_fd(), name.as_ptr(), v.as_ptr().cast(), v.len(), 0)
                }
                None => libc::fremovexattr(fd.as_raw_fd(), name.as_ptr()),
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
    pub fn set_passage(fd: impl AsFd, path: &Path, mode: u32, agents: &[u32]) -> Result<()> {
        let fd = fd.as_fd();
        let n = CString::new(ACCESS)?;
        let value = encode_as(mode, agents.iter().map(|uid| (*uid, 1)));
        if read(fd, &n) != value {
            write(fd, &n, value.as_deref())
                .with_context(|| format!("setting {ACCESS} on {}", path.display()))?;
        }
        Ok(())
    }

    /// `path`'s ACL for `agents` (and, on a folder, the default for what is
    /// made in it); written only when it differs.
    pub fn set(fd: impl AsFd, path: &Path, mode: u32, dir: bool, agents: &[Reach]) -> Result<()> {
        let fd = fd.as_fd();
        let mut wanted = vec![(ACCESS, encode(mode, agents))];
        if dir {
            // What agents or the folder server make in it: shared within the
            // group and the agents, nobody else.
            wanted.push((DEFAULT, encode(0o770, agents)));
        }
        for (name, value) in wanted {
            let n = CString::new(name)?;
            if read(fd, &n) != value {
                write(fd, &n, value.as_deref())
                    .with_context(|| format!("setting {name} on {}", path.display()))?;
            }
        }
        Ok(())
    }

    /// `uid`'s entries out of `path`'s ACLs; an ACL left with no user
    /// entries goes (the mode says the rest).
    pub fn forget(fd: impl AsFd, path: &Path, uid: u32) -> Result<()> {
        let fd = fd.as_fd();
        for name in [ACCESS, DEFAULT] {
            let n = CString::new(name)?;
            let Some(bytes) = read(fd, &n) else { continue };
            let Some(kept) = without(&bytes, uid) else { continue };
            write(fd, &n, kept.as_deref())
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
        use super::Reach;

        fn writers<const N: usize>(uids: [u32; N]) -> [Reach; N] {
            uids.map(|uid| Reach { uid, writes: true })
        }

        #[test]
        fn the_kernel_takes_the_acls_and_reads_them_back() {
            let dir = tempfile::tempdir().unwrap();
            let file = dir.path().join("data.csv");
            std::fs::write(&file, "x").unwrap();
            let me = nix::unistd::geteuid().as_raw();
            let folder = std::fs::File::open(dir.path()).unwrap();
            // Ours to set without root; a filesystem without ACLs skips.
            if let Err(e) = super::set(&folder, dir.path(), 0o2770, true, &writers([me + 1])) {
                let unsupported = e
                    .chain()
                    .filter_map(|c| c.downcast_ref::<std::io::Error>())
                    .any(|io| io.raw_os_error() == Some(nix::libc::EOPNOTSUPP));
                assert!(unsupported, "{e:#}");
                return;
            }
            let opened = std::fs::File::open(&file).unwrap();
            super::set(&opened, &file, 0o660, false, &writers([me + 1])).unwrap();
            let name = std::ffi::CString::new(super::ACCESS).unwrap();
            use std::os::fd::AsFd;
            assert_eq!(
                super::read(opened.as_fd(), &name),
                super::encode(0o660, &writers([me + 1]))
            );
            super::forget(&opened, &file, me + 1).unwrap();
            assert_eq!(super::read(opened.as_fd(), &name), None);
        }

        #[test]
        fn a_community_folder_only_lets_its_agents_through() {
            let bytes = super::encode_as(0o2750, [(1001, 1)].into_iter()).unwrap();
            let perms: Vec<u16> = bytes[4..]
                .chunks(8)
                .map(|e| u16::from_le_bytes([e[2], e[3]]))
                .collect();
            // owner rwx, the agent --x, group and mask r-x, others nothing
            assert_eq!(perms, vec![7, 1, 5, 5, 0]);
        }

        #[test]
        fn a_forgotten_user_leaves_the_acl() {
            let both = super::encode(0o660, &writers([1001, 1002])).unwrap();
            let one = super::encode(0o660, &writers([1002])).unwrap();
            assert_eq!(super::without(&both, 1001), Some(Some(one.clone())));
            assert_eq!(super::without(&one, 1002), Some(None));
            assert_eq!(super::without(&one, 1003), None);
        }

        #[test]
        fn an_acl_lists_its_agents_between_owner_and_group() {
            assert_eq!(super::encode(0o2770, &[]), None);
            let [two, one] = writers([1002, 1001]);
            let reader = Reach { uid: 1003, writes: false };
            let bytes = super::encode(0o660, &[two, reader, one, two]).unwrap();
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
                vec![
                    (1, 6, none),
                    (2, 6, 1001),
                    (2, 6, 1002),
                    (2, 4, 1003),
                    (4, 6, none),
                    (16, 6, none),
                    (32, 0, none)
                ]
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

    /// Honest files are shared with the group; what a symlink points at,
    /// inside or outside the tree, is left alone.
    #[test]
    fn the_walk_shares_files_and_never_follows_a_symlink() {
        use std::os::unix::fs::{symlink, MetadataExt, PermissionsExt};
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let secret = outside.path().join("secret");
        std::fs::write(&secret, "x").unwrap();
        std::fs::set_permissions(&secret, std::fs::Permissions::from_mode(0o600)).unwrap();
        let folder = root.path().join("community").join("data");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o700)).unwrap();
        let file = folder.join("notes.txt");
        std::fs::write(&file, "x").unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
        symlink(&secret, folder.join("link")).unwrap();
        symlink(outside.path(), folder.join("dir-link")).unwrap();
        let mode = |path: &Path| std::fs::metadata(path).unwrap().mode() & 0o7777;

        let (uid, gid) = (
            nix::unistd::geteuid().as_raw(),
            nix::unistd::getegid().as_raw(),
        );
        normalize_in(root.path(), uid, gid, None, None).unwrap();

        assert_eq!(mode(&file), 0o660);
        assert_eq!(mode(&folder), 0o2770);
        assert_eq!(mode(&root.path().join("community")), 0o2750);
        assert_eq!(mode(&secret), 0o600);
        assert_eq!(mode(outside.path()) & 0o2000, 0);
    }

    #[test]
    fn a_community_is_its_relay_host() {
        assert_eq!(
            community_of("wss://Buzz.Example.org").unwrap(),
            "buzz.example.org"
        );
        assert_eq!(
            community_of("wss://localhost:8443/").unwrap(),
            "localhost:8443"
        );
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
