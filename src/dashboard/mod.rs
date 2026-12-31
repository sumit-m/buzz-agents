//! The owner's dashboard: `buzz-agents collect` (a root timer, every minute)
//! gathers the server's metrics into `STATS`; the API answers
//! `/server-admin/` from that file; `buzz-agents admin-job` (a root unit the
//! API starts) runs downloads and restores.

pub mod api;
pub mod backups;
pub mod collect;
pub mod db;
pub mod folder_access;
pub mod jobs;
pub mod members;
pub mod packages;
pub mod server;
pub mod storage;
pub mod usage;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// The collector's output, readable by the API (root:buzz-agents-api 0640).
pub const STATS: &str = "/run/buzz-admin/stats.json";
/// The collector's own state between runs (root only).
pub const CACHE: &str = "/var/cache/buzz-admin/collector.json";
/// The API's folder: the backup switch's marker and job requests.
pub const STATE_DIR: &str = "/var/lib/buzz-admin";
/// A job the API asks for, and what the job unit reports.
pub const JOB_REQUEST: &str = "/var/lib/buzz-admin/job.json";
pub const JOB_STATUS: &str = "/run/buzz-admin/job-status.json";
pub const JOB_UNIT: &str = "buzz-admin-job.service";
pub const COLLECT_UNIT: &str = "buzz-admin-collect.service";
pub const FOLDER_ACCESS_UNIT: &str = "buzz-folder-access.service";
/// Each Folder's member agents as last applied (root only); gone after a
/// boot or a restore, so the next run applies them all.
pub const FOLDER_GRANTS: &str = "/run/buzz-admin/folder-grants.json";
/// Each community's members, for what the API answers them (0640).
pub const MEMBERS: &str = "/run/buzz-admin/members.json";
/// A download in progress: the job writes the archive into this pipe.
pub const DOWNLOAD_PIPE: &str = "/run/buzz-admin/download.tar";
/// A backup the owner uploaded to restore from (on the data volume: it
/// holds every secret unencrypted); the restore job deletes it.
pub const UPLOAD: &str = "/var/lib/buzz-admin/upload.tar";
/// Stats older than this don't count (the collector stopped).
pub const STALE_SECS: u64 = 300;

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Stats {
    pub at: u64,
    pub server: server::Server,
    pub storage: storage::Storage,
    pub backups: backups::Backups,
    pub communities: BTreeMap<String, Community>,
    /// None on a server set up without buzz-server.
    #[serde(default)]
    pub packages: Option<packages::Packages>,
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Community {
    /// The owner's hex key, from the relay database.
    pub owner: Option<String>,
    pub cert_expiry: Option<u64>,
    /// The database's metrics (community.sql), as it answered.
    pub figures: serde_json::Value,
    pub agents: Vec<AgentRow>,
    /// Folders: (name, channel UUID, bytes).
    pub folders: Vec<(String, String, u64)>,
    /// Repositories by size: (name, bytes).
    pub repositories: Vec<(String, u64)>,
    /// Why the owner's icon shows a dot.
    pub attention: Vec<String>,
    /// Why some of its metrics couldn't be read; shown on its page only.
    #[serde(default)]
    pub errors: Vec<String>,
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentRow {
    pub name: String,
    pub pubkey: Option<String>,
    pub harness: String,
    pub state: String,
    pub since: Option<u64>,
    pub restarts: u32,
    pub memory: Option<u64>,
    pub turns: u64,
    pub turns_before: u64,
    pub failed: u64,
    /// Tokens, cost and media in the last 30 days, and the 30 before.
    #[serde(default)]
    pub usage: usage::Usage,
    #[serde(default)]
    pub usage_before: usage::Usage,
}

pub fn read_stats() -> Option<Stats> {
    server::read_json(&path(STATS))
}

/// A dashboard file, in `BUZZ_DASHBOARD_DIR` instead when that is set (to
/// try the collector and jobs without root).
pub fn path(file: &str) -> PathBuf {
    match std::env::var_os("BUZZ_DASHBOARD_DIR") {
        Some(dir) => PathBuf::from(dir).join(Path::new(file).file_name().unwrap_or_default()),
        None => PathBuf::from(file),
    }
}

/// `program` as the admin user: through runuser from root, directly when
/// already them.
pub fn as_admin(admin: &str, program: impl AsRef<std::ffi::OsStr>) -> tokio::process::Command {
    let me = nix::unistd::User::from_uid(nix::unistd::geteuid())
        .ok()
        .flatten()
        .map(|u| u.name);
    if me.as_deref() == Some(admin) {
        return tokio::process::Command::new(program);
    }
    let mut command = tokio::process::Command::new("runuser");
    command.args(["-u", admin, "--"]).arg(program);
    command
}
