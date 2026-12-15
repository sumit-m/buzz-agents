//! `/server-admin/`: the owner's dashboard, answered from the collector's
//! `STATS`. Every route but a download link needs the community owner's
//! signature (checked in `crate::api`); the backup and restore routes need
//! the owner of every community on this server, since they act on all.
//!
//!   GET  /server-admin/dashboard                        everything shown
//!   GET  /server-admin/attention                        `{"reasons"}`
//!   POST /server-admin/backup                           `{"enabled"}`
//!   GET  /server-admin/backups                          the backup section
//!   POST /server-admin/backups/<id>/download            `{"url"}`, single use
//!   GET  /server-admin/download/<token>                 the archive (tar)
//!   POST /server-admin/backups/<id>/restore             starts the restore;
//!                                                       `{"safety": false}`
//!                                                       skips the snapshot
//!                                                       of the current state
//!   POST /server-admin/upload                           `{"size"}` → `{"url"}`,
//!                                                       single use, an hour
//!   PUT  /server-admin/upload/<token>                   the backup (tar)
//!   POST /server-admin/restore-file                     restores the upload
//!                                                       (`{"safety"}` too)
//!   GET  /server-admin/job                              the job's progress
//!   POST /server-admin/update                           buzz-server update
//!   POST /server-admin/check                            asks GitHub for the
//!                                                       latest releases now

use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::task::{Context as TaskContext, Poll};

use anyhow::Context;
use hyper::body::{Body, Bytes, Frame};
use hyper::StatusCode;
use serde::Deserialize;
use serde_json::json;
use tokio::io::{AsyncRead, ReadBuf};
use tokio::process::Command;
use tracing::info;

use super::backups::OFF_MARKER;
use super::jobs::{self, Job};
use super::server::{now, read_json, write_json};
use super::{
    read_stats, Stats, DOWNLOAD_PIPE, JOB_REQUEST, JOB_STATUS, JOB_UNIT, STALE_SECS, UPLOAD,
};
use crate::config::Config;

pub const PREFIX: &str = "/server-admin/";
const DOWNLOAD_SECS: u64 = 600;
const UPLOAD_SECS: u64 = 3600;
/// An upload nobody restored from is deleted after this (it holds secrets).
const UPLOAD_KEEP_SECS: u64 = 6 * 3600;
/// Room kept free on the data volume beside an upload.
const UPLOAD_MARGIN: u64 = 256 * 1024 * 1024;

/// What the handler answers: JSON, nothing, or a stream.
pub enum Answer {
    Json(StatusCode, serde_json::Value),
    Done,
    Archive { name: String, body: FileBody },
}

pub struct Refused(pub StatusCode, pub String);

impl From<anyhow::Error> for Refused {
    fn from(e: anyhow::Error) -> Self {
        tracing::warn!("{e:#}");
        Self(StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}"))
    }
}

fn refused(status: StatusCode, message: &str) -> Refused {
    Refused(status, message.to_string())
}

/// A restore's optional `{"safety": false}`: no snapshot of the current
/// state first. No body, or no field, takes one.
fn safety(body: &[u8]) -> Result<bool, Refused> {
    #[derive(Deserialize)]
    struct Options {
        #[serde(default)]
        safety: Option<bool>,
    }
    if body.is_empty() {
        return Ok(true);
    }
    let Options { safety } = serde_json::from_slice(body)
        .map_err(|e| Refused(StatusCode::BAD_REQUEST, format!("body: {e}")))?;
    Ok(safety.unwrap_or(true))
}

/// The community's owner: the relay database's, through the collector;
/// agents.toml's while the collector has nothing fresh.
pub fn owner_of(config: &Config, host: &str) -> String {
    read_stats()
        .filter(|s| now().saturating_sub(s.at) < STALE_SECS)
        .and_then(|s| s.communities.get(host)?.owner.clone())
        .unwrap_or_else(|| config.owner.to_lowercase())
}

fn fresh_stats() -> Result<Stats, Refused> {
    read_stats()
        .filter(|s| now().saturating_sub(s.at) < STALE_SECS)
        .ok_or_else(|| {
            refused(
                StatusCode::SERVICE_UNAVAILABLE,
                "The server's metrics are out of date; is buzz-admin-collect.timer running?",
            )
        })
}

/// The backup switch as it is now, not as the collector last saw it, so
/// the page and the icon follow a switch at once.
fn live_switch(stats: &mut Stats) {
    let off = super::backups::off_since();
    stats.backups.enabled = off.is_none();
    stats.backups.off_since = off;
    for community in stats.communities.values_mut() {
        community.attention.retain(|r| r != super::collect::BACKUPS_OFF);
        if off.is_some() {
            community.attention.insert(0, super::collect::BACKUPS_OFF.to_string());
        }
    }
}

/// The signer owns every community on this server.
fn owns_server(stats: &Stats, signer: &str) -> bool {
    !stats.communities.is_empty()
        && stats
            .communities
            .values()
            .all(|c| c.owner.as_deref() == Some(signer))
}

struct Pending {
    token: String,
    until: u64,
    name: String,
}

static DOWNLOAD: Mutex<Option<Pending>> = Mutex::new(None);

/// Whether a browser is reading the download pipe now; a download it reads
/// is never stopped for another.
static STREAMING: AtomicBool = AtomicBool::new(false);

struct PendingUpload {
    token: String,
    until: u64,
    size: u64,
}

static UPLOAD_SLOT: Mutex<Option<PendingUpload>> = Mutex::new(None);

pub async fn respond(
    host: &str,
    signer: &str,
    method: &hyper::Method,
    path: &str,
    body: &[u8],
) -> Result<Answer, Refused> {
    let rest = path.strip_prefix(PREFIX).unwrap_or_default();
    let segments: Vec<&str> = rest.split('/').collect();
    let mut stats = fresh_stats()?;
    live_switch(&mut stats);
    let community = stats.communities.get(host).ok_or_else(|| {
        refused(
            StatusCode::NOT_FOUND,
            "This server doesn't serve that community",
        )
    })?;
    let whole = owns_server(&stats, signer);
    let need_whole = || {
        if whole {
            Ok(())
        } else {
            Err(refused(
                StatusCode::FORBIDDEN,
                "Only the owner of every community on this server may manage its backups",
            ))
        }
    };
    use hyper::Method;
    match (method, segments.as_slice()) {
        (&Method::GET, ["dashboard"]) => {
            drop_stale_upload();
            let mut value = json!({
                "at": stats.at,
                "host": host,
                "server": stats.server,
                "storage": stats.storage,
                "community": community,
                "serverOwner": whole,
            });
            if whole {
                value["communities"] = json!(stats.communities.keys().collect::<Vec<_>>());
                value["backups"] = json!(stats.backups);
                value["job"] = json!(read_json::<jobs::Status>(&super::path(JOB_STATUS)));
                value["packages"] = json!(stats.packages);
            }
            Ok(Answer::Json(StatusCode::OK, value))
        }
        (&Method::GET, ["attention"]) => Ok(Answer::Json(
            StatusCode::OK,
            json!({ "reasons": community.attention }),
        )),
        (&Method::GET, ["backups"]) => {
            need_whole()?;
            Ok(Answer::Json(StatusCode::OK, json!(stats.backups)))
        }
        (&Method::GET, ["job"]) => {
            need_whole()?;
            Ok(Answer::Json(
                StatusCode::OK,
                json!(read_json::<jobs::Status>(&super::path(JOB_STATUS))),
            ))
        }
        (&Method::POST, ["backup"]) => {
            need_whole()?;
            #[derive(Deserialize)]
            struct Switch {
                enabled: bool,
            }
            let Switch { enabled } = serde_json::from_slice(body)
                .map_err(|e| Refused(StatusCode::BAD_REQUEST, format!("body: {e}")))?;
            if enabled {
                match std::fs::remove_file(super::path(OFF_MARKER)) {
                    Ok(()) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => {
                        return Err(anyhow::Error::from(e)
                            .context("switching backups on")
                            .into())
                    }
                }
            } else if !super::path(OFF_MARKER).exists() {
                std::fs::write(super::path(OFF_MARKER), "switched off in the dashboard\n")
                    .context("switching backups off")?;
            }
            info!(
                "nightly backup switched {}",
                if enabled { "on" } else { "off" }
            );
            collect_now().await;
            Ok(Answer::Done)
        }
        (&Method::POST, ["upload"]) => {
            need_whole()?;
            #[derive(Deserialize)]
            struct Size {
                size: u64,
            }
            let Size { size } = serde_json::from_slice(body)
                .map_err(|e| Refused(StatusCode::BAD_REQUEST, format!("body: {e}")))?;
            if jobs::job_running().await {
                return Err(refused(
                    StatusCode::CONFLICT,
                    "A restore or download is running; wait until it finishes",
                ));
            }
            remove_upload();
            let upload = super::path(UPLOAD);
            let dir = upload.parent().unwrap_or(std::path::Path::new("/"));
            let free = nix::sys::statvfs::statvfs(dir)
                .map(|v| v.blocks_available() * v.fragment_size())
                .context("reading the free space")?;
            if free < size.saturating_add(UPLOAD_MARGIN) {
                return Err(Refused(
                    StatusCode::INSUFFICIENT_STORAGE,
                    format!(
                        "Not enough room for this backup: it needs {} MB, {} MB are free",
                        (size + UPLOAD_MARGIN) / 1_000_000,
                        free / 1_000_000
                    ),
                ));
            }
            let token = random_token()?;
            *UPLOAD_SLOT.lock().expect("upload lock") = Some(PendingUpload {
                token: token.clone(),
                until: now() + UPLOAD_SECS,
                size,
            });
            Ok(Answer::Json(
                StatusCode::OK,
                json!({ "url": format!("{PREFIX}upload/{token}") }),
            ))
        }
        (&Method::POST, ["check"]) => {
            need_whole()?;
            std::fs::write(super::path(super::packages::CHECK_LATEST), b"")
                .context("asking for a check")?;
            collect_now().await;
            Ok(Answer::Done)
        }
        (&Method::POST, ["update"]) => {
            need_whole()?;
            start(Job::Update).await?;
            Ok(Answer::Done)
        }
        (&Method::POST, ["restore-file"]) => {
            need_whole()?;
            if !super::path(UPLOAD).exists() {
                return Err(refused(
                    StatusCode::NOT_FOUND,
                    "No uploaded backup; upload it again",
                ));
            }
            start(Job::RestoreFile {
                safety: safety(body)?,
            })
            .await?;
            Ok(Answer::Done)
        }
        (&Method::POST, ["backups", id, verb]) => {
            need_whole()?;
            let snapshot = stats
                .backups
                .snapshots
                .iter()
                .find(|s| s.id == *id || s.short_id == *id)
                .ok_or_else(|| refused(StatusCode::NOT_FOUND, "No such snapshot"))?;
            let job = match *verb {
                "download" => Job::Download {
                    snapshot: snapshot.id.clone(),
                },
                "restore" => Job::Restore {
                    snapshot: snapshot.id.clone(),
                    safety: safety(body)?,
                },
                _ => return Err(refused(StatusCode::NOT_FOUND, "no such route")),
            };
            start(job.clone()).await?;
            if let Job::Download { .. } = job {
                let token = random_token()?;
                let day = snapshot_name(snapshot.time);
                *DOWNLOAD.lock().expect("download lock") = Some(Pending {
                    token: token.clone(),
                    until: now() + DOWNLOAD_SECS,
                    name: format!("buzz-backup-{day}.tar"),
                });
                return Ok(Answer::Json(
                    StatusCode::OK,
                    json!({ "url": format!("{PREFIX}download/{token}") }),
                ));
            }
            Ok(Answer::Done)
        }
        _ => Err(refused(StatusCode::NOT_FOUND, "no such route")),
    }
}

/// `GET /server-admin/download/<token>`: the link a signed request made,
/// once, within 10 minutes.
pub async fn download(path: &str) -> Result<Answer, Refused> {
    let token = path
        .strip_prefix(PREFIX)
        .and_then(|rest| rest.strip_prefix("download/"))
        .unwrap_or_default();
    let pending = {
        let mut slot = DOWNLOAD.lock().expect("download lock");
        match slot.take() {
            Some(p) if p.token == token && now() <= p.until && !token.is_empty() => p,
            other => {
                *slot = other;
                return Err(refused(
                    StatusCode::NOT_FOUND,
                    "This download link has expired",
                ));
            }
        }
    };
    // The job makes the pipe once it starts; the link can come first.
    let pipe = super::path(DOWNLOAD_PIPE);
    for _ in 0..120 {
        if pipe.exists() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    }
    let file = tokio::time::timeout(
        std::time::Duration::from_secs(60),
        tokio::fs::File::open(&pipe),
    )
    .await
    .map_err(|_| refused(StatusCode::GATEWAY_TIMEOUT, "The backup didn't start"))?
    .context("opening the download")?;
    Ok(Answer::Archive {
        name: pending.name,
        body: FileBody::new(file),
    })
}

/// `PUT /server-admin/upload/<token>`: the backup a signed request made
/// room for, streamed to `UPLOAD` (its declared size exactly), once.
pub async fn upload(path: &str, mut body: hyper::body::Incoming) -> Result<Answer, Refused> {
    use http_body_util::BodyExt;
    use tokio::io::AsyncWriteExt;
    let token = path
        .strip_prefix(PREFIX)
        .and_then(|rest| rest.strip_prefix("upload/"))
        .unwrap_or_default();
    let pending = {
        let mut slot = UPLOAD_SLOT.lock().expect("upload lock");
        match slot.take() {
            Some(p) if p.token == token && now() <= p.until && !token.is_empty() => p,
            other => {
                *slot = other;
                return Err(refused(
                    StatusCode::NOT_FOUND,
                    "This upload link has expired",
                ));
            }
        }
    };
    let upload = super::path(UPLOAD);
    let part = upload.with_extension("tar.part");
    let written: Result<u64, Refused> = async {
        let mut file = tokio::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&part)
            .await
            .context("opening the upload")?;
        let mut written = 0u64;
        while let Some(frame) = body.frame().await {
            let frame =
                frame.map_err(|e| Refused(StatusCode::BAD_REQUEST, format!("upload: {e}")))?;
            let Ok(data) = frame.into_data() else {
                continue;
            };
            written += data.len() as u64;
            if written > pending.size {
                return Err(refused(
                    StatusCode::PAYLOAD_TOO_LARGE,
                    "The upload is larger than announced",
                ));
            }
            file.write_all(&data).await.context("writing the upload")?;
        }
        file.sync_all().await.context("writing the upload")?;
        Ok(written)
    }
    .await;
    match written {
        Ok(size) if size == pending.size => {
            std::fs::rename(&part, &upload).context("keeping the upload")?;
            info!("backup uploaded for a restore ({size} bytes)");
            Ok(Answer::Done)
        }
        Ok(_) => {
            let _ = std::fs::remove_file(&part);
            Err(refused(
                StatusCode::BAD_REQUEST,
                "The upload stopped before its end",
            ))
        }
        Err(e) => {
            let _ = std::fs::remove_file(&part);
            Err(e)
        }
    }
}

fn remove_upload() {
    let upload = super::path(UPLOAD);
    let _ = std::fs::remove_file(upload.with_extension("tar.part"));
    let _ = std::fs::remove_file(&upload);
}

/// An upload nobody restored from goes after `UPLOAD_KEEP_SECS`.
fn drop_stale_upload() {
    let upload = super::path(UPLOAD);
    for file in [upload.with_extension("tar.part"), upload] {
        let old = std::fs::metadata(&file)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.elapsed().ok())
            .is_some_and(|age| age.as_secs() > UPLOAD_KEEP_SECS);
        if old {
            let _ = std::fs::remove_file(&file);
        }
    }
}

/// Hands the job to its unit; one at a time, though a download nobody
/// fetched gives way.
async fn start(job: Job) -> Result<(), Refused> {
    // systemd knows whether a job runs; its last report may be from one that
    // died.
    if jobs::job_running().await {
        let current: Option<jobs::Status> = read_json(&super::path(JOB_STATUS));
        if current.is_some_and(|s| matches!(s.job, Some(Job::Download { .. }))) {
            if STREAMING.load(Ordering::SeqCst) {
                return Err(refused(
                    StatusCode::CONFLICT,
                    "A download is in progress; wait until it finishes",
                ));
            }
            systemctl(&["stop", JOB_UNIT]).await?;
        } else {
            return Err(refused(
                StatusCode::CONFLICT,
                "A restore or update is running; wait until it finishes",
            ));
        }
    }
    // A pipe a stopped download left behind would be opened in place of the
    // new job's; the new job makes its own.
    if matches!(job, Job::Download { .. }) {
        let _ = std::fs::remove_file(super::path(DOWNLOAD_PIPE));
    }
    write_json(&super::path(JOB_REQUEST), &job, 0o644)?;
    // The job's first report replaces any earlier outcome.
    systemctl(&["start", "--no-block", JOB_UNIT]).await
}

async fn systemctl(args: &[&str]) -> Result<(), Refused> {
    let output = Command::new("systemctl")
        .args(args)
        .output()
        .await
        .context("running systemctl")?;
    if !output.status.success() {
        return Err(anyhow::anyhow!(
            "systemctl {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        )
        .into());
    }
    Ok(())
}

pub async fn collect_now() {
    let _ = systemctl(&["start", "--no-block", super::COLLECT_UNIT]).await;
}

fn random_token() -> anyhow::Result<String> {
    let mut bytes = [0u8; 24];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut f| std::io::Read::read_exact(&mut f, &mut bytes))
        .context("reading /dev/urandom")?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

/// `2026-11-30T0330Z` for a snapshot at that time.
fn snapshot_name(time: u64) -> String {
    let days = (time / 86_400) as i64;
    let secs = time % 86_400;
    let date = jobs::civil_date(days);
    format!("{date}T{:02}{:02}Z", secs / 3600, (secs % 3600) / 60)
}

/// A file (the download pipe) as a response body. The pipe ends when its
/// job's `restic dump` does, whether it finished or not, so at the end the
/// job's outcome decides: a failed one ends the response with an error, and
/// the browser keeps no truncated archive as if whole.
pub struct FileBody {
    file: tokio::fs::File,
    buf: Vec<u8>,
    outcome: Option<tokio::task::JoinHandle<bool>>,
}

impl FileBody {
    fn new(file: tokio::fs::File) -> Self {
        STREAMING.store(true, Ordering::SeqCst);
        Self {
            file,
            buf: vec![0; 256 * 1024],
            outcome: None,
        }
    }
}

impl Drop for FileBody {
    fn drop(&mut self) {
        STREAMING.store(false, Ordering::SeqCst);
    }
}

/// Whether the download job that wrote the pipe finished: waits for its unit
/// to stop, then reads its report.
async fn download_succeeded() -> bool {
    for _ in 0..120 {
        if !jobs::job_running().await {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    }
    read_json::<jobs::Status>(&super::path(JOB_STATUS))
        .is_some_and(|s| s.state == "done" && matches!(s.job, Some(Job::Download { .. })))
}

impl Body for FileBody {
    type Data = Bytes;
    type Error = std::io::Error;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, std::io::Error>>> {
        let this = self.get_mut();
        if let Some(outcome) = this.outcome.as_mut() {
            return match std::future::Future::poll(Pin::new(outcome), cx) {
                Poll::Ready(Ok(true)) => Poll::Ready(None),
                Poll::Ready(_) => Poll::Ready(Some(Err(std::io::Error::other(
                    "the backup download did not finish",
                )))),
                Poll::Pending => Poll::Pending,
            };
        }
        let mut read = ReadBuf::new(&mut this.buf);
        match Pin::new(&mut this.file).poll_read(cx, &mut read) {
            Poll::Ready(Ok(())) if read.filled().is_empty() => {
                this.outcome = Some(tokio::spawn(download_succeeded()));
                Pin::new(this).poll_frame(cx)
            }
            Poll::Ready(Ok(())) => {
                Poll::Ready(Some(Ok(Frame::data(Bytes::copy_from_slice(read.filled())))))
            }
            Poll::Ready(Err(e)) => Poll::Ready(Some(Err(e))),
            Poll::Pending => Poll::Pending,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dashboard::Community;

    #[test]
    fn server_wide_actions_need_every_community() {
        let mut stats = Stats::default();
        let owned = |owner: &str| Community {
            owner: Some(owner.to_string()),
            ..Community::default()
        };
        stats.communities.insert("a.example".into(), owned("aa"));
        assert!(owns_server(&stats, "aa"));
        stats.communities.insert("b.example".into(), owned("bb"));
        assert!(!owns_server(&stats, "aa"));
        assert_eq!(snapshot_name(1_796_009_400), "2026-11-30T0330Z");
    }
}
