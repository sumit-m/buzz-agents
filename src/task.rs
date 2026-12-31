//! `buzz-agents task`: the web app's work that needs root, one request at a
//! time (`buzz-agents-task.service`, a oneshot the API starts and waits for).
//! The API writes `REQUEST`; the task answers in `RESULT`.
//!
//! - harnesses: each preset and its state;
//! - ask: what a harness offers now, asked as its sign-in user (crate::ask);
//! - create: a key, its `[[agent]]`, its user, home and unit; the owner's
//!   attestation (the API's activate) then starts it;
//! - edit: model, mode, shown name, about and memory of every agent with the
//!   key, restarting those that run;
//! - delete: the agent's entry, settings, instructions, markers and
//!   workspace; with no other agent of its key, its user, home and key too.

use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

use anyhow::{bail, Context, Result};
use nix::unistd::{chown, Gid, Group, Uid, User};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use toml_edit::{value, Item, Table};

use crate::communities;
use crate::config::{is_choice, parse_size, reserved, Config};
use crate::dashboard::server::read_json;
use crate::harnesses::{self, State};
use crate::install;
use crate::units::{self, ADMIN_GROUP, API_USER};

pub const REQUEST: &str = "/var/lib/buzz-admin/task.json";
pub const RESULT: &str = "/var/lib/buzz-admin/task-result.json";

/// What the API writes to `REQUEST`: the request, and an id the task writes
/// back with its answer, so the API never takes another request's answer.
#[derive(Debug, Serialize, Deserialize)]
pub struct Envelope {
    pub id: String,
    #[serde(flatten)]
    pub request: Request,
}

/// An id no other request of this server shares.
pub fn request_id() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or_default();
    format!(
        "{nanos}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    )
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case", tag = "kind")]
pub enum Request {
    Harnesses,
    Ask {
        harness: String,
        model: Option<String>,
    },
    #[serde(rename_all = "camelCase")]
    Create {
        relay: String,
        name: String,
        harness: String,
        model: Option<String>,
        mode: Option<String>,
        effort: Option<String>,
    },
    /// A field given replaces the config's; an empty one removes it.
    #[serde(rename_all = "camelCase")]
    Edit {
        name: String,
        model: Option<String>,
        mode: Option<String>,
        display_name: Option<String>,
        about: Option<String>,
        memory_max: Option<String>,
    },
    Delete {
        name: String,
    },
}

pub async fn run(config_path: &Path) -> Result<()> {
    let (id, outcome) = match read_json::<Envelope>(Path::new(REQUEST)) {
        Some(Envelope { id, request }) => (Some(id), handle(config_path, request).await),
        None => (None, Err(anyhow::anyhow!("no request"))),
    };
    let result = match outcome {
        Ok(found) => json!({ "id": id, "ok": found }),
        Err(e) => json!({ "id": id, "error": format!("{e:#}") }),
    };
    let api = User::from_name(API_USER)?.map(|api| api.uid);
    crate::safe_file::put(
        Path::new(RESULT),
        &serde_json::to_vec(&result)?,
        api,
        None,
        0o640,
    )
}

async fn handle(config_path: &Path, request: Request) -> Result<Value> {
    let config = Config::load(config_path)?;
    match request {
        Request::Harnesses => Ok(json!(harnesses::PRESETS
            .iter()
            .map(|preset| json!({
                "id": preset.id,
                "title": preset.title,
                "state": preset.state(&config.homes),
                "models": preset.models,
            }))
            .collect::<Vec<_>>())),
        Request::Ask { harness, model } => {
            let preset = ready(&config, &harness)?;
            let offer = crate::ask::ask(&config, preset, model.as_deref()).await?;
            crate::model_names::keep(&config, preset, &offer.models)?;
            Ok(json!(offer))
        }
        Request::Create {
            relay,
            name,
            harness,
            model,
            mode,
            effort,
        } => create(config_path, &config, &relay, &name, &harness, model, mode, effort).await,
        Request::Edit {
            name,
            model,
            mode,
            display_name,
            about,
            memory_max,
        } => {
            edit(
                config_path,
                &config,
                &name,
                [
                    ("model", model),
                    ("permission_mode", mode),
                    ("display_name", display_name),
                    ("about", about),
                    ("memory_max", memory_max),
                ],
            )
            .await
        }
        Request::Delete { name } => delete(config_path, &config, &name).await,
    }
}

fn ready(config: &Config, harness: &str) -> Result<&'static harnesses::Preset> {
    let preset = harnesses::find(harness).with_context(|| format!("no harness `{harness}`"))?;
    match preset.state(&config.homes) {
        State::Ready => Ok(preset),
        State::NeedsSignIn => bail!(
            "{} needs a sign-in: buzz-server sign-in {} on the server",
            preset.title,
            preset.id
        ),
        State::NotInstalled => bail!(
            "{} isn't installed: buzz-server sign-in {} on the server",
            preset.title,
            preset.id
        ),
    }
}

/// `sonnet` for `Sonnet`: a key and Unix user name; the name shown keeps
/// what was typed.
pub fn slug(name: &str) -> String {
    let mut out = String::new();
    for c in name.trim().chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
        } else if !out.ends_with('-') && !out.is_empty() {
            out.push('-');
        }
    }
    out.trim_end_matches('-').to_string()
}

fn admins() -> Result<Gid> {
    Ok(Group::from_name(ADMIN_GROUP)?
        .context("no admin group: run `sudo buzz-agents install`")?
        .gid)
}

/// The agents' users, homes and units for the config as it now is.
async fn apply(config_path: &Path) -> Result<Config> {
    let config = Config::load(config_path)?;
    install::agents(&config, admins()?)?;
    systemctl(&["daemon-reload"]).await?;
    Ok(config)
}

async fn systemctl(args: &[&str]) -> Result<()> {
    let status = tokio::process::Command::new("systemctl")
        .args(args)
        .status()
        .await
        .context("running systemctl")?;
    if !status.success() {
        bail!("systemctl {} failed", args.join(" "));
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn create(
    config_path: &Path,
    config: &Config,
    relay: &str,
    shown: &str,
    harness: &str,
    model: Option<String>,
    mode: Option<String>,
    effort: Option<String>,
) -> Result<Value> {
    let preset = ready(config, harness)?;
    let relay = config
        .communities
        .iter()
        .find(|r| r.trim_end_matches('/') == relay.trim_end_matches('/'))
        .with_context(|| format!("{relay} isn't a community on this server"))?
        .clone();
    let name = slug(shown);
    if name.is_empty() || name.len() > 26 {
        bail!("Give it a name of 1–26 letters or digits");
    }
    if name.starts_with("signin-") {
        bail!("Names can't start with signin-");
    }
    if reserved(&name).is_some() {
        bail!("{name} is a name this server keeps for itself");
    }
    let key = format!("{name}.key");
    // Asked again after a failure (the web app retries each step): the one
    // made then, not added yet, is the answer.
    if let Some(made) = config.agents.iter().find(|a| {
        a.name == name
            && a.relay == relay
            && a.harness == preset.harness
            && config.attestation_of(a).is_none()
    }) {
        if let Some(pubkey) = config.pubkey_of(made) {
            return Ok(json!({ "name": name, "pubkey": pubkey }));
        }
    }
    if config.agents.iter().any(|a| a.name == name || a.key_name() == key)
        || config.secrets.join(&key).exists()
    {
        bail!("An agent named {name} already exists on this server");
    }
    let user = format!("buzz-{name}");
    if User::from_name(&user)?.is_some() || Group::from_name(&user)?.is_some() {
        bail!("{name} is taken by another user on this server");
    }
    for value in [&model, &mode, &effort].into_iter().flatten() {
        if !is_choice(value) {
            bail!("`{value}` isn't something the harness offers");
        }
    }
    if !preset.models && (model.is_some() || mode.is_some() || effort.is_some()) {
        bail!("{} has no models, modes or effort", preset.title);
    }
    let pubkey = keygen(&config.secrets.join(&key))?;
    let mut table = Table::new();
    table.insert("name", value(&name));
    if shown.trim() != name {
        table.insert("display_name", value(shown.trim()));
    }
    table.insert("relay", value(&relay));
    table.insert("harness", value(preset.harness.name()));
    for (field, chosen) in [("model", model), ("permission_mode", mode), ("effort", effort)] {
        if let Some(chosen) = chosen {
            table.insert(field, value(chosen));
        }
    }
    let mut doc = communities::load(config_path)?;
    match doc.get_mut("agent").and_then(Item::as_array_of_tables_mut) {
        Some(agents) => agents.push(table),
        None => {
            let mut agents = toml_edit::ArrayOfTables::new();
            agents.push(table);
            doc.insert("agent", Item::ArrayOfTables(agents));
        }
    }
    if let Err(e) = communities::save(config_path, &doc) {
        let _ = std::fs::remove_file(config.secrets.join(&key));
        return Err(e);
    }
    let started = async {
        apply(config_path).await?;
        systemctl(&["enable", &units::unit_name(&name)]).await
    };
    if let Err(e) = started.await {
        // Half made, it would stay in the config but never show: undo it all,
        // so the name is free and nothing is left behind.
        let undone = match Config::load(config_path) {
            Ok(config) => delete(config_path, &config, &name).await.map(drop),
            Err(load) => Err(load),
        };
        return Err(match undone {
            Ok(()) => e,
            Err(undo) => e.context(format!("and undoing it failed: {undo:#}")),
        });
    }
    Ok(json!({ "name": name, "pubkey": pubkey }))
}

fn keygen(path: &Path) -> Result<String> {
    use std::io::Write;
    let keys = nostr::Keys::generate();
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o640)
        .open(path)
        .with_context(|| format!("creating {}", path.display()))?;
    writeln!(file, "{}", keys.secret_key().to_secret_hex())?;
    chown(path, Some(Uid::from_raw(0)), Some(admins()?))?;
    Ok(keys.public_key().to_hex())
}

async fn edit(
    config_path: &Path,
    config: &Config,
    name: &str,
    fields: [(&str, Option<String>); 5],
) -> Result<Value> {
    let agent = config.agent(name)?;
    let key = agent.key_name();
    for (field, wanted) in &fields {
        let Some(wanted) = wanted.as_deref().filter(|w| !w.is_empty()) else {
            continue;
        };
        match *field {
            "model" | "permission_mode" if !is_choice(wanted) => {
                bail!("`{wanted}` isn't something the harness offers")
            }
            "memory_max" => {
                parse_size(wanted)?;
            }
            "display_name" | "about" if wanted.chars().count() > 500 => {
                bail!("{field} is too long")
            }
            _ => {}
        }
    }
    let mut doc = communities::load(config_path)?;
    let agents = doc
        .get_mut("agent")
        .and_then(Item::as_array_of_tables_mut)
        .context("no agents")?;
    let names: Vec<String> = config
        .agents
        .iter()
        .filter(|a| a.key_name() == key)
        .map(|a| a.name.clone())
        .collect();
    for table in agents.iter_mut() {
        let this = table.get("name").and_then(Item::as_str).unwrap_or_default();
        if !names.iter().any(|n| n == this) {
            continue;
        }
        for (field, wanted) in &fields {
            match wanted.as_deref().map(str::trim) {
                None => {}
                Some("") => {
                    table.remove(field);
                }
                Some(wanted) => {
                    table.insert(field, value(wanted));
                }
            }
        }
    }
    communities::save(config_path, &doc)?;
    apply(config_path).await?;
    for name in &names {
        units::try_restart(name).await?;
    }
    Ok(json!({ "names": names }))
}

/// Removes everything that can fail first and the config entry last, so a
/// failed delete leaves the agent listed and a retry finishes it.
pub async fn delete(config_path: &Path, config: &Config, name: &str) -> Result<Value> {
    let agent = config.agent(name)?.clone();
    let _ = systemctl(&["disable", "--now", &units::unit_name(name)]).await;
    for path in [
        config.settings_of(&agent),
        config.instructions_of(&agent),
        config.disabled_marker(&agent),
    ] {
        let _ = std::fs::remove_file(path);
    }
    crate::respond_to::forget(Path::new(crate::respond_to::ROOT), config, &agent);
    remove_workspace(&config.home_for(&agent), &agent.name)?;
    let shared = config
        .agents
        .iter()
        .any(|a| a.name != name && a.key_name() == agent.key_name());
    if !shared {
        let user = config.user_for(&agent);
        if let Some(found) = User::from_name(&user)? {
            // Its Folder files go to the file server and its number leaves
            // every Folder's ACL, so neither keeps a number `useradd` could
            // give a new agent.
            crate::folders::forget(found.uid.as_raw())?;
            crate::folders::normalize(None, None)?;
            let status = tokio::process::Command::new("userdel")
                .arg(&user)
                .status()
                .await?;
            if !status.success() {
                bail!("userdel {user} failed");
            }
        }
        let home = config.home_of(&user);
        if home.exists() {
            std::fs::remove_dir_all(&home)?;
        }
        let stem = agent.key_stem();
        for path in [
            config.secrets.join(agent.key_name()),
            config.auth.join(format!("{stem}.pub")),
            config.auth.join(format!("{stem}.tag")),
        ] {
            let _ = std::fs::remove_file(path);
        }
    }
    let mut doc = communities::load(config_path)?;
    if let Some(agents) = doc.get_mut("agent").and_then(Item::as_array_of_tables_mut) {
        agents.retain(|table| table.get("name").and_then(Item::as_str) != Some(name));
    }
    communities::save(config_path, &doc)?;
    apply(config_path).await?;
    Ok(json!({ "copyLeft": shared }))
}

/// `<home>/workspaces/<name>`, removed through `workspaces` as opened, never
/// a symlink the agent left in its place: a link at either name is removed
/// or left, never followed.
fn remove_workspace(home: &Path, name: &str) -> Result<()> {
    use nix::errno::Errno;
    use nix::fcntl::OFlag;
    use std::os::fd::AsRawFd;
    let flags = OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC;
    let workspaces = home.join("workspaces");
    let dir = match nix::fcntl::open(&workspaces, flags, nix::sys::stat::Mode::empty()) {
        Ok(dir) => dir,
        Err(Errno::ENOENT | Errno::ENOTDIR | Errno::ELOOP) => return Ok(()),
        Err(e) => return Err(e).with_context(|| format!("opening {}", workspaces.display())),
    };
    let path = Path::new("/proc/self/fd")
        .join(dir.as_raw_fd().to_string())
        .join(name);
    let removed = match std::fs::symlink_metadata(&path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => Err(e),
        Ok(meta) if meta.is_dir() => std::fs::remove_dir_all(&path),
        Ok(_) => std::fs::remove_file(&path),
    };
    removed.with_context(|| format!("removing {}", workspaces.join(name).display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_typed_name_becomes_a_key_name() {
        assert_eq!(slug("Sonnet"), "sonnet");
        assert_eq!(slug("  My  Helper! "), "my-helper");
        assert_eq!(slug("grok-4.7 fast"), "grok-4-7-fast");
        assert_eq!(slug("!!"), "");
    }

    #[test]
    fn requests_read_as_the_api_writes_them() {
        let create: Request = serde_json::from_str(
            r#"{"kind":"create","relay":"wss://a.example","name":"Sonnet","harness":"claude","model":"sonnet","mode":"auto","effort":"high"}"#,
        )
        .unwrap();
        assert!(matches!(create, Request::Create { ref name, .. } if name == "Sonnet"));
        let edit: Request =
            serde_json::from_str(r#"{"kind":"edit","name":"sonnet","memoryMax":"2G"}"#).unwrap();
        assert!(matches!(edit, Request::Edit { memory_max: Some(ref m), .. } if m == "2G"));

        let written = serde_json::to_string(&Envelope {
            id: request_id(),
            request: Request::Delete {
                name: "sonnet".into(),
            },
        })
        .unwrap();
        let read: Envelope = serde_json::from_str(&written).unwrap();
        assert!(matches!(read.request, Request::Delete { ref name } if name == "sonnet"));
        assert_ne!(request_id(), request_id(), "each request gets its own id");
    }

    /// An agent that made its `workspaces` a link elsewhere gets nothing
    /// there deleted; its own workspace goes.
    #[test]
    fn a_linked_workspaces_folder_is_not_followed() {
        use std::os::unix::fs::symlink;
        let home = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::create_dir(outside.path().join("claude")).unwrap();
        symlink(outside.path(), home.path().join("workspaces")).unwrap();
        remove_workspace(home.path(), "claude").unwrap();
        assert!(outside.path().join("claude").exists());

        std::fs::remove_file(home.path().join("workspaces")).unwrap();
        std::fs::create_dir_all(home.path().join("workspaces/claude/src")).unwrap();
        remove_workspace(home.path(), "claude").unwrap();
        assert!(!home.path().join("workspaces/claude").exists());
    }
}
