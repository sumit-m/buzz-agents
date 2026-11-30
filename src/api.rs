//! `buzz-agents api`: what the web app's Server agents plugin asks of the
//! server (`plugins/server-agents` in buzz-web). Its unit runs it as its own
//! user with no Nostr key; systemd hands it the socket that Caddy routes
//! `/server-agents/` to. Every request is signed by the owner (NIP-98), and
//! its Host names the community.
//!
//!   GET  /server-agents/agents                    the community's agents
//!   POST /server-agents/agents/<pubkey>/activate  `{"auth": [...]}`: keeps the
//!        owner's attestation of the agent's key and restarts its agents
//!   POST /server-agents/agents/<pubkey>/profile   `{"name", "picture"}`:
//!        refused unless unchanged (names live in agents.toml)
//!   POST /server-agents/agents/<pubkey>/remove    stops the community's agent
//!        and keeps it off (`<agent>.removed`) until it is added again
//!   GET  /server-agents/agents/<pubkey>/runtime   its unit's state and how it
//!        is set up
//!   POST /server-agents/agents/<pubkey>/restart   restarts it
//!   POST /server-agents/agents/<pubkey>/stop      stops it until started
//!        (or the server restarts)
//!   POST /server-agents/agents/<pubkey>/start     starts it
//!   GET  /server-agents/agents/<pubkey>/instructions  `{"instructions"}`
//!   POST /server-agents/agents/<pubkey>/instructions  `{"instructions"}`:
//!        keeps them and restarts it if it runs, so its sessions carry them
//!   GET  /server-agents/agents/<pubkey>/settings  what the owner set
//!        (`settings::Settings`; absent fields keep agents.toml's)
//!   POST /server-agents/agents/<pubkey>/settings  the same: kept for every
//!        agent with the key, restarting those that run
//!   GET  /server-agents/agents/<pubkey>/log?lines=N  the tail of its journal
//!
//! It also answers the owner's dashboard, `/server-admin/`
//! (`crate::dashboard::api`). The owner is the community's in the relay
//! database, as the dashboard's collector last read it.

use std::convert::Infallible;
use std::os::fd::FromRawFd;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result};
use http_body_util::combinators::BoxBody;
use http_body_util::{BodyExt, Full, Limited};
use hyper::body::{Bytes, Incoming};
use hyper::header::{
    HeaderValue, ACCESS_CONTROL_ALLOW_HEADERS, ACCESS_CONTROL_ALLOW_METHODS,
    ACCESS_CONTROL_ALLOW_ORIGIN, ACCESS_CONTROL_MAX_AGE, AUTHORIZATION, CONTENT_TYPE, HOST, ORIGIN,
    VARY,
};
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use nostr::nips::nip98::{verify_auth_header, HttpMethod};
use nostr::{Timestamp, Url};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::net::UnixListener;
use tracing::{info, warn};

use crate::capabilities;
use crate::config::{Agent, Config};
use crate::dashboard::api::{self as admin, Answer};
use crate::settings::{self, Settings};
use crate::units::{self, Selection};

const PREFIX: &str = "/server-agents/agents";
const MAX_BODY: usize = 64 * 1024;

pub async fn serve(config_path: PathBuf, socket: Option<PathBuf>) -> Result<()> {
    let listener = listener(socket)?;
    let config_path = Arc::new(config_path);
    info!("api listening");
    loop {
        let (stream, _) = listener.accept().await?;
        let config_path = config_path.clone();
        tokio::spawn(async move {
            let service = hyper::service::service_fn(move |request| {
                let config_path = config_path.clone();
                async move { Ok::<_, Infallible>(handle(&config_path, request).await) }
            });
            if let Err(e) = hyper::server::conn::http1::Builder::new()
                .serve_connection(TokioIo::new(stream), service)
                .await
            {
                warn!("connection: {e}");
            }
        });
    }
}

fn listener(socket: Option<PathBuf>) -> Result<UnixListener> {
    if let Some(path) = socket {
        let _ = std::fs::remove_file(&path);
        return UnixListener::bind(&path).with_context(|| format!("binding {}", path.display()));
    }
    anyhow::ensure!(
        std::env::var("LISTEN_FDS").as_deref() == Ok("1"),
        "no socket from systemd (LISTEN_FDS); pass --socket"
    );
    // SAFETY: systemd passes exactly one listening socket as fd 3.
    let listener = unsafe { std::os::unix::net::UnixListener::from_raw_fd(3) };
    listener.set_nonblocking(true)?;
    Ok(UnixListener::from_std(listener)?)
}

struct Refusal(StatusCode, String);

impl Refusal {
    fn new(status: StatusCode, message: impl Into<String>) -> Self {
        Self(status, message.into())
    }
}

impl From<anyhow::Error> for Refusal {
    fn from(e: anyhow::Error) -> Self {
        warn!("{e:#}");
        Self(StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}"))
    }
}

type Reply = Response<BoxBody<Bytes, std::io::Error>>;

fn boxed(response: Response<Full<Bytes>>) -> Reply {
    response.map(|body| body.map_err(|never| match never {}).boxed())
}

fn answer(answer: Answer) -> Reply {
    match answer {
        Answer::Json(status, value) => boxed(reply(status, &value)),
        Answer::Done => boxed(done()),
        Answer::Archive { name, body } => {
            let mut response = Response::new(body.boxed());
            let headers = response.headers_mut();
            headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/x-tar"));
            if let Ok(value) = HeaderValue::from_str(&format!("attachment; filename=\"{name}\"")) {
                headers.insert(hyper::header::CONTENT_DISPOSITION, value);
            }
            headers.insert(hyper::header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
            response
        }
    }
}

async fn handle(config_path: &Path, request: Request<Incoming>) -> Reply {
    // A page switches community in place, so a page of one community on
    // this server calls another's API: those origins get CORS.
    let origin = request
        .headers()
        .get(ORIGIN)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string)
        .filter(|origin| {
            Config::load(config_path)
                .is_ok_and(|config| community_origins(&config).contains(origin))
        });
    let path = request.uri().path().to_string();
    let mut response = if request.method() == Method::GET
        && path.starts_with(&format!("{}download/", admin::PREFIX))
    {
        // A link a signed request made; the browser fetches it itself.
        match admin::download(&path).await {
            Ok(found) => answer(found),
            Err(admin::Refused(status, message)) => boxed(reply(status, &json!({ "error": message }))),
        }
    } else if request.method() == Method::OPTIONS {
        let mut response = done();
        let headers = response.headers_mut();
        headers.insert(
            ACCESS_CONTROL_ALLOW_METHODS,
            HeaderValue::from_static("GET, POST"),
        );
        headers.insert(
            ACCESS_CONTROL_ALLOW_HEADERS,
            HeaderValue::from_static("authorization, content-type"),
        );
        headers.insert(ACCESS_CONTROL_MAX_AGE, HeaderValue::from_static("600"));
        boxed(response)
    } else {
        match respond(config_path, request).await {
            Ok(response) => response,
            Err(Refusal(status, message)) => boxed(reply(status, &json!({ "error": message }))),
        }
    };
    let headers = response.headers_mut();
    headers.insert(VARY, HeaderValue::from_static("origin"));
    if let Some(origin) = origin.and_then(|o| HeaderValue::from_str(&o).ok()) {
        headers.insert(ACCESS_CONTROL_ALLOW_ORIGIN, origin);
    }
    response
}

/// `https://<host>` of every relay the config names.
fn community_origins(config: &Config) -> Vec<String> {
    std::iter::once(config.relay.as_str())
        .chain(config.agents.iter().map(|agent| config.relay_for(agent)))
        .map(|relay| format!("https://{}", relay_host(relay)))
        .collect()
}

fn reply(status: StatusCode, value: &impl Serialize) -> Response<Full<Bytes>> {
    let mut response = Response::new(Full::new(Bytes::from(
        serde_json::to_vec(value).unwrap_or_default(),
    )));
    *response.status_mut() = status;
    response
        .headers_mut()
        .insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    response
}

fn done() -> Response<Full<Bytes>> {
    let mut response = Response::new(Full::new(Bytes::new()));
    *response.status_mut() = StatusCode::NO_CONTENT;
    response
}

async fn respond(config_path: &Path, request: Request<Incoming>) -> Result<Reply, Refusal> {
    let host = request
        .headers()
        .get(HOST)
        .and_then(|v| v.to_str().ok())
        .map(str::to_ascii_lowercase)
        .ok_or_else(|| Refusal::new(StatusCode::BAD_REQUEST, "no Host"))?;
    let method = request.method().clone();
    let target = request
        .uri()
        .path_and_query()
        .map(|p| p.as_str().to_string())
        .unwrap_or_default();
    let authorization = request
        .headers()
        .get(AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_string();
    let body = Limited::new(request.into_body(), MAX_BODY)
        .collect()
        .await
        .map_err(|_| Refusal::new(StatusCode::PAYLOAD_TOO_LARGE, "request too large"))?
        .to_bytes();

    let config = Config::load(config_path)?;
    let owner = admin::owner_of(&config, &host);
    signed_by_owner(&owner, &host, &method, &target, &authorization, &body)?;

    let path = target.split('?').next().unwrap_or_default();
    if path.starts_with(admin::PREFIX) {
        return admin::respond(&host, &owner, &method, path, &body)
            .await
            .map(answer)
            .map_err(|admin::Refused(status, message)| Refusal(status, message));
    }
    agents(&config, &host, &method, &target, path, &body)
        .await
        .map(boxed)
}

async fn agents(
    config: &Config,
    host: &str,
    method: &Method,
    target: &str,
    path: &str,
    body: &[u8],
) -> Result<Response<Full<Bytes>>, Refusal> {
    let host = host.to_string();
    let method = method.clone();
    let target = target.to_string();
    let rest = path
        .strip_prefix(PREFIX)
        .ok_or_else(|| Refusal::new(StatusCode::NOT_FOUND, "no such route"))?;
    let here: Vec<&Agent> = config
        .agents
        .iter()
        .filter(|agent| relay_host(config.relay_for(agent)) == host)
        .collect();
    let segments: Vec<&str> = rest.trim_start_matches('/').split('/').collect();
    match (&method, segments.as_slice()) {
        (&Method::GET, [""]) => Ok(reply(StatusCode::OK, &listing(config, &here))),
        (&Method::POST, [pubkey, "activate"]) => {
            let agents = with_pubkey(config, &here, pubkey)?;
            activate(config, agents[0], pubkey, body).await
        }
        (&Method::POST, [pubkey, "profile"]) => {
            let agents = with_pubkey(config, &here, pubkey)?;
            profile(agents[0], body)
        }
        (&Method::POST, [pubkey, "remove"]) => {
            let agents = with_pubkey(config, &here, pubkey)?;
            take_out(config, agents[0]).await
        }
        (&Method::GET, [pubkey, "runtime"]) => {
            let agents = with_pubkey(config, &here, pubkey)?;
            runtime(config, agents[0]).await
        }
        (&Method::POST, [pubkey, verb @ ("restart" | "start" | "stop")]) => {
            let agents = with_pubkey(config, &here, pubkey)?;
            control(config, agents[0], verb).await
        }
        (&Method::GET, [pubkey, "instructions"]) => {
            let agents = with_pubkey(config, &here, pubkey)?;
            instructions(config, agents[0])
        }
        (&Method::POST, [pubkey, "instructions"]) => {
            let agents = with_pubkey(config, &here, pubkey)?;
            set_instructions(config, agents[0], body).await
        }
        (&Method::GET, [pubkey, "settings"]) => {
            let agents = with_pubkey(config, &here, pubkey)?;
            Ok(reply(StatusCode::OK, &Settings::of(config, agents[0])?))
        }
        (&Method::POST, [pubkey, "settings"]) => {
            let agents = with_pubkey(config, &here, pubkey)?;
            set_settings(config, &agents, body).await
        }
        (&Method::GET, [pubkey, "log"]) => {
            let agents = with_pubkey(config, &here, pubkey)?;
            log(agents[0], &target).await
        }
        _ => Err(Refusal::new(StatusCode::NOT_FOUND, "no such route")),
    }
}

/// The owner signed this exact request (NIP-98) in the last minute.
fn signed_by_owner(
    owner: &str,
    host: &str,
    method: &Method,
    target: &str,
    authorization: &str,
    body: &[u8],
) -> Result<(), Refusal> {
    let unauthorized = |why: String| Refusal::new(StatusCode::UNAUTHORIZED, why);
    let url = Url::parse(&format!("https://{host}{target}"))
        .map_err(|_| Refusal::new(StatusCode::BAD_REQUEST, "bad URL"))?;
    let http_method = match *method {
        Method::GET => HttpMethod::GET,
        Method::POST => HttpMethod::POST,
        _ => return Err(Refusal::new(StatusCode::METHOD_NOT_ALLOWED, "GET or POST")),
    };
    let body = (*method == Method::POST).then_some(body);
    let signer = verify_auth_header(authorization, &url, http_method, Timestamp::now(), body)
        .map_err(|e| unauthorized(format!("signature: {e}")))?;
    if signer.to_hex() != owner {
        return Err(Refusal::new(
            StatusCode::FORBIDDEN,
            "Only the community's owner may do this",
        ));
    }
    Ok(())
}

/// `localhost:8443` for `wss://localhost:8443/`.
fn relay_host(relay: &str) -> String {
    let rest = relay.split_once("://").map_or(relay, |(_, rest)| rest);
    rest.split('/')
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase()
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Listed {
    pubkey: String,
    name: String,
    harness: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    model: Option<String>,
    about: Option<String>,
    attested: bool,
}

fn listing(config: &Config, here: &[&Agent]) -> Vec<Listed> {
    here.iter()
        .filter_map(|agent| {
            let Some(pubkey) = config.pubkey_of(agent) else {
                warn!(
                    "{}: no {}.pub; run `sudo buzz-agents install`",
                    agent.name,
                    agent.key_stem()
                );
                return None;
            };
            Some(Listed {
                pubkey,
                name: agent.shown_name().to_string(),
                harness: agent.harness.name(),
                model: agent.model.clone(),
                about: agent.about.clone(),
                attested: config.attestation_of(agent).is_some(),
            })
        })
        .collect()
}

/// This community's agents with `pubkey`; at most one, as one key is one
/// agent per relay.
fn with_pubkey<'a>(
    config: &Config,
    here: &[&'a Agent],
    pubkey: &str,
) -> Result<Vec<&'a Agent>, Refusal> {
    let pubkey = pubkey.to_ascii_lowercase();
    let found: Vec<&Agent> = here
        .iter()
        .copied()
        .filter(|agent| config.pubkey_of(agent).as_deref() == Some(pubkey.as_str()))
        .collect();
    if found.is_empty() {
        return Err(Refusal::new(
            StatusCode::NOT_FOUND,
            "no server agent with that key in this community",
        ));
    }
    Ok(found)
}

#[derive(Deserialize)]
struct Activation {
    auth: Vec<String>,
}

async fn activate(
    config: &Config,
    agent: &Agent,
    pubkey: &str,
    body: &[u8],
) -> Result<Response<Full<Bytes>>, Refusal> {
    let activation: Activation = serde_json::from_slice(body)
        .map_err(|e| Refusal::new(StatusCode::BAD_REQUEST, format!("body: {e}")))?;
    let tag = serde_json::to_string(&activation.auth).map_err(anyhow::Error::from)?;
    config
        .check_attestation(&pubkey.to_ascii_lowercase(), &tag)
        .map_err(|e| Refusal::new(StatusCode::BAD_REQUEST, format!("{e:#}")))?;
    let path = config.auth.join(format!("{}.tag", agent.key_stem()));
    // Signatures differ each time; a valid one of the owner's is kept.
    let unchanged = config.attestation_of(agent).is_some();
    if !unchanged {
        write_public(&path, &tag)?;
        info!("{}: owner attestation kept", agent.key_stem());
    }
    let removed = config.removed_marker(agent);
    let returning = removed.exists();
    if returning {
        std::fs::remove_file(&removed)
            .with_context(|| format!("removing {}", removed.display()))?;
        info!("{}: added again", agent.name);
    }
    // Every agent of this key, in any community, carries it from its next
    // start; one already carrying it needs no restart.
    let names: Vec<String> = config
        .agents
        .iter()
        .filter(|a| a.key_stem() == agent.key_stem())
        .map(|a| a.name.clone())
        .collect();
    if !unchanged || returning {
        units::restart(config, &Selection::Names(names)).await?;
    }
    Ok(done())
}

/// Deleted in the web app: the community archived it there, so it stops and
/// stays off (`run` refuses while the marker is kept) until it is added
/// again. Its key, home and config stay for the admin.
async fn take_out(config: &Config, agent: &Agent) -> Result<Response<Full<Bytes>>, Refusal> {
    write_public(&config.removed_marker(agent), "removed in the web app")?;
    units::stop(&agent.name).await?;
    info!("{}: removed in the web app", agent.name);
    Ok(done())
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Runtime {
    status: units::AgentStatus,
    /// Deleted in the web app and kept off until added again.
    removed: bool,
    harness: &'static str,
    command: String,
    acp: String,
    model: Option<String>,
    permission_mode: Option<String>,
    memory_max: Option<String>,
    /// The owner's settings over agents.toml.
    #[serde(flatten)]
    settings: settings::Effective,
    /// The levels the harness offers for its model, as it last reported
    /// them; empty when it offers none or hasn't reported yet.
    effort_levels: Vec<serde_json::Value>,
}

/// `env` as the agent's `run` sets it: the agent's own over the config's.
fn env_of<'a>(config: &'a Config, agent: &'a Agent, name: &str) -> Option<&'a str> {
    agent
        .env
        .get(name)
        .or_else(|| config.env.get(name))
        .map(String::as_str)
}

async fn runtime(config: &Config, agent: &Agent) -> Result<Response<Full<Bytes>>, Refusal> {
    let status = units::status(config)
        .await?
        .into_iter()
        .find(|status| status.name == agent.name)
        .ok_or_else(|| anyhow::anyhow!("{}: no unit status", agent.name))?;
    let saved = Settings::of(config, agent)?;
    Ok(reply(
        StatusCode::OK,
        &Runtime {
            status,
            removed: config.removed_marker(agent).exists(),
            harness: agent.harness.name(),
            command: agent.command(),
            acp: config.buzz_acp.display().to_string(),
            model: agent.model.clone(),
            permission_mode: agent.permission_mode().map(str::to_string),
            memory_max: agent.memory_max.clone(),
            settings: settings::effective(config, agent, &saved),
            effort_levels: reported(agent)
                .await
                .map(|found| found.effort_levels)
                .unwrap_or_default(),
        },
    ))
}

/// The harness's last capabilities report in the agent's journal.
async fn reported(agent: &Agent) -> Option<capabilities::Capabilities> {
    let output = tokio::process::Command::new("journalctl")
        .args([
            "--no-pager",
            "--quiet",
            "--output=cat",
            "--lines=1",
            "--unit",
        ])
        .arg(units::unit_name(&agent.name))
        .arg(format!("--grep=^{}", capabilities::PREFIX))
        .output()
        .await
        .ok()?;
    capabilities::latest(&String::from_utf8_lossy(&output.stdout))
}

/// Keeps the owner's settings for every agent with the key, then restarts
/// the running ones so buzz-acp starts with them.
async fn set_settings(
    config: &Config,
    agents: &[&Agent],
    body: &[u8],
) -> Result<Response<Full<Bytes>>, Refusal> {
    let wanted: Settings = serde_json::from_slice(body)
        .map_err(|e| Refusal::new(StatusCode::BAD_REQUEST, format!("body: {e}")))?;
    wanted
        .validate()
        .map_err(|e| Refusal::new(StatusCode::BAD_REQUEST, format!("{e:#}")))?;
    let text = serde_json::to_string_pretty(&wanted).context("writing settings")?;
    for agent in agents {
        write_public(&config.settings_of(agent), &text)?;
        info!("{}: settings set from the web app", agent.name);
    }
    for agent in agents {
        units::try_restart(&agent.name).await?;
    }
    Ok(done())
}

/// The profile's Start, Stop and Restart agent.
async fn control(
    config: &Config,
    agent: &Agent,
    verb: &str,
) -> Result<Response<Full<Bytes>>, Refusal> {
    if verb != "stop" && config.removed_marker(agent).exists() {
        return Err(Refusal::new(
            StatusCode::CONFLICT,
            "This agent was deleted in the web app; add it again first",
        ));
    }
    match verb {
        "stop" => units::stop(&agent.name).await?,
        "start" => units::start(&agent.name).await?,
        _ => {
            units::restart(config, &Selection::Names(vec![agent.name.clone()])).await?;
        }
    }
    info!("{}: {verb} from the web app", agent.name);
    Ok(done())
}

#[derive(Serialize, Deserialize)]
struct Instructions {
    instructions: String,
}

/// The owner's instructions from the web app; before any, what `env` gives
/// buzz-acp (`BUZZ_ACP_SYSTEM_PROMPT`), which they replace.
fn instructions(config: &Config, agent: &Agent) -> Result<Response<Full<Bytes>>, Refusal> {
    let text = match std::fs::read_to_string(config.instructions_of(agent)) {
        Ok(text) => text.trim_end().to_string(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            env_of(config, agent, "BUZZ_ACP_SYSTEM_PROMPT")
                .unwrap_or_default()
                .to_string()
        }
        Err(e) => {
            return Err(anyhow::Error::from(e)
                .context("reading instructions")
                .into())
        }
    };
    Ok(reply(StatusCode::OK, &Instructions { instructions: text }))
}

async fn set_instructions(
    config: &Config,
    agent: &Agent,
    body: &[u8],
) -> Result<Response<Full<Bytes>>, Refusal> {
    let Instructions { instructions } = serde_json::from_slice(body)
        .map_err(|e| Refusal::new(StatusCode::BAD_REQUEST, format!("body: {e}")))?;
    write_public(&config.instructions_of(agent), instructions.trim_end())?;
    info!("{}: instructions set from the web app", agent.name);
    units::try_restart(&agent.name).await?;
    Ok(done())
}

const LOG_LINES: usize = 200;
const MAX_LOG_LINES: usize = 1000;

#[derive(Serialize)]
struct LogLine {
    /// Unix milliseconds.
    at: u64,
    /// syslog priority: 3 error, 4 warning, 6 info.
    priority: u8,
    text: String,
}

fn lines_asked(target: &str) -> usize {
    target
        .split_once('?')
        .into_iter()
        .flat_map(|(_, query)| query.split('&'))
        .find_map(|pair| pair.strip_prefix("lines="))
        .and_then(|n| n.parse().ok())
        .unwrap_or(LOG_LINES)
        .clamp(1, MAX_LOG_LINES)
}

/// One `journalctl -o json` entry; MESSAGE is an array of bytes when it isn't
/// UTF-8.
fn log_line(entry: &str) -> Option<LogLine> {
    let value: serde_json::Value = serde_json::from_str(entry).ok()?;
    let text = match value.get("MESSAGE")? {
        serde_json::Value::String(text) => text.clone(),
        serde_json::Value::Array(bytes) => String::from_utf8_lossy(
            &bytes
                .iter()
                .filter_map(|b| b.as_u64().map(|b| b as u8))
                .collect::<Vec<u8>>(),
        )
        .into_owned(),
        _ => return None,
    };
    let field = |name: &str| value.get(name)?.as_str()?.parse::<u64>().ok();
    Some(LogLine {
        at: field("__REALTIME_TIMESTAMP")? / 1000,
        priority: field("PRIORITY").unwrap_or(6) as u8,
        text,
    })
}

async fn log(agent: &Agent, target: &str) -> Result<Response<Full<Bytes>>, Refusal> {
    let output = tokio::process::Command::new("journalctl")
        .args(["--no-pager", "--quiet", "--output=json", "--unit"])
        .arg(units::unit_name(&agent.name))
        .arg(format!("--lines={}", lines_asked(target)))
        .output()
        .await
        .context("running journalctl")?;
    if !output.status.success() {
        return Err(anyhow::anyhow!(
            "journalctl: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )
        .into());
    }
    let lines: Vec<LogLine> = String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(log_line)
        .collect();
    Ok(reply(StatusCode::OK, &json!({ "lines": lines })))
}

fn write_public(path: &Path, text: &str) -> Result<()> {
    let tmp = path.with_extension("new");
    std::fs::write(&tmp, format!("{text}\n"))
        .with_context(|| format!("writing {}", tmp.display()))?;
    std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o644))?;
    std::fs::rename(&tmp, path).with_context(|| format!("writing {}", path.display()))
}

#[derive(Deserialize)]
struct Profile {
    name: String,
    picture: Option<String>,
}

fn profile(agent: &Agent, body: &[u8]) -> Result<Response<Full<Bytes>>, Refusal> {
    let profile: Profile = serde_json::from_slice(body)
        .map_err(|e| Refusal::new(StatusCode::BAD_REQUEST, format!("body: {e}")))?;
    if profile.name.trim() != agent.shown_name() || profile.picture.is_some_and(|p| !p.is_empty()) {
        return Err(Refusal::new(
            StatusCode::CONFLICT,
            "A server agent's name and picture are set in agents.toml on the server",
        ));
    }
    Ok(done())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_journal_entry_reads_as_a_log_line() {
        let line = log_line(
            r#"{"MESSAGE":"INFO buzz_acp: presence set to online","PRIORITY":"6","__REALTIME_TIMESTAMP":"1764320691491732"}"#,
        )
        .unwrap();
        assert_eq!(line.at, 1764320691491);
        assert_eq!(line.priority, 6);
        assert_eq!(line.text, "INFO buzz_acp: presence set to online");
        let bytes = log_line(r#"{"MESSAGE":[104,105,255],"__REALTIME_TIMESTAMP":"1000"}"#).unwrap();
        assert_eq!(bytes.text, "hi\u{fffd}");
        assert_eq!(lines_asked("/x/log?lines=5000"), MAX_LOG_LINES);
    }

    #[test]
    fn every_community_on_the_server_is_an_origin() {
        let config = crate::config::tests::parse(
            "[[agent]]\nname = \"opus\"\nharness = \"claude\"\n\
             [[agent]]\nname = \"opus-c2\"\nkey = \"opus.key\"\nharness = \"claude\"\n\
             relay = \"wss://other.example:8444\"",
        )
        .unwrap();
        let origins = community_origins(&config);
        assert!(origins.contains(&"https://relay.example".to_string()));
        assert!(origins.contains(&"https://other.example:8444".to_string()));
    }

    #[test]
    fn a_relay_url_names_its_host() {
        assert_eq!(relay_host("wss://localhost:8443"), "localhost:8443");
        assert_eq!(relay_host("wss://Buzz.Example.org/"), "buzz.example.org");
    }
}
