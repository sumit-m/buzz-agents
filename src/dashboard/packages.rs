//! The Packages section: each of our released packages as buzz-server
//! installed it (`RELEASES`) and its latest release on GitHub, asked every
//! `LATEST_SECS`, and again after an Update or Check now (`CHECK_LATEST`), through
//! github.com's `releases/latest` redirect, as buzz-server's `latest_tag`
//! does: no API, no token, no rate limit.

use std::collections::BTreeMap;
use std::path::Path;

use serde::{Deserialize, Serialize};
use tokio::process::Command;

/// buzz-server's record of each repository's installed release tag.
pub const RELEASES: &str = "/var/lib/buzz-server/releases";
/// Where a harness's sign-in store lives once it is installed.
const HOMES: &str = "/var/lib/buzz-agents";
pub const LATEST_SECS: u64 = 600;
/// Present after an Update or Check now: the next collection asks GitHub at
/// once. In the API's folder, so it can ask.
pub const CHECK_LATEST: &str = "/var/lib/buzz-admin/check-latest";

/// (package, repository, harness): the harness is set for a media agent,
/// shown as not installed until its sign-in store exists.
const PACKAGES: [(&str, &str, Option<&str>); 7] = [
    ("relay", "buzz", None),
    ("web", "buzz-web", None),
    ("agents", "buzz-agents", None),
    ("board", "buzz-board", None),
    ("mage", "mage-agent", Some("mage")),
    ("imagine", "grok-imagine-agent", Some("imagine")),
    ("gpt-image", "gpt-image-agent", Some("gpt-image")),
];

#[derive(Debug, Default, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Package {
    pub name: String,
    /// None for a media agent whose harness isn't installed.
    pub installed: Option<String>,
    /// None until GitHub answered.
    pub latest: Option<String>,
}

#[derive(Debug, Default, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Packages {
    pub rows: Vec<Package>,
    /// When the latest releases were last asked for (Unix s).
    pub checked: Option<u64>,
}

/// The rows from buzz-server's records under `releases` and the sign-in
/// stores under `homes`; none on a server set up without buzz-server.
pub fn read(
    releases: &Path,
    homes: &Path,
    latest: &BTreeMap<String, String>,
    checked: Option<u64>,
) -> Option<Packages> {
    if !releases.is_dir() {
        return None;
    }
    let rows = PACKAGES
        .iter()
        .map(|(name, repo, harness)| {
            let installed_harness =
                harness.is_none_or(|id| homes.join(format!("buzz-signin-{id}")).is_dir());
            Package {
                name: name.to_string(),
                installed: installed_harness
                    .then(|| tag(&releases.join(repo)))
                    .flatten(),
                latest: latest.get(*repo).cloned(),
            }
        })
        .collect();
    Some(Packages { rows, checked })
}

pub fn read_installed(latest: &BTreeMap<String, String>, checked: Option<u64>) -> Option<Packages> {
    read(Path::new(RELEASES), Path::new(HOMES), latest, checked)
}

/// A recorded tag, when it is one of ours (`<prefix>-<date>-<time>-<commit>`).
fn tag(file: &Path) -> Option<String> {
    let text = std::fs::read_to_string(file).ok()?;
    let tag = text.trim();
    let shaped = !tag.is_empty()
        && tag.len() <= 64
        && tag
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'.' || b == b'-');
    shaped.then(|| tag.to_string())
}

/// Each repository's latest release tag; one GitHub can't answer is left out.
pub async fn latest() -> BTreeMap<String, String> {
    let owner = std::env::var("BUZZ_GITHUB_OWNER").unwrap_or_else(|_| "sumit-m".into());
    let mut found = BTreeMap::new();
    for (_, repo, _) in PACKAGES {
        let url = format!("https://github.com/{owner}/{repo}/releases/latest");
        let Ok(output) = Command::new("curl")
            .args(["-fsSI", "--max-time", "20", &url])
            .output()
            .await
        else {
            continue;
        };
        if let Some(tag) = redirect_tag(&String::from_utf8_lossy(&output.stdout)) {
            found.insert(repo.to_string(), tag);
        }
    }
    found
}

/// The tag github.com redirects `releases/latest` to.
fn redirect_tag(headers: &str) -> Option<String> {
    let location = headers.lines().find_map(|line| {
        let (name, value) = line.split_once(':')?;
        name.trim()
            .eq_ignore_ascii_case("location")
            .then(|| value.trim())
    })?;
    let tag = location.rsplit('/').next()?;
    (!tag.is_empty() && tag != "releases" && location.contains("/releases/tag/"))
        .then(|| tag.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rows_come_from_buzz_server_s_records_and_installed_harnesses() {
        let releases = tempfile::tempdir().unwrap();
        let homes = tempfile::tempdir().unwrap();
        std::fs::write(
            releases.path().join("buzz"),
            "relay-2026.12.11-2037-3d2d3fe\n",
        )
        .unwrap();
        std::fs::write(releases.path().join("buzz-web"), "Not a tag\n").unwrap();
        std::fs::write(
            releases.path().join("mage-agent"),
            "mage-2026.12.11-2024-f172e59\n",
        )
        .unwrap();
        std::fs::write(
            releases.path().join("grok-imagine-agent"),
            "imagine-2026.12.11-2024-b506e31\n",
        )
        .unwrap();
        std::fs::create_dir(homes.path().join("buzz-signin-mage")).unwrap();
        let latest = BTreeMap::from([(
            "buzz".to_string(),
            "relay-2026.12.12-0930-a41c0d2".to_string(),
        )]);
        let packages = read(releases.path(), homes.path(), &latest, Some(5)).unwrap();
        let row = |name: &str| {
            packages
                .rows
                .iter()
                .find(|r| r.name == name)
                .unwrap()
                .clone()
        };
        assert_eq!(packages.rows.len(), 7);
        assert_eq!(packages.checked, Some(5));
        assert_eq!(
            row("relay").installed.as_deref(),
            Some("relay-2026.12.11-2037-3d2d3fe")
        );
        assert_eq!(
            row("relay").latest.as_deref(),
            Some("relay-2026.12.12-0930-a41c0d2")
        );
        assert_eq!(row("web").installed, None);
        assert_eq!(
            row("mage").installed.as_deref(),
            Some("mage-2026.12.11-2024-f172e59")
        );
        // Its release was fetched, but its harness isn't installed.
        assert_eq!(row("imagine").installed, None);
        assert!(read(&releases.path().join("absent"), homes.path(), &latest, None).is_none());
    }

    #[test]
    fn the_latest_tag_is_where_github_redirects() {
        let headers = "HTTP/2 302\r\nserver: github.com\r\nLocation: https://github.com/sumit-m/buzz/releases/tag/relay-2026.12.11-2037-3d2d3fe\r\n\r\n";
        assert_eq!(
            redirect_tag(headers).as_deref(),
            Some("relay-2026.12.11-2037-3d2d3fe")
        );
        // No release yet: github.com sends the releases page itself.
        assert_eq!(
            redirect_tag("HTTP/2 302\r\nlocation: https://github.com/sumit-m/buzz/releases\r\n"),
            None
        );
    }
}
