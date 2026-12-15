//! Files root reads and writes in folders another user owns (the API's
//! state, `auth`, `instructions`): that user can put a symlink at any name
//! there, so nothing here opens through one. A write goes to a fresh name
//! beside the file, made with `O_EXCL | O_NOFOLLOW`, owned and moded by its
//! handle, then renamed over the file (a rename replaces a link, never its
//! target).

use std::ffi::OsString;
use std::io::{Read, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use nix::unistd::{fchown, Gid, Uid};

/// `bytes` at `path`, with `owner`, `group` (None keeps the writer's) and
/// `mode`.
pub fn put(
    path: &Path,
    bytes: &[u8],
    owner: Option<Uid>,
    group: Option<Gid>,
    mode: u32,
) -> Result<()> {
    let tmp = beside(path, "new");
    match std::fs::remove_file(&tmp) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            return Err(e).with_context(|| format!("removing {}", tmp.display()))
        }
        _ => {}
    }
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(mode)
        .custom_flags(nix::libc::O_NOFOLLOW)
        .open(&tmp)
        .with_context(|| format!("creating {}", tmp.display()))?;
    file.write_all(bytes)?;
    if owner.is_some() || group.is_some() {
        fchown(&file, owner, group).with_context(|| format!("chown {}", tmp.display()))?;
    }
    file.set_permissions(std::fs::Permissions::from_mode(mode))?;
    drop(file);
    std::fs::rename(&tmp, path).with_context(|| format!("writing {}", path.display()))
}

/// The regular file at `path`, never read through a link.
pub fn read(path: &Path) -> std::io::Result<Vec<u8>> {
    let mut file = open(path)?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    Ok(bytes)
}

/// The regular file at `path` given `owner`, `group` and (when given) `mode`,
/// by its handle: a link there, or anything but a file, is an error.
pub fn own(path: &Path, owner: Option<Uid>, group: Option<Gid>, mode: Option<u32>) -> Result<()> {
    let file = open(path).with_context(|| format!("opening {}", path.display()))?;
    fchown(&file, owner, group).with_context(|| format!("chown {}", path.display()))?;
    if let Some(mode) = mode {
        file.set_permissions(std::fs::Permissions::from_mode(mode))?;
    }
    Ok(())
}

fn open(path: &Path) -> std::io::Result<std::fs::File> {
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK | nix::libc::O_NOCTTY)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("{} is not a file", path.display()),
        ));
    }
    Ok(file)
}

/// `<name>.<suffix>` beside `path`.
fn beside(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.file_name().map(OsString::from).unwrap_or_default();
    name.push(".");
    name.push(suffix);
    path.with_file_name(name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{symlink, MetadataExt};

    /// Links left at the file's name and at its temporary name are replaced
    /// or refused, and what they point at is never written, read or re-owned.
    #[test]
    fn links_are_never_followed() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let host = outside.path().join("host");
        std::fs::write(&host, "host file").unwrap();
        std::fs::set_permissions(&host, std::fs::Permissions::from_mode(0o600)).unwrap();
        let path = dir.path().join("task-result.json");
        symlink(&host, &path).unwrap();
        symlink(&host, dir.path().join("task-result.json.new")).unwrap();

        assert!(read(&path).is_err());
        assert!(own(&path, None, None, Some(0o644)).is_err());
        put(&path, b"answer", None, None, 0o640).unwrap();

        assert_eq!(std::fs::read_to_string(&host).unwrap(), "host file");
        assert_eq!(std::fs::metadata(&host).unwrap().mode() & 0o777, 0o600);
        assert_eq!(read(&path).unwrap(), b"answer");
        assert_eq!(std::fs::metadata(&path).unwrap().mode() & 0o777, 0o640);
    }
}
