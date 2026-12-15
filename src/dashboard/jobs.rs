//! `buzz-agents admin-job`: what the dashboard asks of root, one at a time
//! (`buzz-admin-job.service`, a oneshot the API starts). The API writes the
//! request into `JOB_REQUEST`; the job reports each step in `JOB_STATUS`.
//!
//! - download: `restic dump <snapshot> / --archive tar` into a pipe the API
//!   streams to the owner's browser.
//! - restore: a snapshot of the community as it is now (before-restore;
//!   `safety: false` skips it), the agents stopped, `restore.sh` (the stack goes down and comes back), the
//!   agents that ran started again.
//! - restore-file: the same from a backup the owner uploaded (`UPLOAD`,
//!   `restore.sh --file`), deleted afterwards whatever happened.
//! - update: `buzz-server update --now` as the admin user; it restarts the
//!   API and, when the relay changed, the relay, so the page reads this
//!   job's progress again once it reconnects.

use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use anyhow::{bail, Context, Result};
use nix::sys::stat::Mode;
use nix::unistd::{chown, mkfifo, Group, User};
use serde::{Deserialize, Serialize};
use tokio::process::Command;

use super::backups::Paths;
use super::server::{now, read_json, write_json};
use super::{DOWNLOAD_PIPE, JOB_REQUEST, JOB_STATUS, UPLOAD};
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
        #[serde(default = "yes")]
        safety: bool,
    },
    RestoreFile {
        #[serde(default = "yes")]
        safety: bool,
    },
    Update,
}

fn yes() -> bool {
    true
}

impl Job {
    pub fn snapshot(&self) -> Option<&str> {
        match self {
            Job::Download { snapshot } | Job::Restore { snapshot, .. } => Some(snapshot),
            Job::RestoreFile { .. } | Job::Update => None,
        }
    }

    /// Snapshot IDs are hex.
    pub fn validate(&self) -> Result<()> {
        if let Some(id) = self.snapshot() {
            anyhow::ensure!(
                (8..=64).contains(&id.len()) && id.chars().all(|c| c.is_ascii_hexdigit()),
                "not a snapshot ID"
            );
        }
        Ok(())
    }

    pub fn steps(&self) -> Vec<String> {
        match self {
            Job::Download { .. } => vec!["Downloading".into()],
            Job::Update => vec![
                "Fetching the new releases".into(),
                "Installing packages and restarting".into(),
            ],
            Job::Restore { safety, .. } | Job::RestoreFile { safety } => [
                "Taking a snapshot",
                "Stopping Buzz and agents",
                "Restoring data",
                "Starting Buzz and agents",
            ]
            .into_iter()
            .skip(usize::from(!safety))
            .map(String::from)
            .collect(),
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

pub async fn run() -> Result<()> {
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
        Job::Restore { snapshot, safety } => {
            restore(&paths, Some(snapshot), *safety, &mut status).await
        }
        Job::RestoreFile { safety } => {
            let upload = super::path(UPLOAD);
            let restored = restore(&paths, None, *safety, &mut status).await;
            let _ = std::fs::remove_file(&upload);
            restored
        }
        Job::Update => update(&paths, &mut status).await,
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
    // The dashboard shows the outcome at once, and a restore's Folders get
    // their access (never restored) from the restored relay database: all
    // of them, as if never applied.
    if matches!(job, Job::Restore { .. } | Job::RestoreFile { .. }) {
        let _ = std::fs::remove_file(super::path(super::FOLDER_GRANTS));
    }
    // Releases published while it ran show at once, not at the next check.
    if job == Job::Update {
        let api = User::from_name(API_USER).ok().flatten().map(|api| api.uid);
        let _ = crate::safe_file::put(
            &super::path(super::packages::CHECK_LATEST),
            b"",
            api,
            None,
            0o644,
        );
    }
    let _ = Command::new("systemctl")
        .args(["start", "--no-block", super::COLLECT_UNIT, super::FOLDER_ACCESS_UNIT])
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

/// From `snapshot`, or from the uploaded backup when there is none; the
/// before-restore snapshot first unless `safety` is off (its step dropped).
async fn restore(
    paths: &Paths,
    snapshot: Option<&str>,
    safety: bool,
    status: &mut Status,
) -> Result<()> {
    let upload = super::path(UPLOAD);
    let upload_arg = upload.to_string_lossy().into_owned();
    if snapshot.is_none() {
        anyhow::ensure!(upload.exists(), "no uploaded backup");
        // restore.sh runs as the admin user; the file stays on the data volume.
        let admin =
            User::from_name(&paths.admin)?.with_context(|| format!("no user {}", paths.admin))?;
        crate::safe_file::own(&upload, Some(admin.uid), Some(admin.gid), None)
            .context("handing the upload over")?;
    }
    let skip = usize::from(!safety);
    if safety {
        status.step = 0;
        report(status)?;
        as_admin(
            paths,
            "backup.sh",
            &["--before-restore", snapshot.unwrap_or("file")],
            Path::new("/"),
        )
        .await?;
    }

    status.step = 1 - skip;
    report(status)?;
    let running = running_agents().await;
    if !running.is_empty() {
        let mut stop = Command::new("systemctl");
        stop.arg("stop").args(&running);
        stop.status().await.context("stopping the agents")?;
    }

    status.step = 2 - skip;
    report(status)?;
    let source: Vec<&str> = match snapshot {
        Some(id) => vec![id],
        None => vec!["--file", &upload_arg],
    };
    let args: Vec<&str> = source
        .into_iter()
        .chain(["--yes", "--agents-later"])
        .collect();
    let restored = as_admin(paths, "restore.sh", &args, Path::new("/")).await;
    let tree = paths.work_dir().join("restore");

    status.step = 3 - skip;
    report(status)?;
    // The agents as the snapshot had them (they start themselves); after a
    // failed data restore, the ones that ran.
    let agents = match &restored {
        Ok(()) => crate::restore::restore_agents(&tree, Some(paths.admin.clone())).await,
        Err(_) => {
            if !running.is_empty() {
                let mut start = Command::new("systemctl");
                start.arg("start").args(&running);
                start.status().await.context("starting the agents")?;
            }
            Ok(())
        }
    };
    if tree.exists() {
        let _ = std::fs::remove_dir_all(&tree);
    }
    if restored.is_err() {
        status.step = 2 - skip;
    }
    restored.and(agents)
}

/// `buzz-server update --now`, its lines into the journal; the second step
/// once it names what changed. A failure reports buzz-server's last line
/// (the server is locked, another command holds the lock, a failed step).
async fn update(paths: &Paths, status: &mut Status) -> Result<()> {
    use tokio::io::{AsyncBufReadExt, BufReader};
    let mut child = super::as_admin(&paths.admin, paths.server.join("vps/buzz-server"))
        .arg("update")
        .env("BUZZ_SERVER_NOW", "1")
        .current_dir("/")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("running buzz-server update")?;
    let stdout = child.stdout.take().context("buzz-server's output")?;
    let stderr = child.stderr.take().context("buzz-server's errors")?;
    let errors = tokio::spawn(async move {
        let mut last = None;
        let mut lines = BufReader::new(stderr).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            eprintln!("{line}");
            if !line.trim().is_empty() {
                last = Some(line);
            }
        }
        last
    });
    let mut lines = BufReader::new(stdout).lines();
    while let Some(line) = lines.next_line().await.context("reading buzz-server")? {
        println!("{line}");
        if status.step == 0 && update_installing(&line) {
            status.step = 1;
            report(status)?;
        }
    }
    let exit = child.wait().await.context("waiting for buzz-server")?;
    let last = errors.await.ok().flatten();
    if !exit.success() {
        let why = last
            .map(|l| l.trim_start_matches("buzz-server: ").to_string())
            .unwrap_or_else(|| format!("buzz-server update failed ({exit})"));
        bail!("{why}");
    }
    Ok(())
}

/// buzz-server has fetched what changed and starts installing it.
fn update_installing(line: &str) -> bool {
    line.starts_with("buzz-server: changed:")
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jobs_read_and_check_their_requests() {
        let job: Job = serde_json::from_str(
            r#"{"kind":"restore","snapshot":"b1b5c151"}"#,
        )
        .unwrap();
        assert!(job.validate().is_ok());
        let bad: Job =
            serde_json::from_str(r#"{"kind":"restore","snapshot":"latest; rm -rf /"}"#).unwrap();
        assert!(bad.validate().is_err());
        let file: Job = serde_json::from_str(r#"{"kind":"restore-file"}"#).unwrap();
        assert!(file.validate().is_ok());
        assert_eq!(file.steps().len(), 4);
        let unsafe_restore: Job =
            serde_json::from_str(r#"{"kind":"restore","snapshot":"b1b5c151","safety":false}"#)
                .unwrap();
        assert_eq!(unsafe_restore.steps()[0], "Stopping Buzz and agents");
        assert_eq!(civil_date(20_422), "2025-11-30");
        let update: Job = serde_json::from_str(r#"{"kind":"update"}"#).unwrap();
        assert_eq!(update, Job::Update);
        assert!(update.validate().is_ok());
        assert!(update_installing(
            "buzz-server: changed: buzz-web mage-agent"
        ));
        assert!(!update_installing(
            "buzz-server: fetched buzz-web web-2026.12.12-0930-a41c0d2"
        ));
    }
}
