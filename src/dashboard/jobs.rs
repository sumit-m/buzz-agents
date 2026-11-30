//! `buzz-agents admin-job`: what the dashboard asks of root, one at a time
//! (`buzz-admin-job.service`, a oneshot the API starts). The API writes the
//! request into `JOB_REQUEST`; the job reports each step in `JOB_STATUS`.
//!
//! - download: `restic dump <snapshot> / --archive tar` into a pipe the API
//!   streams to the owner's browser.
//! - restore: a snapshot of the community as it is now (before-restore), the
//!   agents stopped, `restore.sh` (the stack goes down and comes back), the
//!   agents that ran started again.
//! - restore-folder: one Folder's files from a snapshot into
//!   `restored-<date>/` inside it; nothing is overwritten.

use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Stdio;

use anyhow::{bail, Context, Result};
use nix::sys::stat::Mode;
use nix::unistd::{chown, mkfifo, Group, User};
use serde::{Deserialize, Serialize};
use tokio::process::Command;

use super::backups::{unix_time, Paths};
use super::server::{now, read_json, write_json};
use super::{DOWNLOAD_PIPE, JOB_REQUEST, JOB_STATUS};
use crate::folders;
use crate::units::API_USER;

/// How long a download waits for the browser to start reading.
const READER_WAIT_SECS: u64 = 600;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "kebab-case", tag = "kind")]
pub enum Job {
    Download {
        snapshot: String,
    },
    Restore {
        snapshot: String,
    },
    RestoreFolder {
        snapshot: String,
        community: String,
        folder: String,
    },
}

impl Job {
    pub fn snapshot(&self) -> &str {
        match self {
            Job::Download { snapshot }
            | Job::Restore { snapshot }
            | Job::RestoreFolder { snapshot, .. } => snapshot,
        }
    }

    /// Snapshot IDs are hex; Folder names and communities are checked
    /// against the Folders list before anything runs.
    pub fn validate(&self) -> Result<()> {
        let id = self.snapshot();
        anyhow::ensure!(
            (8..=64).contains(&id.len()) && id.chars().all(|c| c.is_ascii_hexdigit()),
            "not a snapshot ID"
        );
        Ok(())
    }

    pub fn steps(&self) -> Vec<String> {
        match self {
            Job::Download { .. } => vec!["Downloading".into()],
            Job::Restore { .. } => vec![
                "Taking a snapshot of the community as it is now".into(),
                "Stopping Buzz and the agents".into(),
                "Restoring the data".into(),
                "Starting Buzz and the agents".into(),
            ],
            Job::RestoreFolder { .. } => vec!["Restoring the files".into()],
        }
    }
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Status {
    pub job: Option<Job>,
    /// running, done or failed.
    pub state: String,
    pub steps: Vec<String>,
    /// The step running, or that failed (0-based).
    pub step: usize,
    pub error: Option<String>,
    pub started: u64,
    pub finished: Option<u64>,
    /// restore-folder: where the files went.
    pub restored_to: Option<String>,
}

pub fn report(status: &Status) -> Result<()> {
    let target = super::path(JOB_STATUS);
    write_json(&target, status, 0o640)?;
    if nix::unistd::geteuid().is_root() {
        let api = Group::from_name(API_USER)?.map(|g| g.gid);
        chown(&target, None, api)?;
    }
    Ok(())
}

fn paths() -> Result<Paths> {
    let admin = std::env::var("BUZZ_ADMIN").context("BUZZ_ADMIN (the unit sets it)")?;
    let home = User::from_name(&admin)?
        .with_context(|| format!("no user {admin}"))?
        .dir;
    let env = std::fs::read_to_string(home.join(".config/buzz-server/.env")).unwrap_or_default();
    let backup_dir = env
        .lines()
        .find_map(|l| l.strip_prefix("BACKUP_DIR="))
        .map(|v| PathBuf::from(v.trim().trim_matches('"')))
        .unwrap_or_else(|| home.join(".local/share/buzz-backups"));
    Ok(Paths {
        admin,
        server: home.join("src/buzz-agents/server"),
        backup_dir,
    })
}

/// A server script as the admin user; its output goes to the journal.
async fn as_admin(paths: &Paths, script: &str, args: &[&str], dir: &Path) -> Result<()> {
    let status = super::as_admin(&paths.admin, paths.server.join(script))
        .args(args)
        .current_dir(dir)
        .status()
        .await
        .with_context(|| format!("running {script}"))?;
    if !status.success() {
        bail!("{script} failed ({status}); see journalctl -u buzz-admin-job");
    }
    Ok(())
}

pub async fn run(config: &crate::config::Config) -> Result<()> {
    let job: Job = read_json(&super::path(JOB_REQUEST)).context("no job request")?;
    job.validate()?;
    let paths = paths()?;
    let mut status = Status {
        steps: job.steps(),
        job: Some(job.clone()),
        state: "running".into(),
        started: now(),
        ..Status::default()
    };
    report(&status)?;
    let result = match &job {
        Job::Download { snapshot } => download(&paths, snapshot).await,
        Job::Restore { snapshot } => restore(&paths, snapshot, &mut status).await,
        Job::RestoreFolder {
            snapshot,
            community,
            folder,
        } => restore_folder(config, &paths, snapshot, community, folder)
            .await
            .map(|to| status.restored_to = Some(to)),
    };
    status.finished = Some(now());
    match &result {
        Ok(()) => status.state = "done".into(),
        Err(e) => {
            status.state = "failed".into();
            status.error = Some(format!("{e:#}"));
        }
    }
    report(&status)?;
    // The dashboard shows the outcome at once.
    let _ = Command::new("systemctl")
        .args(["start", "--no-block", super::COLLECT_UNIT])
        .status()
        .await;
    result
}

async fn download(paths: &Paths, snapshot: &str) -> Result<()> {
    let pipe_path = super::path(DOWNLOAD_PIPE);
    let pipe = pipe_path.as_path();
    let _ = std::fs::remove_file(pipe);
    mkfifo(pipe, Mode::from_bits_truncate(0o640)).context("making the download pipe")?;
    if nix::unistd::geteuid().is_root() {
        let api = Group::from_name(API_USER)?.map(|g| g.gid);
        chown(pipe, None, api)?;
    }
    // Wait for the API to open the other end.
    let started = now();
    let writer = loop {
        match std::fs::OpenOptions::new()
            .write(true)
            .custom_flags(nix::libc::O_NONBLOCK)
            .open(pipe)
        {
            Ok(file) => break file,
            Err(e) if e.raw_os_error() == Some(nix::libc::ENXIO) => {
                if now().saturating_sub(started) > READER_WAIT_SECS {
                    let _ = std::fs::remove_file(pipe);
                    bail!("the download wasn't started in time");
                }
                tokio::time::sleep(std::time::Duration::from_millis(250)).await;
            }
            Err(e) => return Err(e).context("opening the download pipe"),
        }
    };
    // Blocking writes from here on.
    let flags = nix::fcntl::fcntl(&writer, nix::fcntl::FcntlArg::F_GETFL)?;
    let mut flags = nix::fcntl::OFlag::from_bits_truncate(flags);
    flags.remove(nix::fcntl::OFlag::O_NONBLOCK);
    nix::fcntl::fcntl(&writer, nix::fcntl::FcntlArg::F_SETFL(flags))?;
    let status = super::as_admin(&paths.admin, paths.server.join("restic.sh"))
        .args(["--no-lock", "dump", snapshot, "/", "--archive", "tar"])
        .current_dir("/")
        .stdout(Stdio::from(writer))
        .status()
        .await
        .context("running restic dump")?;
    let _ = std::fs::remove_file(pipe);
    if !status.success() {
        bail!("restic dump failed ({status})");
    }
    Ok(())
}

async fn restore(paths: &Paths, snapshot: &str, status: &mut Status) -> Result<()> {
    status.step = 0;
    report(status)?;
    as_admin(
        paths,
        "backup.sh",
        &["--before-restore", snapshot],
        Path::new("/"),
    )
    .await?;

    status.step = 1;
    report(status)?;
    let running = running_agents().await;
    if !running.is_empty() {
        let mut stop = Command::new("systemctl");
        stop.arg("stop").args(&running);
        stop.status().await.context("stopping the agents")?;
    }

    status.step = 2;
    report(status)?;
    let restored = as_admin(paths, "restore.sh", &[snapshot, "--yes"], Path::new("/")).await;

    status.step = 3;
    report(status)?;
    if !running.is_empty() {
        let mut start = Command::new("systemctl");
        start.arg("start").args(&running);
        start.status().await.context("starting the agents")?;
    }
    if restored.is_err() {
        status.step = 2;
    }
    restored
}

/// The agent units running now, to start again after the restore.
async fn running_agents() -> Vec<String> {
    let Ok(output) = Command::new("systemctl")
        .args([
            "list-units",
            "--plain",
            "--no-legend",
            "--state=running",
            "buzz-agent@*.service",
        ])
        .output()
        .await
    else {
        return Vec::new();
    };
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| line.split_whitespace().next().map(str::to_string))
        .collect()
}

/// The job unit runs (a oneshot is "activating" until it finishes).
pub async fn job_running() -> bool {
    let Ok(output) = Command::new("systemctl")
        .args(["show", "-p", "ActiveState", "--value", super::JOB_UNIT])
        .output()
        .await
    else {
        return false;
    };
    matches!(
        String::from_utf8_lossy(&output.stdout).trim(),
        "active" | "activating" | "deactivating" | "reloading"
    )
}

/// A job reported as running whose unit has stopped (killed, or the machine
/// restarted) failed; says so, so the dashboard stops waiting.
pub async fn settle_dead_job() {
    let path = super::path(JOB_STATUS);
    let Some(mut status) = read_json::<Status>(&path) else {
        return;
    };
    if status.state != "running" {
        return;
    }
    if !job_running().await {
        status.state = "failed".into();
        status.error = Some("The job stopped before it finished".into());
        status.finished = Some(now());
        let _ = report(&status);
    }
}

/// `restored-2026-11-30`, or with `-2`… when that is taken.
fn free_name(folder: &Path, day: &str) -> PathBuf {
    let first = folder.join(format!("restored-{day}"));
    if !first.exists() {
        return first;
    }
    (2..)
        .map(|n| folder.join(format!("restored-{day}-{n}")))
        .find(|p| !p.exists())
        .expect("a free name")
}

async fn restore_folder(
    config: &crate::config::Config,
    paths: &Paths,
    snapshot: &str,
    community: &str,
    folder: &str,
) -> Result<String> {
    let registry = folders::Registry::load(&config.folders)?;
    anyhow::ensure!(
        registry
            .folders
            .iter()
            .any(|f| f.community == community && f.name == folder),
        "no Folder {folder} in {community}"
    );
    let root = folders::root();
    let live = root.join(community).join(folder);
    let from = format!("{}/{community}/{folder}", root.display());
    let databases = format!("/staging/sqlite{from}");

    // Read as the admin user into the backup folder, then moved in as root.
    let work = paths.backup_dir.join("restore-folder");
    let _ = super::as_admin(&paths.admin, "rm")
        .arg("-rf")
        .arg(&work)
        .status()
        .await;
    super::as_admin(&paths.admin, "mkdir")
        .args(["-p", "-m", "700"])
        .arg(&work)
        .status()
        .await?;
    let restored = as_admin(
        paths,
        "restic.sh",
        &[
            "restore",
            snapshot,
            "--include",
            &from,
            "--include",
            &databases,
            "--target",
            "out",
        ],
        &work,
    )
    .await;
    let result = async {
        restored?;
        let time = snapshot_day(paths, snapshot)
            .await
            .unwrap_or_else(|| "snapshot".into());
        let target = free_name(&live, &time);
        let files = work.join("out").join(from.trim_start_matches('/'));
        anyhow::ensure!(files.is_dir(), "the snapshot has no Folder {folder}");
        copy_tree(&files, &target)?;
        let db_copies = work.join("out").join(databases.trim_start_matches('/'));
        if db_copies.is_dir() {
            copy_tree(&db_copies, &target)?;
        }
        own_like(&live, &target)?;
        Ok(format!(
            "{folder}/{}/",
            target.file_name().unwrap_or_default().to_string_lossy()
        ))
    }
    .await;
    let _ = super::as_admin(&paths.admin, "rm")
        .arg("-rf")
        .arg(&work)
        .status()
        .await;
    result
}

/// The snapshot's UTC date, `2026-11-30`.
async fn snapshot_day(paths: &Paths, snapshot: &str) -> Option<String> {
    let output = super::as_admin(&paths.admin, paths.server.join("restic.sh"))
        .args(["--no-lock", "snapshots", "--json", snapshot])
        .current_dir("/")
        .output()
        .await
        .ok()?;
    let value: serde_json::Value = serde_json::from_slice(&output.stdout).ok()?;
    let time = unix_time(value.get(0)?.get("time")?.as_str()?)?;
    let days = time / 86_400;
    Some(civil_date(days as i64))
}

/// Days since 1970-01-01 → `YYYY-MM-DD`.
pub fn civil_date(days: i64) -> String {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02}")
}

/// Copies files and folders (no links), keeping what's already there.
fn copy_tree(from: &Path, to: &Path) -> Result<()> {
    std::fs::create_dir_all(to)?;
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        let target = to.join(entry.file_name());
        if kind.is_dir() {
            copy_tree(&entry.path(), &target)?;
        } else if kind.is_file() && !target.exists() {
            std::fs::copy(entry.path(), &target)
                .with_context(|| format!("copying {}", entry.path().display()))?;
        }
    }
    Ok(())
}

/// The Folder's owner and group on everything restored: folders 2770,
/// files 0660, as the folder server makes them.
fn own_like(folder: &Path, tree: &Path) -> Result<()> {
    use std::os::unix::fs::MetadataExt;
    let meta = std::fs::metadata(folder)?;
    let (uid, gid) = (
        nix::unistd::Uid::from_raw(meta.uid()),
        nix::unistd::Gid::from_raw(meta.gid()),
    );
    fn walk(path: &Path, uid: nix::unistd::Uid, gid: nix::unistd::Gid) -> Result<()> {
        chown(path, Some(uid), Some(gid))?;
        let meta = std::fs::symlink_metadata(path)?;
        if meta.is_dir() {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o2770))?;
            for entry in std::fs::read_dir(path)? {
                walk(&entry?.path(), uid, gid)?;
            }
        } else {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o660))?;
        }
        Ok(())
    }
    walk(tree, uid, gid)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jobs_read_and_check_their_requests() {
        let job: Job = serde_json::from_str(
            r#"{"kind":"restore-folder","snapshot":"b1b5c151","community":"buzz.example.org","folder":"data"}"#,
        )
        .unwrap();
        assert!(job.validate().is_ok());
        let bad: Job =
            serde_json::from_str(r#"{"kind":"restore","snapshot":"latest; rm -rf /"}"#).unwrap();
        assert!(bad.validate().is_err());
        assert_eq!(civil_date(20_422), "2025-11-30");
    }

    #[test]
    fn a_restored_folder_never_overwrites() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(
            free_name(dir.path(), "2026-11-30"),
            dir.path().join("restored-2026-11-30")
        );
        std::fs::create_dir(dir.path().join("restored-2026-11-30")).unwrap();
        assert_eq!(
            free_name(dir.path(), "2026-11-30"),
            dir.path().join("restored-2026-11-30-2")
        );
    }
}
