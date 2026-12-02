mod api;
mod capabilities;
mod communities;
mod config;
mod dashboard;
mod env_vars;
mod folders;
mod install;
mod profiles;
mod run;
mod settings;
mod units;

use std::path::PathBuf;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use tracing::warn;

use config::Config;
use units::Selection;

/// Buzz server agents: one systemd unit per agent, each as its key's Unix
/// user (`buzz-agent@<name>`), and the web app's API.
#[derive(Parser)]
#[command(version)]
struct Cli {
    /// Config file [default: $BUZZ_AGENTS_CONFIG, else /etc/buzz-agents/agents.toml]
    #[arg(long, global = true)]
    config: Option<PathBuf>,
    #[command(subcommand)]
    command: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Run one agent (what its unit runs).
    Run { name: String },
    /// Answer the web app's Server agents requests (what its unit runs).
    Api {
        /// Listen here instead of on the socket systemd passes.
        #[arg(long)]
        socket: Option<PathBuf>,
    },
    /// Check the config, keys, logins and commands without starting anything.
    Check,
    /// Show each agent's state.
    Status {
        #[arg(long)]
        json: bool,
    },
    /// Restart agents.
    Restart {
        names: Vec<String>,
        /// Every agent.
        #[arg(long, conflicts_with_all = ["names", "changed"])]
        all: bool,
        /// Agents whose binaries were replaced since they started.
        #[arg(long, conflicts_with = "names")]
        changed: bool,
    },
    /// Record that what these agents run was replaced (install.sh does this).
    MarkUpdated {
        names: Vec<String>,
        /// Every agent of this harness.
        #[arg(long)]
        harness: Vec<String>,
        /// Every agent.
        #[arg(long)]
        all: bool,
    },
    /// Make a new identity key in the secrets folder and print its public key.
    Keygen {
        /// File name in the secrets folder, e.g. `opus.key`.
        name: String,
    },
    /// Set up users, folders, units and the polkit rule (run with sudo).
    Install {
        /// The user to add to the admin group [default: $SUDO_USER].
        #[arg(long)]
        admin: Option<String>,
    },
    /// Gather the owner's dashboard metrics (what its root timer runs).
    Collect,
    /// Run the download or restore the dashboard asked for (what its root
    /// unit runs).
    AdminJob,
    /// Folders: shared, unversioned directories bound to a channel.
    Folder {
        #[command(subcommand)]
        command: FolderCmd,
    },
    /// The communities in the config and the agents in each (buzz-server's
    /// `community` commands run these, then install).
    Community {
        #[command(subcommand)]
        command: CommunityCmd,
    },
    /// The variables every agent gets (`[env]`); restart them after.
    Env {
        #[command(subcommand)]
        command: EnvCmd,
    },
}

#[derive(Subcommand)]
enum EnvCmd {
    Set { name: String, value: String },
    Unset { name: String },
}

#[derive(Subcommand)]
enum CommunityCmd {
    /// List a community (its relay's wss:// URL).
    Add { relay: String },
    /// Take a community and its agents out; prints those agents' names.
    Remove { relay: String },
    /// Copy agents (by name or shown name) into a community: same key and
    /// shown name, a name of their own. Prints the new names.
    Copy { relay: String, names: Vec<String> },
}

#[derive(Subcommand)]
enum FolderCmd {
    /// List the Folders, channel first. Members make, bind and delete them
    /// in the web app.
    List,
}

fn config_path(cli: &Cli) -> PathBuf {
    cli.config
        .clone()
        .or_else(|| std::env::var_os("BUZZ_AGENTS_CONFIG").map(PathBuf::from))
        .unwrap_or_else(|| units::default_config_path().to_path_buf())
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
    let path = config_path(&cli);
    let config = Config::load(&path)?;
    match cli.command {
        Cmd::Run { name } => {
            trust_config_roots(&config);
            let code = run::run(&config, &name).await?;
            std::process::exit(code);
        }
        Cmd::Api { socket } => api::serve(path, socket).await,
        Cmd::Check => check(&config),
        Cmd::Collect => dashboard::collect::collect(&config).await,
        Cmd::AdminJob => dashboard::jobs::run().await,
        Cmd::Keygen { name } => keygen(&config, &name),
        Cmd::Install { admin } => install::install(&config, &path, admin),
        Cmd::Community { command } => {
            match command {
                CommunityCmd::Add { relay } => {
                    if !communities::add(&path, &relay)? {
                        eprintln!("{relay} is already listed");
                    }
                }
                CommunityCmd::Remove { relay } => {
                    for name in communities::remove(&path, &relay)? {
                        println!("{name}");
                    }
                }
                CommunityCmd::Copy { relay, names } => {
                    for name in communities::copy(&path, &relay, &names)? {
                        println!("{name}");
                    }
                }
            }
            Ok(())
        }
        Cmd::Env { command } => match command {
            EnvCmd::Set { name, value } => env_vars::set(&path, &name, &value),
            EnvCmd::Unset { name } => {
                if !env_vars::unset(&path, &name)? {
                    eprintln!("{name} wasn't set");
                }
                Ok(())
            }
        },
        Cmd::Folder { command } => {
            // Channel names come from the relay, as the agents see it.
            trust_config_roots(&config);
            match command {
                FolderCmd::List => folders::list(&config, &config.folders).await,
            }
        }
        Cmd::Status { json } => {
            let statuses = units::status(&config).await?;
            if json {
                println!("{}", serde_json::to_string_pretty(&statuses)?);
            } else {
                print!("{}", units::format_table(&statuses));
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
            let names = units::restart(&config, &selection).await?;
            if names.is_empty() {
                println!("nothing to restart");
            } else {
                println!("restarted {}", names.join(", "));
            }
            Ok(())
        }
        Cmd::MarkUpdated {
            names,
            harness,
            all,
        } => {
            let mut chosen: Vec<String> = Vec::new();
            for agent in &config.agents {
                if all
                    || names.contains(&agent.name)
                    || harness.iter().any(|h| h == agent.harness.name())
                {
                    chosen.push(agent.name.clone());
                }
            }
            for name in &names {
                config.agent(name)?;
            }
            units::mark_updated(&chosen)
        }
    }
}

/// Profiles trust what the agents trust (e.g. a local
/// authority).
fn trust_config_roots(config: &Config) {
    let _ = rustls::crypto::ring::default_provider().install_default();
    for var in ["SSL_CERT_FILE", "SSL_CERT_DIR"] {
        if let Some(value) = config.env.get(var) {
            std::env::set_var(var, value);
        }
    }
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
    let key_ok = |name: &str| {
        config
            .read_secret(name)
            .and_then(|k| nostr::Keys::parse(&k).map(|_| ()).map_err(Into::into))
    };
    for user in config.users() {
        report(
            format!("user {user}, home {}", config.home_of(&user).display()),
            nix::unistd::User::from_name(&user)
                .map_err(Into::into)
                .and_then(|u| {
                    u.map(|_| ())
                        .context("missing: run `sudo buzz-agents install`")
                })
                .and_then(|()| {
                    std::fs::metadata(config.home_of(&user))
                        .map(|_| ())
                        .context("home not readable")
                }),
        );
    }
    let path = config.env.get("PATH").cloned().unwrap_or_default();
    report(
        format!("buzz-acp at {}", config.buzz_acp.display()),
        run::resolve(&config.buzz_acp.to_string_lossy(), &path)
            .map(|_| ())
            .context("not found"),
    );
    for agent in &config.agents {
        report(
            format!(
                "{}: key `{}` on {}",
                agent.name,
                agent.key_name(),
                agent.relay
            ),
            key_ok(&agent.key_name()),
        );
        let command = config.expand(agent, &agent.command());
        let agent_path = agent
            .env
            .get("PATH")
            .cloned()
            .unwrap_or_else(|| path.clone());
        report(
            format!("{}: harness {command}", agent.name),
            run::resolve(&command, &agent_path)
                .map(|_| ())
                .context("not found"),
        );
        for (var, file) in &agent.secrets {
            report(
                format!("{}: {var} from ~/{file}", agent.name),
                config.read_home_secret(agent, file).map(|_| ()),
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
    let path = config.secrets.join(name);
    let keys = nostr::Keys::generate();
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o640)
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
