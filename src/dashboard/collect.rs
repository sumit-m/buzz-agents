//! `buzz-agents collect`: what the owner's dashboard shows, gathered as root
//! every minute into `STATS`. Cheap metrics each run; the database, disk use
//! and certificates every 10 minutes; updates hourly; the backup snapshots
//! when the repository changes.

use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result};
use nix::unistd::{chown, Group, User};
use serde::{Deserialize, Serialize};
use tokio::process::Command;
use tracing::warn;

use super::backups::{self, Backups, Paths, Snapshot};
use super::db::Database;
use super::packages;
use super::server::{self, now, read_json, write_json, CpuSample};
use super::storage::{self, Storage};
use super::{AgentRow, Community, Stats, CACHE, STATS};
use crate::config::Config;
use crate::folders;
use crate::units::{self, API_USER};

const PROJECT: &str = "buzz-prod";
const TOOL_IMAGE: &str = "buzz-backup:2";
const CPU_WINDOW_SECS: u64 = 300;
const FIGURES_SECS: u64 = 600;
const STORAGE_SECS: u64 = 600;
const UPDATES_SECS: u64 = 3600;
const MODEL_NAMES_SECS: u64 = 86_400;
/// Sooner while a model has no name, as when its harness was signed out.
const UNNAMED_SECS: u64 = 3600;
const SNAPSHOTS_SECS: u64 = 3600;
const CERT_WARN_SECS: u64 = 14 * 86_400;
/// An IP address's certificate lasts 160 hours; Caddy renews it with two
/// days or more left.
const IP_CERT_WARN_SECS: u64 = 36 * 3600;
pub const BACKUPS_OFF: &str = "backups off";
/// What one run may spend on its slow steps. The unit stops a run after 5
/// minutes, and a stopped run publishes nothing and saves no cache, so the
/// same slow step would stop every run after it and every route would
/// answer 503.
const RUN_BUDGET: Duration = Duration::from_secs(4 * 60);
/// The most one slow step may take.
const STEP_LIMIT: Duration = Duration::from_secs(2 * 60);

/// Time limits for a run's slow steps: each gets at most [`STEP_LIMIT`] and
/// together they end within [`RUN_BUDGET`]. A step that runs out keeps what
/// was known, and its time is stamped so it waits its usual interval.
struct Budget(tokio::time::Instant);

impl Budget {
    fn new() -> Self {
        Self(tokio::time::Instant::now() + RUN_BUDGET)
    }

    async fn run<T>(&self, step: &str, work: impl std::future::Future<Output = T>) -> Option<T> {
        let left = self
            .0
            .saturating_duration_since(tokio::time::Instant::now())
            .min(STEP_LIMIT);
        match tokio::time::timeout(left, work).await {
            Ok(done) => Some(done),
            Err(_) => {
                warn!(
                    "{step}: no answer in {} s; keeping what was known",
                    left.as_secs()
                );
                None
            }
        }
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default)]
struct Cache {
    cpu: Vec<CpuSample>,
    figures: BTreeMap<String, (u64, serde_json::Value)>,
    storage: Storage,
    repositories: BTreeMap<String, Vec<(String, u64)>>,
    folder_sizes: BTreeMap<String, u64>,
    certs: BTreeMap<String, u64>,
    certs_at: u64,
    updates: Option<(u32, u32)>,
    updates_at: u64,
    snapshots: Vec<Snapshot>,
    snapshots_seen: u64,
    snapshots_at: u64,
    /// Agents' turns from their usage records, by event id.
    turns: BTreeMap<String, super::usage::Turn>,
    /// Each repository's latest release tag, and when GitHub was asked.
    latest: BTreeMap<String, String>,
    latest_at: u64,
    /// When the harnesses were asked what they call their models.
    model_names_at: u64,
}

/// The admin user's server checkout and its `.env`.
pub(super) struct Setup {
    pub(super) paths: Paths,
    pub(super) database: Database,
}

fn parse_env(text: &str) -> BTreeMap<String, String> {
    text.lines()
        .filter(|line| !line.trim_start().starts_with('#'))
        .filter_map(|line| {
            let (key, value) = line.split_once('=')?;
            Some((
                key.trim().to_string(),
                value
                    .trim()
                    .trim_matches('"')
                    .trim_matches('\'')
                    .to_string(),
            ))
        })
        .collect()
}

pub(super) fn setup() -> Result<Setup> {
    let admin = std::env::var("BUZZ_ADMIN").context("BUZZ_ADMIN (the unit sets it)")?;
    let home = User::from_name(&admin)?
        .with_context(|| format!("no user {admin}"))?
        .dir;
    let env_file = home.join(".config/buzz-server/.env");
    let env = parse_env(
        &std::fs::read_to_string(&env_file)
            .with_context(|| format!("reading {}", env_file.display()))?,
    );
    let backup_dir = env
        .get("BACKUP_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".local/share/buzz-backups"));
    Ok(Setup {
        database: Database {
            container: format!("{PROJECT}-postgres-1"),
            name: env.get("POSTGRES_DB").cloned().unwrap_or("buzz".into()),
            superuser: env.get("POSTGRES_USER").cloned().unwrap_or("buzz".into()),
        },
        paths: Paths {
            admin,
            server: home.join("src/buzz-agents/server"),
            backup_dir,
        },
    })
}

pub async fn collect(config: &Config) -> Result<()> {
    // Ownership, modes and ACLs for every Folder, from the member agents
    // folder-access last applied: what an agent moved in or wrote 640.
    if let Err(e) = crate::folders::normalize(super::folder_access::last().as_ref(), None) {
        tracing::warn!("folders: {e:#}");
    }
    let setup = setup()?;
    let at = now();
    let budget = Budget::new();
    let mut cache: Cache = read_json(&super::path(CACHE)).unwrap_or_default();
    let mut stats = Stats {
        at,
        ..Stats::default()
    };

    // Without an answer from Docker, no CPU sample: a zero one would pull
    // the containers' share down for the whole window.
    let containers = budget.run("containers", server::containers(PROJECT)).await;
    if let Some(containers) = &containers {
        cache.cpu.push(server::cpu_sample(at, containers)?);
    }
    cache
        .cpu
        .retain(|s| at.saturating_sub(s.at) <= CPU_WINDOW_SECS);
    let cores = std::thread::available_parallelism().map_or(1, |n| n.get() as u64);
    stats.server.cpu = server::cpu_split(&cache.cpu, cores);
    stats.server.memory = server::memory(containers.as_deref().unwrap_or_default())?;
    stats.server.uptime_secs = server::uptime();
    stats.server.reboot_required = server::reboot_required();
    if at.saturating_sub(cache.updates_at) >= UPDATES_SECS {
        if let Some(updates) = budget.run("updates", server::updates()).await {
            cache.updates = updates;
        }
        cache.updates_at = at;
    }
    stats.server.updates = cache.updates.map(|u| u.0);
    stats.server.security_updates = cache.updates.map(|u| u.1);

    let hosts = hosts(config);
    let bots = status_bot(config).into_iter().collect::<Vec<_>>();
    let mut errors: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for host in &hosts {
        let fresh = cache
            .figures
            .get(host)
            .is_some_and(|(when, _)| at.saturating_sub(*when) < FIGURES_SECS);
        if !fresh {
            let agents = server_agents(config, host);
            match budget
                .run("figures", setup.database.community(host, &agents, &bots))
                .await
            {
                Some(Ok(figures)) => {
                    cache.figures.insert(host.clone(), (at, figures));
                }
                Some(Err(e)) => errors
                    .entry(host.clone())
                    .or_default()
                    .push(format!("{e:#}")),
                None => errors
                    .entry(host.clone())
                    .or_default()
                    .push("the database did not answer in time".into()),
            }
            match budget
                .run("usage", refresh_turns(config, &setup, host, &mut cache, at))
                .await
            {
                Some(Ok(())) => {}
                Some(Err(e)) => errors
                    .entry(host.clone())
                    .or_default()
                    .push(format!("usage: {e:#}")),
                None => errors
                    .entry(host.clone())
                    .or_default()
                    .push("usage: the database did not answer in time".into()),
            }
        }
    }

    if at.saturating_sub(cache.storage.at) >= STORAGE_SECS {
        let done = budget
            .run(
                "storage",
                refresh_storage(config, &setup, &hosts, &mut cache),
            )
            .await;
        if done.is_none() {
            cache.storage.at = at;
        }
    }
    if at.saturating_sub(cache.certs_at) >= STORAGE_SECS {
        if let Some(certs) = budget.run("certificates", certificates()).await {
            cache.certs = certs;
        }
        cache.certs_at = at;
    }
    stats.storage = cache.storage.clone();
    if let Some((total, used)) = server::df(Path::new("/")).await {
        let buzz: u64 = stats.storage.parts.values().sum();
        stats.server.disk = server::Split {
            total,
            buzz: buzz.min(used),
            other: used.saturating_sub(buzz),
        };
    }

    let asked = super::path(packages::CHECK_LATEST);
    if Path::new(packages::RELEASES).is_dir()
        && (asked.exists() || at.saturating_sub(cache.latest_at) >= packages::LATEST_SECS)
    {
        let _ = std::fs::remove_file(&asked);
        let latest = budget
            .run("releases", packages::latest())
            .await
            .unwrap_or_default();
        if !latest.is_empty() {
            cache.latest = latest;
        }
        cache.latest_at = at;
    }
    stats.packages = packages::read_installed(
        &cache.latest,
        (cache.latest_at > 0).then_some(cache.latest_at),
    );

    let (harnesses, unnamed) = crate::model_names::wanted(config);
    let wait = if unnamed { UNNAMED_SECS } else { MODEL_NAMES_SECS };
    if at.saturating_sub(cache.model_names_at) >= wait {
        for preset in harnesses {
            let asked = async {
                let offer = crate::ask::ask(config, preset, None).await?;
                crate::model_names::keep(config, preset, &offer.models)
            };
            if let Some(Err(e)) = budget.run("model names", asked).await {
                warn!("{}: its models' names stay as they are: {e:#}", preset.title);
            }
        }
        cache.model_names_at = at;
    }

    stats.backups = read_backups(&setup.paths, &mut cache, at, &budget).await;
    super::jobs::settle_dead_job().await;

    let status = units::status(config).await.unwrap_or_default();
    for host in &hosts {
        let figures = cache
            .figures
            .get(host)
            .map(|(_, f)| f.clone())
            .unwrap_or_default();
        let mut community = Community {
            owner: figures["owner"].as_str().map(str::to_lowercase),
            cert_expiry: cache.certs.get(host_name(host)).copied(),
            agents: agent_rows(config, host, &status, &figures, &cache.turns, at),
            folders: folder_rows(config, host, &cache),
            repositories: figures["communityId"]
                .as_str()
                .and_then(|id| cache.repositories.get(id))
                .cloned()
                .unwrap_or_default(),
            figures,
            attention: Vec::new(),
            errors: errors.remove(host).unwrap_or_default(),
        };
        community.attention = attention(&stats, host, &community, at);
        stats.communities.insert(host.clone(), community);
    }

    let cache_path = super::path(CACHE);
    std::fs::create_dir_all(cache_path.parent().context("cache dir")?)?;
    write_json(&cache_path, &cache, 0o600)?;
    stats.at = now();
    publish(&stats)
}

/// Writes `STATS` for the API: root's, readable by its group.
fn publish(stats: &Stats) -> Result<()> {
    let target = super::path(STATS);
    let dir = target.parent().context("stats dir")?;
    let api = Group::from_name(API_USER)?.map(|g| g.gid);
    let root = nix::unistd::geteuid().is_root();
    std::fs::create_dir_all(dir)?;
    if root {
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o750))?;
        chown(dir, None, api)?;
    }
    let tmp = target.with_extension("tmp");
    std::fs::write(&tmp, serde_json::to_vec(stats)?)?;
    std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o640))?;
    if root {
        chown(&tmp, None, api)?;
    }
    std::fs::rename(&tmp, &target).with_context(|| format!("writing {}", target.display()))
}

/// This server's agents in `host`, by public key.
fn server_agents(config: &Config, host: &str) -> Vec<String> {
    config
        .agents
        .iter()
        .filter(|a| folders::community_of(config.relay_for(a)).ok().as_deref() == Some(host))
        .filter_map(|a| config.pubkey_of(a))
        .collect()
}

/// The status bot's public key (health.sh's alerts), when it has one.
fn status_bot(config: &Config) -> Option<String> {
    let secret = config.read_secret("status.key").ok()?;
    let keys = nostr::Keys::parse(&secret).ok()?;
    Some(keys.public_key().to_hex())
}

/// Every community on this server, with agents or not.
fn hosts(config: &Config) -> Vec<String> {
    let mut all = config.hosts();
    all.sort();
    all
}

/// `localhost` for `localhost:8443`: certificates are per name.
fn host_name(host: &str) -> &str {
    host.split(':').next().unwrap_or(host)
}

/// New usage records from this server's agents in `host`, decrypted with
/// each agent's key; turns older than both windows are dropped.
async fn refresh_turns(
    config: &Config,
    setup: &Setup,
    host: &str,
    cache: &mut Cache,
    at: u64,
) -> Result<()> {
    use super::usage;
    let keys: BTreeMap<String, nostr::SecretKey> = config
        .agents
        .iter()
        .filter(|a| folders::community_of(config.relay_for(a)).ok().as_deref() == Some(host))
        .filter_map(|a| {
            let keys = nostr::Keys::parse(&config.read_secret(&a.key_name()).ok()?).ok()?;
            Some((config.pubkey_of(a)?, keys.secret_key().clone()))
        })
        .collect();
    let oldest = at.saturating_sub(2 * usage::WINDOW_SECS);
    cache.turns.retain(|_, t| t.at >= oldest);
    // An hour back from the newest kept, for records that arrive late.
    let since = cache
        .turns
        .values()
        .filter(|t| t.host == host && keys.contains_key(&t.agent))
        .map(|t| t.at.saturating_sub(3600))
        .max()
        .map_or(oldest, |s| s.max(oldest));
    let agents: Vec<String> = keys.keys().cloned().collect();
    for record in setup.database.turn_records(host, &agents, since).await? {
        if cache.turns.contains_key(&record.id) {
            continue;
        }
        let Some(secret) = keys.get(&record.agent) else {
            continue;
        };
        let turn = usage::decrypt(secret, &record.owner, &record.content)
            .and_then(|payload| usage::parse(&record.agent, record.at, &payload));
        // Kept even without counts, so it isn't read again.
        let mut turn = turn.unwrap_or_else(|| usage::Turn {
            agent: record.agent.clone(),
            at: record.at,
            ..Default::default()
        });
        turn.host = host.to_string();
        cache.turns.insert(record.id, turn);
    }
    Ok(())
}

fn agent_rows(
    config: &Config,
    host: &str,
    status: &[units::AgentStatus],
    figures: &serde_json::Value,
    turns: &BTreeMap<String, super::usage::Turn>,
    at: u64,
) -> Vec<AgentRow> {
    let media: BTreeMap<String, [u64; 4]> = figures["agentMedia"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|row| {
            Some((
                row[0].as_str()?.to_string(),
                [row[1].as_u64()?, row[2].as_u64()?, row[3].as_u64()?, row[4].as_u64()?],
            ))
        })
        .collect();
    let turn_counts: BTreeMap<String, (u64, u64, u64)> = figures["agentTurns"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|row| {
            Some((
                row[0].as_str()?.to_string(),
                (row[2].as_u64()?, row[3].as_u64()?, row[4].as_u64()?),
            ))
        })
        .collect();
    config
        .agents
        .iter()
        .filter(|a| folders::community_of(config.relay_for(a)).ok().as_deref() == Some(host))
        .filter(|a| config.attestation_of(a).is_some())
        .map(|agent| {
            let pubkey = config.pubkey_of(agent);
            let unit = status.iter().find(|s| s.name == agent.name);
            let (turns_now, before, failed) = pubkey
                .as_ref()
                .and_then(|p| turn_counts.get(p))
                .copied()
                .unwrap_or_default();
            let (mut usage, mut usage_before) = pubkey
                .as_ref()
                .map(|p| {
                    let here = turns.values().filter(|t| t.host == host);
                    super::usage::windows(here, p, agent.model.as_deref(), at)
                })
                .unwrap_or_default();
            if let Some([images, videos, images_before, videos_before]) =
                pubkey.as_ref().and_then(|p| media.get(p))
            {
                (usage.images, usage.videos) = (*images, *videos);
                (usage_before.images, usage_before.videos) = (*images_before, *videos_before);
            }
            AgentRow {
                name: agent.name.clone(),
                harness: agent.harness.name().to_string(),
                state: unit.map_or("unknown".into(), |s| s.state.clone()),
                since: unit.and_then(|s| s.since),
                restarts: unit.map_or(0, |s| s.restarts),
                memory: unit.and_then(|s| s.memory.current),
                pubkey,
                turns: turns_now,
                turns_before: before,
                failed,
                usage,
                usage_before,
            }
        })
        .collect()
}

fn folder_rows(config: &Config, host: &str, cache: &Cache) -> Vec<(String, String, u64)> {
    let registry = folders::Registry::load(&config.folders).unwrap_or_default();
    let mut rows: Vec<(String, String, u64)> = registry
        .folders
        .iter()
        .filter(|f| f.community == host)
        .map(|f| {
            let key = format!("{}/{}", f.community, f.name);
            (
                f.name.clone(),
                f.channel.clone(),
                cache.folder_sizes.get(&key).copied().unwrap_or(0),
            )
        })
        .collect();
    rows.sort_by_key(|r| std::cmp::Reverse(r.2));
    rows
}

fn cert_warn_secs(host: &str) -> u64 {
    if host_name(host).parse::<std::net::Ipv4Addr>().is_ok() {
        IP_CERT_WARN_SECS
    } else {
        CERT_WARN_SECS
    }
}

fn attention(stats: &Stats, host: &str, community: &Community, at: u64) -> Vec<String> {
    let mut reasons = Vec::new();
    if !stats.backups.enabled {
        reasons.push(BACKUPS_OFF.to_string());
    } else if stats.backups.last_run.result == "failed" {
        reasons.push("the last backup failed".to_string());
    }
    for agent in &community.agents {
        if agent.state != "running" {
            reasons.push(format!("{} {}", agent.name, agent.state));
        }
    }
    if stats.server.reboot_required {
        reasons.push("a reboot is needed".to_string());
    }
    if let Some(expiry) = community.cert_expiry {
        if expiry.saturating_sub(at) < cert_warn_secs(host) {
            reasons.push("the certificate expires soon".to_string());
        }
    }
    reasons
}

async fn read_backups(paths: &Paths, cache: &mut Cache, at: u64, budget: &Budget) -> Backups {
    let repo = paths.repo();
    if !repo.join("config").exists() {
        cache.snapshots.clear();
    }
    let changed = backups::snapshots_changed(&repo);
    if repo.join("config").exists()
        && (changed != cache.snapshots_seen
            || at.saturating_sub(cache.snapshots_at) >= SNAPSHOTS_SECS)
    {
        match budget.run("snapshots", backups::snapshots(paths)).await {
            Some(Ok(found)) => {
                cache.snapshots = found;
                cache.snapshots_seen = changed;
                cache.snapshots_at = at;
            }
            Some(Err(e)) => warn!("snapshots: {e:#}"),
            None => {
                cache.snapshots_seen = changed;
                cache.snapshots_at = at;
            }
        }
    }
    let service = backups::show(
        backups::SERVICE,
        "ActiveState,Result,ExecMainStartTimestamp,ExecMainExitTimestamp",
    )
    .await;
    let off_since = backups::off_since();
    Backups {
        enabled: off_since.is_none(),
        off_since,
        last_run: backups::last_run(&service),
        next_run: backups::next_run().await,
        restored: backups::restored(&paths.backup_dir),
        volume: server::df(&paths.backup_dir).await,
        snapshots: cache.snapshots.clone(),
        read_at: cache.snapshots_at,
    }
}

/// Measure disk use by part. Nothing in `cache` changes until every
/// measurement is in, so a run that stops partway keeps the last figures.
async fn refresh_storage(config: &Config, setup: &Setup, hosts: &[String], cache: &mut Cache) {
    let mut parts = BTreeMap::new();
    let database = cache
        .figures
        .values()
        .find_map(|(_, f)| f["databaseBytes"].as_u64())
        .unwrap_or(0);
    parts.insert("database".to_string(), database);

    // MinIO: media, with the git packs under repos/<community>/<owner>/<repo>.
    let minio = format!("{PROJECT}_buzz-minio-data");
    let listing = docker_du(
        &minio,
        "du -sb /v/buzz-media /v/buzz-media/_meta /v/buzz-media/repos 2>/dev/null; \
         du -sb /v/buzz-media/repos/*/*/* 2>/dev/null",
    )
    .await;
    let size_of = |path: &str| {
        listing
            .iter()
            .find(|(p, _)| p == path)
            .map_or(0, |(_, b)| *b)
    };
    let bucket = size_of("/v/buzz-media");
    let repos = size_of("/v/buzz-media/repos");
    parts.insert(
        "media".to_string(),
        bucket.saturating_sub(repos + size_of("/v/buzz-media/_meta")),
    );
    let git_volume = storage::volume_size(&format!("{PROJECT}_buzz-git-data"), TOOL_IMAGE).await;
    parts.insert("git".to_string(), repos + git_volume);

    let mut repositories: BTreeMap<String, Vec<(String, u64)>> = BTreeMap::new();
    for (path, bytes) in &listing {
        let mut segments = path.trim_start_matches("/v/buzz-media/repos/").split('/');
        if !path.starts_with("/v/buzz-media/repos/") {
            continue;
        }
        if let (Some(community), Some(_owner), Some(repo)) =
            (segments.next(), segments.next(), segments.next())
        {
            repositories
                .entry(community.to_string())
                .or_default()
                .push((repo.to_string(), *bytes));
        }
    }
    for list in repositories.values_mut() {
        list.sort_by_key(|r| std::cmp::Reverse(r.1));
    }

    let root = folders::root();
    parts.insert("folders".to_string(), storage::du(&root).await);
    let mut folder_sizes = BTreeMap::new();
    let registry = folders::Registry::load(&config.folders).unwrap_or_default();
    for folder in registry
        .folders
        .iter()
        .filter(|f| hosts.contains(&f.community))
    {
        let dir = root.join(&folder.community).join(&folder.name);
        folder_sizes.insert(
            format!("{}/{}", folder.community, folder.name),
            storage::du(&dir).await,
        );
    }
    parts.insert("workspaces".to_string(), storage::du(&config.homes).await);
    // Backups on the main disk count against it; on their own volume they
    // show in the backup section.
    let same_disk = same_device(&setup.paths.backup_dir, Path::new("/"));
    parts.insert(
        "backups".to_string(),
        if same_disk {
            storage::du(&setup.paths.backup_dir).await
        } else {
            0
        },
    );

    let at = now();
    let disk = server::df(Path::new("/")).await.unwrap_or_default();
    cache.repositories = repositories;
    cache.folder_sizes = folder_sizes;
    let mut history = std::mem::take(&mut cache.storage.history);
    storage::remember(&mut history, at, disk.1);
    cache.storage = Storage {
        days_left: storage::days_left(&history, disk.0.saturating_sub(disk.1)),
        parts,
        disk,
        history,
        at,
    };
}

/// Whether two paths are on one filesystem. Device ids, not `df` figures,
/// which any write between two readings changes.
fn same_device(a: &Path, b: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    match (std::fs::metadata(a), std::fs::metadata(b)) {
        (Ok(a), Ok(b)) => a.dev() == b.dev(),
        _ => false,
    }
}

/// `du -sb` lines run in a container on a volume: (path, bytes).
async fn docker_du(volume: &str, script: &str) -> Vec<(String, u64)> {
    let Ok(output) = Command::new("docker")
        .args(["run", "--rm", "-v"])
        .arg(format!("{volume}:/v:ro"))
        .args([TOOL_IMAGE, "sh", "-c", script])
        .output()
        .await
    else {
        return Vec::new();
    };
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| {
            let (bytes, path) = line.split_once('\t')?;
            Some((path.to_string(), bytes.parse().ok()?))
        })
        .collect()
}

/// Caddy's certificates, read from its volume: name → expiry.
async fn certificates() -> BTreeMap<String, u64> {
    let volume = format!("{PROJECT}_buzz-caddy-data");
    let Ok(output) = Command::new("docker")
        .args(["run", "--rm", "-v"])
        .arg(format!("{volume}:/v:ro"))
        .args([
            TOOL_IMAGE,
            "sh",
            "-c",
            // Caddy's own authority (tls internal) renews by itself.
            "find /v/caddy/certificates -name '*.crt' ! -path '*/certificates/local/*' | while read -r f; do echo \"== $f\"; cat \"$f\"; done",
        ])
        .output()
        .await
    else {
        return BTreeMap::new();
    };
    let text = String::from_utf8_lossy(&output.stdout).into_owned();
    let mut found = BTreeMap::new();
    for block in text.split("== ").filter(|b| !b.trim().is_empty()) {
        let Some((path, pem)) = block.split_once('\n') else {
            continue;
        };
        let Some(name) = Path::new(path.trim())
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
        else {
            continue;
        };
        if let Some(expiry) = server::certificate_expiry(pem).await {
            found.insert(name, expiry);
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn env_files_read_as_settings() {
        let env = parse_env("# comment\nBACKUP_DIR=/mnt/backup/buzz\nPOSTGRES_USER=\"buzz\"\n");
        assert_eq!(env["BACKUP_DIR"], "/mnt/backup/buzz");
        assert_eq!(env["POSTGRES_USER"], "buzz");
    }

    #[test]
    fn a_fresh_certificate_for_an_ip_address_is_no_warning() {
        let warned = |host: &str, hours: u64| {
            let community = Community {
                cert_expiry: Some(hours * 3600),
                ..Default::default()
            };
            attention(&Stats::default(), host, &community, 0)
                .iter()
                .any(|reason| reason.contains("certificate"))
        };
        assert!(!warned("203.0.113.5:8443", 160));
        assert!(warned("203.0.113.5:8443", 24));
        assert!(warned("buzz.example.org", 160));
    }

    /// Once the run's budget is spent, a step that hangs gives up at once,
    /// so the run still publishes before the unit stops it.
    #[tokio::test]
    async fn a_spent_budget_skips_a_hanging_step() {
        let spent = Budget(tokio::time::Instant::now());
        assert_eq!(
            spent.run("hangs", std::future::pending::<u32>()).await,
            None
        );
        assert_eq!(Budget::new().run("quick", async { 7 }).await, Some(7));
    }
}
