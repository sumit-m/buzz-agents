//! `sudo buzz-agents install`: the system side, the only step that needs
//! root. Creates the admin group and one user per key with a home under
//! `homes`, the folders binaries, config and keys go in, the units and the
//! polkit rule. Safe to run again after adding agents or keys.
//!
//! Who owns what:
//! - `/opt/buzz-agents`, `/etc/buzz-agents`: root, group `buzz-agents-admin`,
//!   writable by that group (installs and config without sudo), read-only to
//!   agents; `secrets/` within is the group's only.
//! - each home: its user, group `buzz-agents-admin`, `2770`: the agent and
//!   the admins, nobody else.

use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;

use anyhow::{bail, Context, Result};
use nix::unistd::{chown, Gid, Group, Uid, User};

use crate::config::Config;
use crate::folders;
use crate::harnesses;
use crate::units::{
    self, ADMIN_GROUP, API_SOCKET, API_UNIT, API_USER, POLKIT_RULE, TARGET, TASK_UNIT, UNIT_DIR,
};

pub fn install(config: &Config, config_path: &Path, admin: Option<String>) -> Result<()> {
    if !Uid::effective().is_root() {
        bail!("install sets up users and units: run it with sudo");
    }
    let installed_config = units::default_config_path();
    group(ADMIN_GROUP)?;
    let admin = admin.or_else(|| std::env::var("SUDO_USER").ok());
    if let Some(admin) = &admin {
        run("usermod", &["-aG", ADMIN_GROUP, admin])?;
        println!("{admin} is in {ADMIN_GROUP} (new logins pick it up)");
    }
    let admins = Group::from_name(ADMIN_GROUP)?.context("admin group")?.gid;
    // Folders: agents get the group from their units, admins join it to read
    // them. The folder server (buzz-web deploy/files) owns the root.
    group(folders::GROUP)?;
    if let Some(admin) = &admin {
        run("usermod", &["-aG", folders::GROUP, admin])?;
    }

    for dir in [
        "/opt/buzz-agents",
        "/opt/buzz-agents/bin",
        "/etc/buzz-agents",
    ] {
        directory(Path::new(dir), Uid::from_raw(0), admins, 0o2775)?;
    }
    directory(&config.secrets, Uid::from_raw(0), admins, 0o2770)?;
    directory(&config.homes, Uid::from_raw(0), Gid::from_raw(0), 0o751)?;
    if config_path != installed_config && !installed_config.exists() {
        std::fs::copy(config_path, installed_config)?;
        chown(installed_config, Some(Uid::from_raw(0)), Some(admins))?;
        std::fs::set_permissions(installed_config, std::fs::Permissions::from_mode(0o664))?;
        println!(
            "copied {} to {}",
            config_path.display(),
            installed_config.display()
        );
    }

    system_user(API_USER, "/nonexistent")?;
    let api = User::from_name(API_USER)?.context("created above")?.uid;
    // Public: each key's public key, and the owner's attestation the API keeps.
    directory(&config.auth, api, admins, 0o2775)?;
    directory(&config.instructions, api, admins, 0o2775)?;
    owners_by_name(config, installed_config, admins, api)?;
    let unit_dir = Path::new(UNIT_DIR);
    write(
        &unit_dir.join("buzz-agent@.service"),
        &units::template(installed_config),
    )?;
    write(&unit_dir.join(TARGET), &units::target())?;
    write(&unit_dir.join(API_SOCKET), &units::api_socket())?;
    write(
        &unit_dir.join(API_UNIT),
        &units::api_unit(config, installed_config),
    )?;
    write(&unit_dir.join(TASK_UNIT), &units::task_unit(installed_config))?;
    let wanted = agents(config, admins)?;
    write(
        Path::new(POLKIT_RULE),
        &units::polkit_rule(&[API_USER.to_string()]),
    )?;
    // The owner's dashboard and the nightly backup need the admin user,
    // who owns the server checkout and the backups.
    directory(Path::new(crate::dashboard::STATE_DIR), api, Gid::from_raw(0), 0o755)?;
    let mut timers = Vec::new();
    match &admin {
        Some(admin) => {
            let home = User::from_name(admin)?
                .with_context(|| format!("no user {admin}"))?
                .dir;
            for (name, text) in units::dashboard_units(installed_config, admin)
                .into_iter()
                .chain(units::backup_units(admin, &home))
            {
                write(&unit_dir.join(name), &text)?;
            }
            timers.extend([
                "buzz-admin-collect.timer",
                "buzz-folder-access.timer",
                "buzz-backup.timer",
            ]);
        }
        None => println!("no admin user (--admin): the dashboard and the backup timer are left out"),
    }

    run("systemctl", &["daemon-reload"])?;
    let mut enable = vec!["enable", TARGET];
    enable.extend(wanted.iter().map(String::as_str));
    run("systemctl", &enable)?;
    run("systemctl", &["enable", "--now", API_SOCKET])?;
    for timer in timers {
        run("systemctl", &["enable", "--now", timer])?;
    }
    // A running API keeps the old binary and units until restarted.
    run("systemctl", &["try-restart", API_UNIT])?;
    println!(
        "installed {} agent unit(s); start them with `systemctl start {TARGET}`",
        wanted.len()
    );
    Ok(())
}

/// The agents' side, also after the web app creates or deletes one
/// (crate::task): a user and home per key, each preset's sign-in store, the
/// public keys, a drop-in per agent and no units for agents gone. Returns
/// the agents' units; the caller reloads systemd.
pub fn agents(config: &Config, admins: Gid) -> Result<Vec<String>> {
    for user in config.users() {
        let home = config.home_of(&user);
        system_user(&user, &home.to_string_lossy())?;
        let uid = User::from_name(&user)?.context("just created")?.uid;
        directory(&home, uid, admins, 0o2770)?;
    }
    for preset in harnesses::PRESETS {
        if config.agents.iter().any(|a| a.harness == preset.harness) {
            store(config, preset)?;
        }
    }
    for agent in &config.agents {
        let keys = nostr::Keys::parse(&config.read_secret(&agent.key_name())?)
            .with_context(|| format!("key {}", agent.key_name()))?;
        let path = config.auth.join(format!("{}.pub", agent.key_stem()));
        crate::safe_file::put(
            &path,
            format!("{}\n", keys.public_key().to_hex()).as_bytes(),
            Some(Uid::from_raw(0)),
            Some(admins),
            0o644,
        )?;
        // Where the store's folders are bound in.
        if let Some(preset) = agent.preset() {
            let user = User::from_name(&config.user_for(agent))?.context("created above")?;
            let home = config.home_for(agent);
            for dir in preset.shared {
                let mut path = home.clone();
                for part in Path::new(dir).components() {
                    path.push(part);
                    if !path.exists() {
                        directory(&path, user.uid, user.gid, 0o700)?;
                    }
                }
            }
        }
    }
    let unit_dir = Path::new(UNIT_DIR);
    let wanted: Vec<String> = config
        .agents
        .iter()
        .map(|a| units::unit_name(&a.name))
        .collect();
    for agent in &config.agents {
        let dir = unit_dir.join(format!("{}.d", units::unit_name(&agent.name)));
        std::fs::create_dir_all(&dir)?;
        write(&dir.join("agent.conf"), &units::drop_in(config, agent))?;
    }
    for unit in stale_instances(unit_dir, &wanted)? {
        let _ = Command::new("systemctl")
            .args(["disable", "--now", &unit])
            .status();
        std::fs::remove_dir_all(unit_dir.join(format!("{unit}.d")))?;
        println!("removed {unit}");
    }
    Ok(wanted)
}

/// A harness's sign-in store: its keyless user and group, and a home only
/// they and its agents (by the group) read. Others may pass through, so
/// `status` sees whether the login is there.
pub fn store(config: &Config, preset: &harnesses::Preset) -> Result<()> {
    let user = harnesses::store_user(preset);
    let home = preset.store(&config.homes);
    system_user(&user, &home.to_string_lossy())?;
    let found = User::from_name(&user)?.context("just created")?;
    directory(&home, found.uid, found.gid, 0o2771)?;
    reachable_logins(&home, &preset.logins())
}

/// Backups run as the admin, who can only keep a login they can reach: the
/// folders down to each login traversable by anyone, never listable. The
/// logins themselves keep their own modes.
fn reachable_logins(home: &Path, logins: &[&str]) -> Result<()> {
    for login in logins {
        let mut dir = home.to_path_buf();
        for part in Path::new(login).parent().into_iter().flat_map(Path::components) {
            dir.push(part);
            let Ok(meta) = std::fs::metadata(&dir) else { break };
            let mode = meta.permissions().mode();
            if meta.is_dir() && mode & 0o001 == 0 {
                std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(mode | 0o001))?;
            }
        }
    }
    Ok(())
}

/// Owners by name, never by the numbers a restore brings back (IDs differ
/// on another machine): the config and keys root's and the admins', what
/// the API writes the API's.
fn owners_by_name(config: &Config, installed_config: &Path, admins: Gid, api: Uid) -> Result<()> {
    let root = Uid::from_raw(0);
    if installed_config.exists() {
        chown(installed_config, Some(root), Some(admins))?;
    }
    for (dir, owner, mode) in [
        (&config.secrets, root, Some(0o640)),
        (&config.auth, api, None),
        (&config.instructions, api, None),
    ] {
        let Ok(entries) = std::fs::read_dir(dir) else { continue };
        for entry in entries {
            let entry = entry?;
            // The API owns `auth` and `instructions`: a link there is left.
            if !entry.file_type()?.is_file() {
                continue;
            }
            let path = entry.path();
            let owner = if path.extension().is_some_and(|e| e == "pub") { root } else { owner };
            crate::safe_file::own(&path, Some(owner), Some(admins), mode)?;
        }
    }
    Ok(())
}

fn system_user(name: &str, home: &str) -> Result<()> {
    if User::from_name(name)?.is_none() {
        run(
            "useradd",
            &[
                "--system",
                "--user-group",
                "--no-create-home",
                "--home-dir",
                home,
                "--shell",
                "/usr/sbin/nologin",
                name,
            ],
        )?;
        println!("created user {name}");
    }
    Ok(())
}

fn group(name: &str) -> Result<()> {
    if Group::from_name(name)?.is_none() {
        run("groupadd", &["--system", name])?;
        println!("created group {name}");
    }
    Ok(())
}

fn directory(path: &Path, owner: Uid, group: Gid, mode: u32) -> Result<()> {
    std::fs::create_dir_all(path).with_context(|| format!("creating {}", path.display()))?;
    chown(path, Some(owner), Some(group)).with_context(|| format!("chown {}", path.display()))?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
        .with_context(|| format!("chmod {}", path.display()))
}

pub fn write(path: &Path, text: &str) -> Result<()> {
    std::fs::write(path, text).with_context(|| format!("writing {}", path.display()))?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o644))?;
    Ok(())
}

/// Agent instances with a drop-in that the config no longer lists.
fn stale_instances(unit_dir: &Path, wanted: &[String]) -> Result<Vec<String>> {
    let mut stale = Vec::new();
    for entry in std::fs::read_dir(unit_dir)? {
        let name = entry?.file_name().to_string_lossy().into_owned();
        if let Some(unit) = name.strip_suffix(".d") {
            if unit.starts_with("buzz-agent@")
                && unit != "buzz-agent@.service"
                && !wanted.iter().any(|w| w == unit)
            {
                stale.push(unit.to_string());
            }
        }
    }
    Ok(stale)
}

pub fn run(program: &str, args: &[&str]) -> Result<()> {
    let status = Command::new(program)
        .args(args)
        .status()
        .with_context(|| format!("running {program}"))?;
    if !status.success() {
        bail!("{program} {} failed: {status}", args.join(" "));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_login_in_a_private_folder_is_reachable_for_backups() {
        let home = tempfile::tempdir().unwrap();
        let dir = home.path().join(".local/share/opencode");
        std::fs::create_dir_all(&dir).unwrap();
        for d in [".local", ".local/share", ".local/share/opencode"] {
            std::fs::set_permissions(home.path().join(d), std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        std::fs::write(dir.join("auth.json"), "{}").unwrap();
        std::fs::set_permissions(dir.join("auth.json"), std::fs::Permissions::from_mode(0o600)).unwrap();
        reachable_logins(home.path(), &[".local/share/opencode/auth.json"]).unwrap();
        for d in [".local", ".local/share", ".local/share/opencode"] {
            let mode = std::fs::metadata(home.path().join(d)).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o701, "{d}");
        }
        let login = std::fs::metadata(dir.join("auth.json")).unwrap().permissions().mode() & 0o777;
        assert_eq!(login, 0o600, "the login itself stays private");
    }
}
