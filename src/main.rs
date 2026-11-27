mod cgroup;
mod chat;
mod config;
mod control;
mod profiles;
mod supervisor;

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use tokio::signal::unix::{signal, SignalKind};
use tracing::{info, warn};

use config::Config;
use control::{Reply, Request};
use supervisor::{Selection, Supervisor};

/// Runs one buzz-acp per configured agent and keeps them running.
#[derive(Parser)]
#[command(version)]
struct Cli {
    /// Config file [default: $BUZZ_AGENTS_CONFIG, else ~/.config/buzz-agents/agents.toml]
    #[arg(long, global = true)]
    config: Option<PathBuf>,
    #[command(subcommand)]
    command: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Supervise the agents (what the systemd unit runs).
    Run,
    /// Check the config, secrets and commands without starting anything.
    Check,
    /// Show each agent's state from the running supervisor.
    Status {
        #[arg(long)]
        json: bool,
    },
    /// Restart agents in the running supervisor.
    Restart {
        names: Vec<String>,
        /// Every agent.
        #[arg(long, conflicts_with_all = ["names", "changed"])]
        all: bool,
        /// Agents whose buzz-acp, harness or watched binaries changed since they started.
        #[arg(long, conflicts_with = "names")]
        changed: bool,
    },
    /// Make a new identity key in the secrets folder and print its public key.
    Keygen {
        /// File name in the secrets folder, e.g. `claude.key`.
        name: String,
    },
}

fn config_path(cli: &Cli) -> PathBuf {
    cli.config
        .clone()
        .or_else(|| std::env::var_os("BUZZ_AGENTS_CONFIG").map(PathBuf::from))
        .unwrap_or_else(|| {
            let home = std::env::var("HOME").unwrap_or_default();
            PathBuf::from(home).join(".config/buzz-agents/agents.toml")
        })
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "buzz_agents=info".into()),
        )
        .with_ansi(false)
        .without_time()
        .with_target(false)
        .init();
    let config = Config::load(&config_path(&cli))?;
    match cli.command {
        Cmd::Run => run(config).await,
        Cmd::Check => check(&config),
        Cmd::Keygen { name } => keygen(&config, &name),
        Cmd::Status { json } => {
            let Reply::Status(statuses) =
                control::call(&control::socket_path(&config), &Request::Status).await?
            else {
                anyhow::bail!("unexpected reply");
            };
            if json {
                println!("{}", serde_json::to_string_pretty(&statuses)?);
            } else {
                print!("{}", supervisor::format_table(&statuses));
            }
            Ok(())
        }
        Cmd::Restart {
            names,
            all,
            changed,
        } => {
            let selection = match (all, changed) {
                (true, _) => Selection::All,
                (_, true) => Selection::Changed,
                _ if names.is_empty() => anyhow::bail!("name agents, or pass --all or --changed"),
                _ => Selection::Names(names),
            };
            let request = Request::Restart { selection };
            if let Reply::Restarted(names) =
                control::call(&control::socket_path(&config), &request).await?
            {
                if names.is_empty() {
                    println!("nothing to restart");
                } else {
                    println!("restarting {}", names.join(", "));
                }
            }
            Ok(())
        }
    }
}

async fn run(config: Config) -> Result<()> {
    let _ = rustls::crypto::ring::default_provider().install_default();
    // The status bot trusts what the agents trust (e.g. a local authority).
    for var in ["SSL_CERT_FILE", "SSL_CERT_DIR"] {
        if let Some(value) = config.env.get(var) {
            std::env::set_var(var, value);
        }
    }
    let tree = cgroup::Tree::delegated().context("setting up the agents' cgroups")?;
    match &tree {
        Some(_) => info!("per-agent memory limits on (delegated cgroup)"),
        None => info!("no delegated cgroup: agents run without memory limits"),
    }
    let config = Arc::new(config);
    let listener = control::listen(&control::socket_path(&config))?;
    let bot_keys = match &config.status {
        Some(status) => {
            Some(nostr::Keys::parse(&config.read_secret(&status.key)?).context("status bot key")?)
        }
        None => None,
    };

    let supervisor = Supervisor::start(config.clone(), tree);
    profiles::spawn_all(&config);
    tokio::spawn(control::serve(listener, supervisor.clone()));
    if let (Some(status), Some(keys)) = (&config.status, bot_keys) {
        tokio::spawn(
            chat::Bot {
                relay: config.relay.clone(),
                owner: config.owner.clone(),
                name: status.name.clone(),
                keys,
                supervisor: supervisor.clone(),
            }
            .run(),
        );
    }

    let mut term = signal(SignalKind::terminate())?;
    let mut int = signal(SignalKind::interrupt())?;
    tokio::select! {
        _ = term.recv() => {}
        _ = int.recv() => {}
    }
    info!("stopping agents");
    supervisor.shutdown().await;
    Ok(())
}

fn check(config: &Config) -> Result<()> {
    let mut problems = 0;
    let mut report = |what: String, result: Result<()>| match result {
        Ok(()) => println!("ok    {what}"),
        Err(e) => {
            problems += 1;
            println!("FAIL  {what}: {e:#}");
        }
    };
    if let Some(status) = &config.status {
        report(
            format!("status bot key `{}`", status.key),
            config
                .read_secret(&status.key)
                .and_then(|k| nostr::Keys::parse(&k).map(|_| ()).map_err(Into::into)),
        );
    }
    for agent in &config.agents {
        report(
            match &agent.relay {
                Some(relay) => format!("{}: key `{}` on {relay}", agent.name, agent.key_name()),
                None => format!("{}: key `{}`", agent.name, agent.key_name()),
            },
            config
                .read_secret(&agent.key_name())
                .and_then(|k| nostr::Keys::parse(&k).map(|_| ()).map_err(Into::into)),
        );
        for (var, secret) in &agent.secrets {
            report(
                format!("{}: {var} from `{secret}`", agent.name),
                config.read_secret(secret).map(|_| ()),
            );
        }
        if let Some(warning) = agent.permission_warning() {
            warn!("{warning}");
        }
    }
    if problems > 0 {
        anyhow::bail!("{problems} problem(s)");
    }
    Ok(())
}

fn keygen(config: &Config, name: &str) -> Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;

    use nostr::ToBech32;

    anyhow::ensure!(
        !name.contains('/') && !name.starts_with('.'),
        "`{name}` must be a plain file name"
    );
    std::fs::create_dir_all(&config.secrets)?;
    let path = config.secrets.join(name);
    let keys = nostr::Keys::generate();
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)
        .with_context(|| format!("creating {}", path.display()))?;
    writeln!(file, "{}", keys.secret_key().to_secret_hex())?;
    println!("{}", keys.public_key().to_hex());
    eprintln!(
        "{} written; npub {}",
        path.display(),
        keys.public_key().to_bech32()?
    );
    Ok(())
}
