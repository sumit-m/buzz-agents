//! `buzz-agents refresh-logins`: root, daily (its timer). Codex's ChatGPT
//! sign-in gives a 10-day access token and a refresh token that can be used
//! only once, so agents holding copies of one login would sign each other
//! out at the first refresh. This refreshes the store's login once, days
//! before the access token expires, and hands it to every Codex agent.
//! Codex re-reads its login from disk before it would refresh (and after a
//! 401), so its agents pick the new one up and never refresh themselves.

use std::io::Write;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context, Result};
use nix::fcntl::{Flock, FlockArg};
use nix::unistd::{chown, Gid, Uid};
use serde_json::{json, Value};

use crate::config::Config;

const CODEX_AUTH: &str = ".codex/auth.json";
/// Codex's own lock for writing `auth.json` (codex-rs/login, storage.rs).
const CODEX_LOCK: &str = ".codex/auth.lock";
/// Codex's public OAuth client and token endpoint (codex-rs/login, manager.rs).
const CODEX_CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";
const CODEX_ISSUER: &str = "https://auth.openai.com";
/// Refresh once less than this is left: a timer that misses a few days still
/// gets there before the agents would.
const MARGIN_SECS: u64 = 3 * 86_400;

/// Installs and starts, or stops and removes, the daily timer.
pub fn timer(on: bool) -> Result<()> {
    use crate::install::{run, write};
    use crate::units::{login_refresh_units, LOGIN_REFRESH_TIMER};
    let unit_dir = Path::new(crate::units::UNIT_DIR);
    let units = login_refresh_units(Path::new(crate::config::DEFAULT_CONFIG));
    if on {
        for (name, text) in &units {
            write(&unit_dir.join(name), text)?;
        }
        run("systemctl", &["daemon-reload"])?;
        run("systemctl", &["enable", "--now", LOGIN_REFRESH_TIMER])?;
    } else {
        let _ = run("systemctl", &["disable", "--now", LOGIN_REFRESH_TIMER]);
        for (name, _) in &units {
            let _ = std::fs::remove_file(unit_dir.join(name));
        }
        run("systemctl", &["daemon-reload"])?;
    }
    Ok(())
}

pub fn run(config: &Config, force: bool) -> Result<()> {
    let Some(preset) = crate::harnesses::find("codex") else {
        return Ok(());
    };
    let store = preset.store(&config.homes);
    let path = store.join(CODEX_AUTH);
    if !path.exists() {
        return Ok(());
    }
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(store.join(CODEX_LOCK))
        .context("opening Codex's auth.lock")?;
    let _lock = Flock::lock(lock, FlockArg::LockExclusive)
        .map_err(|(_, e)| e)
        .context("locking Codex's auth.lock")?;

    let mut auth: Value = serde_json::from_str(&std::fs::read_to_string(&path)?)
        .context("reading the Codex sign-in")?;
    let tokens = auth
        .get("tokens")
        .filter(|t| t.is_object())
        .context("the Codex sign-in has no ChatGPT tokens")?;
    let text = |key: &str| tokens.get(key).and_then(Value::as_str).unwrap_or_default();
    let expires = jwt_expiry(text("access_token")).context("reading the access token's expiry")?;
    let now = now_secs();
    if !force && expires > now + MARGIN_SECS {
        println!("codex: fresh until {}", rfc3339(expires));
        return Ok(());
    }
    let issuer = tokens
        .pointer("/oauth_provenance/issuer")
        .and_then(Value::as_str)
        .unwrap_or(CODEX_ISSUER)
        .trim_end_matches('/');
    let fresh = refresh(&format!("{issuer}/oauth/token"), text("refresh_token"))?;

    let tokens = auth["tokens"]
        .as_object_mut()
        .context("tokens changed shape")?;
    for key in ["id_token", "access_token", "refresh_token"] {
        if let Some(value) = fresh
            .get(key)
            .and_then(Value::as_str)
            .filter(|v| !v.is_empty())
        {
            tokens.insert(key.to_string(), value.into());
        }
    }
    auth["last_refresh"] = rfc3339(now).into();
    replace(&path, &serde_json::to_string_pretty(&auth)?)?;
    let until = jwt_expiry(auth["tokens"]["access_token"].as_str().unwrap_or_default())
        .map(rfc3339)
        .unwrap_or_else(|_| "unknown".into());

    let mut handed = Vec::new();
    for agent in config
        .agents
        .iter()
        .filter(|a| a.preset().is_some_and(|p| p.id == "codex"))
    {
        match crate::hand_over::hand_over(config, &agent.name) {
            Ok(()) => handed.push(agent.name.as_str()),
            Err(e) => eprintln!("codex: {} kept its old login: {e:#}", agent.name),
        }
    }
    println!(
        "codex: refreshed, valid until {until}; handed to {}",
        if handed.is_empty() {
            "no agent".into()
        } else {
            handed.join(", ")
        }
    );
    Ok(())
}

/// The token endpoint's answer to a refresh, as Codex asks for it (a JSON
/// body). The body goes on stdin, never the command line, and an error shows
/// only its status and code: the provider may echo credentials.
fn refresh(url: &str, refresh_token: &str) -> Result<Value> {
    if refresh_token.is_empty() {
        bail!("the Codex sign-in has no refresh token; sign in again");
    }
    let body = json!({
        "client_id": CODEX_CLIENT_ID,
        "grant_type": "refresh_token",
        "refresh_token": refresh_token,
    });
    let mut child = Command::new("curl")
        .args(["-sS", "--max-time", "45", "-X", "POST"])
        .args([
            "-H",
            "Content-Type: application/json",
            "--data-binary",
            "@-",
        ])
        .args(["-w", "\n%{http_code}", url])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("running curl")?;
    child
        .stdin
        .take()
        .context("curl's stdin")?
        .write_all(body.to_string().as_bytes())?;
    let output = child.wait_with_output()?;
    if !output.status.success() {
        bail!(
            "the token request failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let (answer, status) = text.rsplit_once('\n').unwrap_or(("", text.as_ref()));
    let answer: Value = serde_json::from_str(answer).unwrap_or(Value::Null);
    if status.trim() != "200" {
        let code = answer
            .pointer("/error/code")
            .or_else(|| answer.get("error"))
            .and_then(Value::as_str)
            .unwrap_or("no code");
        bail!(
            "the token endpoint refused the refresh ({}, {code}); sign Codex in again",
            status.trim()
        );
    }
    if answer.get("access_token").and_then(Value::as_str).is_none() {
        bail!("the token endpoint answered without an access token");
    }
    Ok(answer)
}

/// Writes `text` over `path` in one step, keeping its owner and mode.
fn replace(path: &Path, text: &str) -> Result<()> {
    let meta = std::fs::metadata(path)?;
    let tmp = path.with_extension("refresh");
    std::fs::write(&tmp, text)?;
    chown(
        &tmp,
        Some(Uid::from_raw(meta.uid())),
        Some(Gid::from_raw(meta.gid())),
    )?;
    std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(meta.mode() & 0o7777))?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

/// A JWT's `exp`, in seconds since the epoch.
fn jwt_expiry(jwt: &str) -> Result<u64> {
    let payload = jwt.split('.').nth(1).context("not a JWT")?;
    let claims: Value = serde_json::from_slice(&base64url(payload)?)?;
    claims.get("exp").and_then(Value::as_u64).context("no exp")
}

fn base64url(text: &str) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(text.len() * 3 / 4);
    let (mut bits, mut count) = (0u32, 0);
    for byte in text.bytes().filter(|b| *b != b'=') {
        let value = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'-' | b'+' => 62,
            b'_' | b'/' => 63,
            _ => bail!("not base64url"),
        };
        bits = (bits << 6) | u32::from(value);
        count += 6;
        if count >= 8 {
            count -= 8;
            out.push((bits >> count) as u8);
        }
    }
    Ok(out)
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// `2026-12-18T21:11:45Z`.
fn rfc3339(secs: u64) -> String {
    let days = (secs / 86_400) as i64;
    let rest = secs % 86_400;
    // Howard Hinnant's civil_from_days.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        rest / 3_600,
        rest % 3_600 / 60,
        rest % 60
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_a_jwt_expiry_and_formats_utc() {
        // {"exp":1797628305} → 2026-12-18T21:11:45Z
        let payload = "eyJleHAiOjE3OTc2MjgzMDV9";
        assert_eq!(
            jwt_expiry(&format!("h.{payload}.s")).unwrap(),
            1_797_628_305
        );
        assert_eq!(rfc3339(1_797_628_305), "2026-12-18T21:11:45Z");
        assert!(jwt_expiry("opaque").is_err());
    }
}
