//! Where the disk goes: each part's size, taken every 10 minutes (`du` is
//! slow on a full disk), and a day's figure kept for 30 days for growth.

use std::collections::BTreeMap;
use std::path::Path;

use serde::{Deserialize, Serialize};
use tokio::process::Command;

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Storage {
    /// Bytes per part: database, media, git, folders, workspaces, backups.
    pub parts: BTreeMap<String, u64>,
    /// The filesystem holding them: (total, used).
    pub disk: (u64, u64),
    /// The used bytes at the end of each day, oldest first, 30 at most.
    pub history: Vec<(u64, u64)>,
    /// Days until the disk is full at the last 30 days' growth.
    pub days_left: Option<u64>,
    pub at: u64,
}

/// `du -sb` output: the first figure.
pub fn du_output(text: &str) -> u64 {
    text.split_whitespace()
        .next()
        .and_then(|n| n.parse().ok())
        .unwrap_or(0)
}

pub async fn du(path: &Path) -> u64 {
    if !path.exists() {
        return 0;
    }
    let Ok(output) = Command::new("du")
        .args(["-sb", "-x"])
        .arg(path)
        .kill_on_drop(true)
        .output()
        .await
    else {
        return 0;
    };
    du_output(&String::from_utf8_lossy(&output.stdout))
}

/// A Docker volume's size, read from inside a container so it works where
/// Docker runs in a VM too.
pub async fn volume_size(volume: &str, image: &str) -> u64 {
    let Ok(output) = Command::new("docker")
        .args(["run", "--rm", "--entrypoint", "du", "-v"])
        .arg(format!("{volume}:/v:ro"))
        .args([image, "-sb", "/v"])
        .output()
        .await
    else {
        return 0;
    };
    du_output(&String::from_utf8_lossy(&output.stdout))
}

/// Days left at the last 30 days' growth; None when it doesn't grow.
pub fn days_left(history: &[(u64, u64)], free: u64) -> Option<u64> {
    let (first, last) = (history.first()?, history.last()?);
    let days = last.0.saturating_sub(first.0) / 86_400;
    let grown = last.1.checked_sub(first.1)?;
    if days == 0 || grown == 0 {
        return None;
    }
    Some(free * days / grown)
}

/// Adds today's figure, one per UTC day, keeping 31.
pub fn remember(history: &mut Vec<(u64, u64)>, at: u64, used: u64) {
    let day = at / 86_400;
    match history.last_mut() {
        Some(last) if last.0 / 86_400 == day => *last = (at, used),
        _ => history.push((at, used)),
    }
    if history.len() > 31 {
        history.drain(..history.len() - 31);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn growth_gives_days_left() {
        let mut history = Vec::new();
        remember(&mut history, 0, 100);
        remember(&mut history, 3600, 110);
        assert_eq!(history, vec![(3600, 110)]);
        remember(&mut history, 10 * 86_400 + 3600, 210);
        // 100 bytes in 10 days, 1000 free.
        assert_eq!(days_left(&history, 1000), Some(100));
        assert_eq!(du_output("4096\t/srv\n"), 4096);
    }
}
