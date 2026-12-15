//! `buzz-agents hand-over <agent>`: root, before each start of an agent of a
//! preset harness (its unit's `ExecStartPre=+`). Copies the store's login
//! files into the agent's home, its own, and keeps the store's shared folders
//! writable by the harness's group, whatever mode the harness wrote them
//! with. A login the store no longer has is taken from the agent too, so it
//! stays down until the harness is signed in again.

use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::Path;
use std::time::SystemTime;

use anyhow::{Context, Result};
use nix::sys::stat::{fchmod, Mode};
use nix::unistd::{fchown, setfsgid, setfsuid, Gid, Uid, User};

use crate::config::Config;
use crate::folders::Entry;
use crate::harnesses::store_user;

/// A login read from the store, as root, before anything in the agent's
/// home is touched.
struct Login {
    file: &'static str,
    bytes: Option<Vec<u8>>,
    made: Option<SystemTime>,
}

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
    let read = |file: &'static str| -> Result<Login> {
        let from = store.join(file);
        match std::fs::read(&from) {
            Ok(bytes) => Ok(Login {
                file,
                made: std::fs::metadata(&from).and_then(|m| m.modified()).ok(),
                bytes: Some(bytes),
            }),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Login {
                file,
                bytes: None,
                made: None,
            }),
            Err(e) => Err(e).with_context(|| format!("reading {}", from.display())),
        }
    };
    let copies = preset
        .copy
        .iter()
        .map(|(_, file)| read(file))
        .collect::<Result<Vec<_>>>()?;
    let refreshed = preset
        .files
        .iter()
        .map(|file| read(file))
        .collect::<Result<Vec<_>>>()?;
    let home = config.home_for(agent);
    {
        let _agent = ActingAs::new(&user)?;
        for login in copies {
            let to = home.join(login.file);
            match login.bytes {
                Some(bytes) => put(&to, "new", &bytes, &user)?,
                None => {
                    let _ = std::fs::remove_file(&to);
                }
            }
        }
        // A login the harness refreshes: the store's when it's newer (a new
        // sign-in), else the agent's own, refreshed copy stays.
        for login in refreshed {
            let (Some(bytes), Some(made)) = (login.bytes, login.made) else {
                continue;
            };
            let to = home.join(login.file);
            if std::fs::metadata(&to)
                .and_then(|m| m.modified())
                .is_ok_and(|own| own >= made)
            {
                continue;
            }
            if let Some(parent) = to.parent() {
                std::fs::DirBuilder::new()
                    .recursive(true)
                    .mode(0o700)
                    .create(parent)?;
            }
            put(&to, "handover", &bytes, &user)?;
        }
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

/// This thread's filesystem identity is `user`'s until dropped: the agent
/// controls its home, so anything root opens there could be a link to a
/// file of the host's, and only the agent's own access must reach it.
struct ActingAs {
    uid: Uid,
    gid: Gid,
}

impl ActingAs {
    fn new(user: &User) -> Result<Self> {
        let gid = setfsgid(user.gid);
        let uid = setfsuid(user.uid);
        let acting = Self { uid, gid };
        anyhow::ensure!(
            setfsuid(user.uid) == user.uid && setfsgid(user.gid) == user.gid,
            "could not act as {}",
            user.name
        );
        Ok(acting)
    }
}

impl Drop for ActingAs {
    fn drop(&mut self) {
        setfsuid(self.uid);
        setfsgid(self.gid);
    }
}

/// `bytes` at `to`, the user's and 0600, by way of a fresh `to.<suffix>`:
/// whatever already has that name goes first, and the new one is created,
/// never opened through a link.
fn put(to: &Path, suffix: &str, bytes: &[u8], user: &User) -> Result<()> {
    let tmp = to.with_extension(suffix);
    match std::fs::remove_file(&tmp) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            return Err(e).with_context(|| format!("removing {}", tmp.display()))
        }
        _ => {}
    }
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(nix::libc::O_NOFOLLOW)
        .open(&tmp)
        .with_context(|| format!("creating {}", tmp.display()))?;
    file.write_all(bytes)?;
    fchown(&file, Some(user.uid), Some(user.gid))?;
    file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    std::fs::rename(&tmp, to)?;
    Ok(())
}

/// Everything under `path` in `group`, readable and writable by it; folders
/// setgid so what's added later joins the group. Agents write in these
/// folders, so root changes only what it opened, never through a symlink,
/// and a file keeps no setuid or setgid bit a change of group would grant.
pub fn group_writable(path: &Path, group: Gid) -> Result<()> {
    fn walk(entry: Entry, group: Gid) -> Result<()> {
        if entry.stat.st_gid != group.as_raw() {
            fchown(&entry.fd, None, Some(group))?;
        }
        let mode = entry.stat.st_mode & 0o7777;
        // Folders others may pass through (not list), so `status` sees the login.
        let wanted = if entry.is_dir() {
            mode | 0o2071
        } else {
            (mode & !0o6000) | 0o060
        };
        if wanted != mode {
            fchmod(&entry.fd, Mode::from_bits_truncate(wanted))?;
        }
        if entry.is_dir() {
            for name in entry.names()? {
                if let Some(child) = entry.child(&name)? {
                    walk(child, group)?;
                }
            }
        }
        Ok(())
    }
    match Entry::open(None, path)? {
        Some(entry) => walk(entry, group),
        None => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A link the agent left where the login's temporary file goes is
    /// replaced, never written through.
    #[test]
    fn a_planted_link_is_not_written_through() {
        use std::os::unix::fs::{symlink, MetadataExt};
        let home = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let target = outside.path().join("passwd");
        std::fs::write(&target, "host file").unwrap();
        let to = home.path().join("claude-token");
        symlink(&target, home.path().join("claude-token.new")).unwrap();
        let me = User::from_uid(nix::unistd::geteuid()).unwrap().unwrap();

        let _agent = ActingAs::new(&me).unwrap();
        put(&to, "new", b"token", &me).unwrap();

        assert_eq!(std::fs::read_to_string(&target).unwrap(), "host file");
        assert_eq!(std::fs::read(&to).unwrap(), b"token");
        assert!(!std::fs::symlink_metadata(&to)
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(std::fs::metadata(&to).unwrap().mode() & 0o777, 0o600);
    }

    /// A shared folder's walk never changes what a link in it points to,
    /// and drops a file's setgid bit rather than grant the store's group.
    #[test]
    fn the_shared_walk_never_follows_a_link() {
        use std::os::unix::fs::{symlink, MetadataExt};
        let shared = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let host = outside.path().join("host");
        std::fs::write(&host, "").unwrap();
        std::fs::set_permissions(&host, std::fs::Permissions::from_mode(0o600)).unwrap();
        symlink(&host, shared.path().join("link")).unwrap();
        symlink(outside.path(), shared.path().join("folder")).unwrap();
        let tool = shared.path().join("tool");
        std::fs::write(&tool, "").unwrap();
        std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o2755)).unwrap();
        let group = nix::unistd::getegid();

        group_writable(shared.path(), group).unwrap();

        assert_eq!(std::fs::metadata(&host).unwrap().mode() & 0o7777, 0o600);
        assert_eq!(
            std::fs::metadata(outside.path()).unwrap().mode() & 0o2000,
            0
        );
        assert_eq!(std::fs::metadata(&tool).unwrap().mode() & 0o7777, 0o775);
    }
}
