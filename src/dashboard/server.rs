//! The machine: memory, CPU, disk, uptime, updates, reboot, certificates.
//! Buzz's share is what its containers and units use.

use std::path::Path;

use anyhow::Result;
use serde::{Deserialize, Serialize};
use tokio::process::Command;

/// Bytes, or CPU in thousandths of a core over the last 5 minutes.
#[derive(Debug, Default, Clone, Serialize, Deserialize, PartialEq)]
pub struct Split {
    pub total: u64,
    pub buzz: u64,
    pub other: u64,
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Server {
    pub memory: Split,
    pub cpu: Split,
    pub disk: Split,
    pub uptime_secs: u64,
    pub updates: Option<u32>,
    pub security_updates: Option<u32>,
    pub reboot_required: bool,
}

/// A CPU reading: total busy and idle jiffies, and Buzz's cgroup time.
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CpuSample {
    pub at: u64,
    /// /proc/stat, in USER_HZ.
    pub busy: u64,
    pub idle: u64,
    /// Buzz's units, microseconds.
    pub buzz_usec: u64,
    /// Buzz's containers as `docker stats` saw them, thousandths of a core.
    pub containers: u64,
}

/// `MemTotal` and `MemAvailable` from /proc/meminfo, in bytes.
pub fn meminfo(text: &str) -> (u64, u64) {
    let field = |name: &str| {
        text.lines()
            .find_map(|line| line.strip_prefix(name))
            .and_then(|rest| {
                rest.trim()
                    .trim_end_matches("kB")
                    .trim()
                    .parse::<u64>()
                    .ok()
            })
            .map_or(0, |kb| kb * 1024)
    };
    (field("MemTotal:"), field("MemAvailable:"))
}

/// The `cpu` line of /proc/stat: (busy, idle) jiffies.
pub fn proc_stat(text: &str) -> (u64, u64) {
    let Some(line) = text.lines().find(|line| line.starts_with("cpu ")) else {
        return (0, 0);
    };
    let values: Vec<u64> = line
        .split_whitespace()
        .skip(1)
        .filter_map(|v| v.parse().ok())
        .collect();
    // user nice system idle iowait irq softirq steal
    let idle = values.get(3).copied().unwrap_or(0) + values.get(4).copied().unwrap_or(0);
    let busy = values.iter().take(8).sum::<u64>() - idle;
    (busy, idle)
}

/// Buzz's systemd units: every agent, the API, the repository server and
/// the task boards.
pub const BUZZ_CGROUPS: &[&str] = &[
    "/sys/fs/cgroup/system.slice/system-buzz\\x2dagent.slice",
    "/sys/fs/cgroup/system.slice/buzz-agents-api.service",
    "/sys/fs/cgroup/system.slice/buzz-files.service",
    "/sys/fs/cgroup/system.slice/buzz-board.service",
    "/sys/fs/cgroup/system.slice/buzz-backup.service",
];

fn cgroup_value(dir: &str, file: &str, key: Option<&str>) -> u64 {
    let Ok(text) = std::fs::read_to_string(Path::new(dir).join(file)) else {
        return 0;
    };
    match key {
        Some(key) => text
            .lines()
            .find_map(|line| line.strip_prefix(key)?.trim().parse().ok())
            .unwrap_or(0),
        None => text.trim().parse().unwrap_or(0),
    }
}

/// One `docker stats --no-stream --format '{{json .}}'` line.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct ContainerStats {
    pub name: String,
    #[serde(rename = "CPUPerc")]
    pub cpu_perc: String,
    pub mem_usage: String,
}

/// `18.79MiB / 15.44GiB` → bytes of the first figure.
pub fn docker_bytes(text: &str) -> u64 {
    let figure = text.split('/').next().unwrap_or_default().trim();
    let split = figure
        .find(|c: char| c.is_ascii_alphabetic())
        .unwrap_or(figure.len());
    let (number, unit) = figure.split_at(split);
    let number: f64 = number.trim().parse().unwrap_or(0.0);
    let scale = match unit {
        "B" => 1.0,
        "kB" | "KB" => 1e3,
        "KiB" => 1024.0,
        "MB" => 1e6,
        "MiB" => 1024.0 * 1024.0,
        "GB" => 1e9,
        "GiB" => 1024.0 * 1024.0 * 1024.0,
        "TB" => 1e12,
        "TiB" => 1024f64.powi(4),
        _ => 0.0,
    };
    (number * scale) as u64
}

/// `2.24%` → thousandths of a core (100 % is one core).
pub fn docker_cpu(text: &str) -> u64 {
    let value: f64 = text.trim_end_matches('%').trim().parse().unwrap_or(0.0);
    (value * 10.0) as u64
}

pub async fn containers(project: &str) -> Vec<ContainerStats> {
    let Ok(output) = Command::new("docker")
        .args(["stats", "--no-stream", "--format", "{{json .}}"])
        .output()
        .await
    else {
        return Vec::new();
    };
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| serde_json::from_str::<ContainerStats>(line).ok())
        .filter(|c| c.name.starts_with(&format!("{project}-")))
        .collect()
}

pub fn cpu_sample(at: u64, containers: &[ContainerStats]) -> Result<CpuSample> {
    let (busy, idle) = proc_stat(&std::fs::read_to_string("/proc/stat")?);
    Ok(CpuSample {
        at,
        busy,
        idle,
        buzz_usec: BUZZ_CGROUPS
            .iter()
            .map(|dir| cgroup_value(dir, "cpu.stat", Some("usage_usec")))
            .sum(),
        containers: containers.iter().map(|c| docker_cpu(&c.cpu_perc)).sum(),
    })
}

/// The average over the samples kept (about 5 minutes), in thousandths of a
/// core; the containers' share is the mean of their instant readings.
pub fn cpu_split(samples: &[CpuSample], cores: u64) -> Split {
    let total = cores * 1000;
    let (Some(first), Some(last)) = (samples.first(), samples.last()) else {
        return Split {
            total,
            ..Split::default()
        };
    };
    let busy = last.busy.saturating_sub(first.busy);
    let idle = last.idle.saturating_sub(first.idle);
    let secs = last.at.saturating_sub(first.at);
    if busy + idle == 0 || secs == 0 {
        return Split {
            total,
            ..Split::default()
        };
    }
    let used = total * busy / (busy + idle);
    let units = last.buzz_usec.saturating_sub(first.buzz_usec) / secs / 1000;
    let containers = samples.iter().map(|s| s.containers).sum::<u64>() / samples.len() as u64;
    let buzz = (units + containers).min(used);
    Split {
        total,
        buzz,
        other: used - buzz,
    }
}

pub fn memory(containers: &[ContainerStats]) -> Result<Split> {
    let (total, available) = meminfo(&std::fs::read_to_string("/proc/meminfo")?);
    let used = total.saturating_sub(available);
    let units: u64 = BUZZ_CGROUPS
        .iter()
        .map(|dir| cgroup_value(dir, "memory.current", None))
        .sum();
    let docker: u64 = containers.iter().map(|c| docker_bytes(&c.mem_usage)).sum();
    let buzz = (units + docker).min(used);
    Ok(Split {
        total,
        buzz,
        other: used - buzz,
    })
}

/// (total, used) bytes of the filesystem holding `path`.
pub async fn df(path: &Path) -> Option<(u64, u64)> {
    let output = Command::new("df")
        .args(["--block-size=1", "--output=size,used"])
        .arg(path)
        .output()
        .await
        .ok()?;
    let text = String::from_utf8_lossy(&output.stdout);
    let mut values = text.lines().nth(1)?.split_whitespace();
    Some((values.next()?.parse().ok()?, values.next()?.parse().ok()?))
}

pub fn uptime() -> u64 {
    std::fs::read_to_string("/proc/uptime")
        .ok()
        .and_then(|text| text.split('.').next()?.parse().ok())
        .unwrap_or(0)
}

/// `apt-check`'s "<all>;<security>" on its stderr.
pub fn apt_check(text: &str) -> Option<(u32, u32)> {
    let (all, security) = text.trim().split_once(';')?;
    Some((all.parse().ok()?, security.parse().ok()?))
}

pub async fn updates() -> Option<(u32, u32)> {
    if let Ok(output) = Command::new("/usr/lib/update-notifier/apt-check")
        .kill_on_drop(true)
        .output()
        .await
    {
        if let Some(found) = apt_check(&String::from_utf8_lossy(&output.stderr)) {
            return Some(found);
        }
    }
    // Without update-notifier: a simulated upgrade.
    let output = Command::new("apt-get")
        .args(["-s", "-o", "Debug::NoLocking=true", "upgrade"])
        .kill_on_drop(true)
        .output()
        .await
        .ok()?;
    output.status.success().then_some(())?;
    Some(apt_simulated(&String::from_utf8_lossy(&output.stdout)))
}

/// `Inst` lines of `apt-get -s upgrade`: all, and those from a -security
/// pocket.
pub fn apt_simulated(text: &str) -> (u32, u32) {
    let installs: Vec<&str> = text.lines().filter(|l| l.starts_with("Inst ")).collect();
    let security = installs.iter().filter(|l| l.contains("-security")).count();
    (installs.len() as u32, security as u32)
}

pub fn reboot_required() -> bool {
    Path::new("/run/reboot-required").exists()
}

/// A PEM certificate's `notAfter=Feb 28 03:30:00 2027 GMT` → Unix seconds.
/// Read from stdin: no file of it is written where others could reach.
pub async fn certificate_expiry(pem: &str) -> Option<u64> {
    use tokio::io::AsyncWriteExt;
    let mut child = Command::new("openssl")
        .args(["x509", "-noout", "-enddate", "-dateopt", "iso_8601"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .ok()?;
    let mut stdin = child.stdin.take()?;
    stdin.write_all(pem.as_bytes()).await.ok()?;
    drop(stdin);
    let output = child.wait_with_output().await.ok()?;
    let text = String::from_utf8_lossy(&output.stdout);
    let date = text.trim().strip_prefix("notAfter=")?;
    let output = Command::new("date")
        .args(["-u", "-d", date, "+%s"])
        .output()
        .await
        .ok()?;
    String::from_utf8_lossy(&output.stdout).trim().parse().ok()
}

pub fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Never through a link: root reads and writes these in the API's folder.
pub fn read_json<T: for<'de> Deserialize<'de>>(path: &Path) -> Option<T> {
    serde_json::from_slice(&crate::safe_file::read(path).ok()?).ok()
}

pub fn write_json(path: &Path, value: &impl Serialize, mode: u32) -> Result<()> {
    crate::safe_file::put(path, &serde_json::to_vec(value)?, None, None, mode)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proc_files_read_as_numbers() {
        assert_eq!(
            meminfo("MemTotal:       16187412 kB\nMemFree: 1 kB\nMemAvailable:   12860480 kB\n"),
            (16187412 * 1024, 12860480 * 1024)
        );
        assert_eq!(
            proc_stat("cpu  10 0 5 80 5 0 0 0 0 0\ncpu0 1 0 0 0\n"),
            (15, 85)
        );
        assert_eq!(
            docker_bytes("18.79MiB / 15.44GiB"),
            (18.79 * 1048576.0) as u64
        );
        assert_eq!(docker_bytes("512kB / 1GB"), 512_000);
        assert_eq!(docker_cpu("2.24%"), 22);
        assert_eq!(apt_check("12;3"), Some((12, 3)));
        assert_eq!(
            apt_simulated("Inst libc6 [2.41] (2.42 Ubuntu:26.04/resolute-security [amd64])\nInst vim [1] (2 Ubuntu:26.04/resolute-updates [amd64])\nConf vim\n"),
            (2, 1)
        );
    }

    #[test]
    fn cpu_is_averaged_over_the_samples() {
        let samples = [
            CpuSample {
                at: 0,
                busy: 0,
                idle: 0,
                buzz_usec: 0,
                containers: 100,
            },
            CpuSample {
                at: 300,
                busy: 250,
                idle: 750,
                buzz_usec: 60_000_000,
                containers: 300,
            },
        ];
        // 4 cores, a quarter busy: 1000; units 200, containers 200.
        assert_eq!(
            cpu_split(&samples, 4),
            Split {
                total: 4000,
                buzz: 400,
                other: 600
            }
        );
    }
}
