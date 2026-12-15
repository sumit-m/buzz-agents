//! The nightly backup: on or off, its last run, the snapshots and what each
//! is kept as. restic runs as the admin user through `server/restic.sh`,
//! only when the repository's snapshots changed.

use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use tokio::process::Command;

/// The owner switched the nightly backup off: `buzz-backup.service` skips
/// while this file is there (its ConditionPathExists).
pub const OFF_MARKER: &str = "/var/lib/buzz-admin/backups-off";
pub const SERVICE: &str = "buzz-backup.service";
pub const TIMER: &str = "buzz-backup.timer";

/// restic's settings, as backup.sh keeps them.
pub const POLICY: &[&str] = &[
    "--tag",
    "nightly",
    // One timeline whatever the host: an adopted disk's snapshots join it.
    "--group-by",
    "",
    "--keep-daily",
    "7",
    "--keep-weekly",
    "8",
    "--keep-monthly",
    "12",
    "--keep-yearly",
    "3",
];

#[derive(Debug, Default, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Snapshot {
    pub id: String,
    pub short_id: String,
    /// Unix seconds.
    pub time: u64,
    pub tags: Vec<String>,
    /// daily, weekly, monthly, yearly, oldest, before restore, or "" when the
    /// next forget drops it.
    pub kept_as: String,
    pub added: Option<u64>,
    pub total: Option<u64>,
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LastRun {
    /// success, failed, running, or "" before any run.
    pub result: String,
    pub started: Option<u64>,
    pub finished: Option<u64>,
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Backups {
    pub enabled: bool,
    /// When the owner switched it off.
    pub off_since: Option<u64>,
    pub last_run: LastRun,
    pub next_run: Option<u64>,
    /// The last restore that finished (restore.sh records it).
    pub restored: Option<u64>,
    /// The backup volume: (total, used).
    pub volume: Option<(u64, u64)>,
    pub snapshots: Vec<Snapshot>,
    /// The repository's snapshots folder when they were read (its mtime).
    pub read_at: u64,
}

/// Where the admin user's server scripts and backups are.
#[derive(Debug, Clone)]
pub struct Paths {
    pub admin: String,
    pub server: PathBuf,
    pub backup_dir: PathBuf,
}

/// The encrypted data volume, where the server has one (buzz-server).
const DATA_MNT: &str = "/srv/buzz-data";

impl Paths {
    pub fn repo(&self) -> PathBuf {
        self.backup_dir.join("restic")
    }

    /// Where backup.sh and restore.sh hold data in the clear while they run:
    /// on the data volume when it is mounted (restic.sh `work_dir`).
    pub fn work_dir(&self) -> PathBuf {
        use std::os::unix::fs::MetadataExt;
        let data = Path::new(DATA_MNT);
        let dev = |path: &Path| std::fs::metadata(path).map(|m| m.dev()).ok();
        match (dev(data), data.parent().and_then(dev)) {
            (Some(inside), Some(outside)) if inside != outside => data.join("backup-work"),
            _ => self.backup_dir.clone(),
        }
    }
}

#[derive(Deserialize)]
struct ResticSnapshot {
    id: String,
    short_id: String,
    time: String,
    #[serde(default)]
    tags: Vec<String>,
    summary: Option<Summary>,
}

#[derive(Deserialize)]
struct Summary {
    data_added: Option<u64>,
    total_bytes_processed: Option<u64>,
}

#[derive(Deserialize)]
struct ForgetGroup {
    #[serde(default)]
    reasons: Vec<Reason>,
}

#[derive(Deserialize)]
struct Reason {
    snapshot: ReasonSnapshot,
    matches: Vec<String>,
}

#[derive(Deserialize)]
struct ReasonSnapshot {
    id: String,
}

/// The finest period a snapshot is kept for, as the table shows it.
fn kept_as(matches: &[String]) -> String {
    for period in ["daily", "weekly", "monthly", "yearly"] {
        if matches.iter().any(|m| m.starts_with(period)) {
            return period.to_string();
        }
    }
    if matches.iter().any(|m| m.contains("oldest")) {
        return "oldest".to_string();
    }
    matches.first().cloned().unwrap_or_default()
}

pub fn parse_snapshots(snapshots: &str, forget: &str) -> Result<Vec<Snapshot>> {
    let listed: Vec<ResticSnapshot> =
        serde_json::from_str(snapshots).context("restic snapshots --json")?;
    let groups: Vec<ForgetGroup> = serde_json::from_str(forget).unwrap_or_default();
    let reasons: Vec<&Reason> = groups.iter().flat_map(|g| &g.reasons).collect();
    let mut found: Vec<Snapshot> = listed
        .into_iter()
        .map(|s| {
            let kept = if s.tags.iter().any(|t| t == "before-restore") {
                "before restore".to_string()
            } else {
                reasons
                    .iter()
                    .find(|r| r.snapshot.id == s.id)
                    .map(|r| kept_as(&r.matches))
                    .unwrap_or_default()
            };
            Snapshot {
                time: unix_time(&s.time).unwrap_or(0),
                added: s.summary.as_ref().and_then(|x| x.data_added),
                total: s.summary.as_ref().and_then(|x| x.total_bytes_processed),
                id: s.id,
                short_id: s.short_id,
                tags: s.tags,
                kept_as: kept,
            }
        })
        .collect();
    found.sort_by_key(|s| std::cmp::Reverse(s.time));
    Ok(found)
}

/// RFC 3339 with fractions and an offset → Unix seconds (UTC only needs
/// the offset; restic writes the host's).
pub fn unix_time(text: &str) -> Option<u64> {
    let (date, rest) = text.split_once('T')?;
    let mut ymd = date.split('-').map(|v| v.parse::<i64>().ok());
    let (y, m, d) = (ymd.next()??, ymd.next()??, ymd.next()??);
    let clock = &rest[..8.min(rest.len())];
    let mut hms = clock.split(':').map(|v| v.parse::<i64>().ok());
    let (h, mi, s) = (hms.next()??, hms.next()??, hms.next()??);
    let offset = rest
        .rfind(['+', '-'])
        .filter(|i| *i >= 8)
        .map(|i| {
            let sign = if rest.as_bytes()[i] == b'-' { -1 } else { 1 };
            let mut parts = rest[i + 1..]
                .split(':')
                .map(|v| v.parse::<i64>().unwrap_or(0));
            sign * (parts.next().unwrap_or(0) * 3600 + parts.next().unwrap_or(0) * 60)
        })
        .unwrap_or(0);
    let days = days_from_civil(y, m, d);
    let secs = days * 86_400 + h * 3600 + mi * 60 + s - offset;
    u64::try_from(secs).ok()
}

/// Days since 1970-01-01 (Howard Hinnant's algorithm).
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// restic as the admin user, through restic.sh.
pub async fn restic(paths: &Paths, args: &[&str]) -> Result<String> {
    let output = super::as_admin(&paths.admin, paths.server.join("restic.sh"))
        .args(args)
        .current_dir("/")
        .output()
        .await
        .context("running restic.sh")?;
    if !output.status.success() {
        bail!(
            "restic {}: {}",
            args.first().unwrap_or(&""),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

pub async fn snapshots(paths: &Paths) -> Result<Vec<Snapshot>> {
    let listed = restic(paths, &["--no-lock", "snapshots", "--json"]).await?;
    let mut forget = vec!["--no-lock", "forget", "--dry-run", "--json"];
    forget.extend_from_slice(POLICY);
    let kept = restic(paths, &forget).await.unwrap_or_default();
    parse_snapshots(&listed, &kept)
}

/// `systemctl show` properties of a unit, timestamps as Unix seconds.
pub async fn show(unit: &str, properties: &str) -> Vec<(String, String)> {
    let Ok(output) = Command::new("systemctl")
        .args(["show", "--timestamp=unix", "-p", properties, unit])
        .output()
        .await
    else {
        return Vec::new();
    };
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| {
            let (k, v) = line.split_once('=')?;
            Some((k.to_string(), v.to_string()))
        })
        .collect()
}

fn at(value: &str) -> Option<u64> {
    value.strip_prefix('@')?.parse().ok().filter(|v| *v > 0)
}

pub fn last_run(props: &[(String, String)]) -> LastRun {
    let get = |k: &str| {
        props
            .iter()
            .find(|(key, _)| key == k)
            .map(|(_, v)| v.as_str())
            .unwrap_or_default()
    };
    let started = at(get("ExecMainStartTimestamp"));
    let finished = at(get("ExecMainExitTimestamp"));
    let result = if get("ActiveState") == "activating" {
        "running"
    } else if started.is_none() {
        ""
    } else if get("Result") == "success" {
        "success"
    } else {
        "failed"
    };
    LastRun {
        result: result.to_string(),
        started,
        finished,
    }
}

pub async fn next_run() -> Option<u64> {
    let props = show(TIMER, "NextElapseUSecRealtime").await;
    let (_, value) = props.first()?;
    at(value)
}

pub fn off_since() -> Option<u64> {
    let meta = std::fs::metadata(super::path(OFF_MARKER)).ok()?;
    meta.modified()
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .map(|d| d.as_secs())
}

#[derive(Deserialize)]
struct Restored {
    at: String,
}

pub fn restored(backup_dir: &Path) -> Option<u64> {
    let text = std::fs::read_to_string(backup_dir.join("last-restore")).ok()?;
    unix_time(&serde_json::from_str::<Restored>(&text).ok()?.at)
}

/// When the repository's snapshot list last changed.
pub fn snapshots_changed(repo: &Path) -> u64 {
    std::fs::metadata(repo.join("snapshots"))
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_secs())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restic_times_read_as_unix_seconds() {
        assert_eq!(unix_time("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(
            unix_time("2026-11-30T14:22:11.348368492+00:00"),
            Some(1_796_048_531)
        );
        assert_eq!(
            unix_time("2026-11-30T15:22:11.3+01:00"),
            Some(1_796_048_531)
        );
    }

    #[test]
    fn snapshots_say_what_they_are_kept_as() {
        let snapshots = r#"[
          {"id":"a1","short_id":"a1","time":"2026-11-30T03:30:00Z","tags":["nightly"],
           "summary":{"data_added":42,"total_bytes_processed":1200}},
          {"id":"b2","short_id":"b2","time":"2026-11-23T03:30:00Z","tags":["nightly"]},
          {"id":"c3","short_id":"c3","time":"2026-11-30T12:00:00Z","tags":["before-restore","restores:a1"]}
        ]"#;
        let forget = r#"[{"keep":[],"remove":null,"reasons":[
          {"snapshot":{"id":"a1"},"matches":["daily snapshot","weekly snapshot","monthly snapshot"]},
          {"snapshot":{"id":"b2"},"matches":["weekly snapshot"]}]}]"#;
        let found = parse_snapshots(snapshots, forget).unwrap();
        let kept: Vec<(&str, &str)> = found
            .iter()
            .map(|s| (s.id.as_str(), s.kept_as.as_str()))
            .collect();
        assert_eq!(
            kept,
            vec![("c3", "before restore"), ("a1", "daily"), ("b2", "weekly")]
        );
        assert_eq!(found[1].added, Some(42));
    }

    #[test]
    fn the_service_state_reads_as_the_last_run() {
        let props = |state: &str, result: &str, start: &str| {
            vec![
                ("ActiveState".to_string(), state.to_string()),
                ("Result".to_string(), result.to_string()),
                ("ExecMainStartTimestamp".to_string(), start.to_string()),
                ("ExecMainExitTimestamp".to_string(), "@130".to_string()),
            ]
        };
        assert_eq!(
            last_run(&props("inactive", "success", "@100")).result,
            "success"
        );
        assert_eq!(
            last_run(&props("failed", "exit-code", "@100")).result,
            "failed"
        );
        assert_eq!(
            last_run(&props("activating", "success", "@100")).result,
            "running"
        );
        assert_eq!(last_run(&props("inactive", "success", "")).result, "");
    }
}
