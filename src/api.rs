//! `buzz-agents api`: what the web app's Server agents plugin asks of the
//! server (`plugins/server-agents` in buzz-web). Its unit runs it as its own
//! user with no Nostr key; systemd hands it the socket that Caddy routes
//! `/server-agents/` to. Every request is signed (NIP-98), its Host names the
//! community, and only the owner's are answered, except the first:
//!
//!   GET  /server-agents/directory                 for the community's members:
//!        its agents, who owns each and who it takes instructions from
//!   GET  /server-agents/harnesses                 each harness and its state
//!   GET  /server-agents/harnesses/<id>/offer[?model=]  what it offers now:
//!        models and modes, a model's effort levels (a live ask)
//!   GET  /server-agents/agents                    the community's agents
//!   POST /server-agents/agents                    `{"name", "harness", "model",
//!        "mode", "effort"}`: a new agent here; `{"name", "pubkey"}`
//!   POST /server-agents/agents/<pubkey>/activate  `{"auth": [...]}`: keeps the
//!        owner's attestation of the agent's key and restarts its agents
//!   POST /server-agents/agents/<pubkey>/edit      `{"model", "mode",
//!        "displayName", "about", "memoryMax"}`: for every agent of the key
//!   POST /server-agents/agents/<pubkey>/delete    deletes it from the server;
//!        `{"copyLeft"}`: the key stays for its agent in another community
//!   POST /server-agents/agents/<pubkey>/disable   stops it and keeps it off
//!   POST /server-agents/agents/<pubkey>/enable    lets it run and starts it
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
//! Work that needs root (asks, create, edit, delete) goes to the task unit
//! (crate::task), one request at a time.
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

use crate::config::{Agent, Config};
use crate::dashboard::api::{self as admin, Answer};
use crate::dashboard::members::is_member;
use crate::settings::{self, Settings};
use crate::units::{self, Selection};

const PREFIX: &str = "/server-agents/agents";
const DIRECTORY: &str = "/server-agents/directory";
const HARNESSES: &str = "/server-agents/harnesses";

/// One task at a time: it is a single unit with one request file.
static TASK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Hands `request` to the task unit and waits for its answer.
///
/// Spawned, so a client that hangs up can't drop the lock while the unit
/// still runs its request: the next request would join that run (`systemctl
/// start` on a running oneshot waits for it) and take its answer.
async fn task(request: &crate::task::Request) -> Result<serde_json::Value, Refusal> {
    let request = request.clone();
    tokio::spawn(run_task(request))
        .await
        .map_err(|e| anyhow::anyhow!("the task request stopped: {e}"))?
}

async fn run_task(request: crate::task::Request) -> Result<serde_json::Value, Refusal> {
    let _one = TASK.lock().await;
    let id = crate::task::request_id();
    let result = Path::new(crate::task::RESULT);
    crate::dashboard::server::write_json(
        Path::new(crate::task::REQUEST),
        &crate::task::Envelope { id: id.clone(), request },
        0o644,
    )?;
    // A run already going (one this API started before a restart) answers
    // its own request first; ours is still in the file for the next run.
    for _ in 0..2 {
        let _ = std::fs::remove_file(result);
        let status = tokio::process::Command::new("systemctl")
            .args(["start", units::TASK_UNIT])
            .status()
            .await
            .context("running systemctl")?;
        let Some(answer) = crate::dashboard::server::read_json::<serde_json::Value>(result)
        else {
            return Err(anyhow::anyhow!("the task unit didn't answer ({status})").into());
        };
        if answer.get("id").and_then(|v| v.as_str()) != Some(id.as_str()) {
            continue;
        }
        return match answer.get("error").and_then(|e| e.as_str()) {
            Some(error) => Err(Refusal::new(StatusCode::CONFLICT, error)),
            None => Ok(answer["ok"].clone()),
        };
    }
    Err(anyhow::anyhow!("the task unit kept answering another request").into())
}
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
    } else if request.method() == Method::PUT
        && path.starts_with(&format!("{}upload/", admin::PREFIX))
    {
        // A link a signed request made; the browser sends the backup itself.
        match admin::upload(&path, request.into_body()).await {
            Ok(found) => answer(found),
            Err(admin::Refused(status, message)) => boxed(reply(status, &json!({ "error": message }))),
        }
    } else if request.method() == Method::OPTIONS {
        let mut response = done();
        let headers = response.headers_mut();
        headers.insert(
            ACCESS_CONTROL_ALLOW_METHODS,
            HeaderValue::from_static("GET, POST, PUT"),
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

/// `https://<host>` of every community on this server.
fn community_origins(config: &Config) -> Vec<String> {
    config
        .communities
        .iter()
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

    // The signature first: an unsigned request costs no config read.
    let signer = signer(&host, &method, &target, &authorization, &body)?;
    let config = Config::load(config_path)?;
    let owner = admin::owner_of(&config, &host);
    let path = target.split('?').next().unwrap_or_default();
    if path == DIRECTORY && method == Method::GET {
        if signer != owner && !is_member(&host, &signer) {
            return Err(Refusal::new(
                StatusCode::FORBIDDEN,
                "Only this community's members can see its agents",
            ));
        }
        return Ok(boxed(reply(StatusCode::OK, &directory(&config, &host)?)));
    }
    if signer != owner {
        return Err(Refusal::new(
            StatusCode::FORBIDDEN,
            "Only the community's owner may do this",
        ));
    }

    if path.starts_with(admin::PREFIX) {
        return admin::respond(&host, &owner, &method, path, &body)
            .await
            .map(answer)
            .map_err(|admin::Refused(status, message)| Refusal(status, message));
    }
    // The agents obey agents.toml's owner and keep only that owner's
    // attestations, so after a community changes owner, managing them waits
    // until the server's operator changes it there too.
    if owner != config.owner.to_lowercase() {
        return Err(Refusal::new(
            StatusCode::FORBIDDEN,
            "This community's owner is not the owner of this server's agents. \
             The server's operator has to set the new owner in agents.toml first.",
        ));
    }
    if let Some(rest) = path.strip_prefix(HARNESSES) {
        return harnesses(&method, rest, &target).await.map(boxed);
    }
    agents(&config, &host, &method, &target, path, &body)
        .await
        .map(boxed)
}

async fn harnesses(
    method: &Method,
    rest: &str,
    target: &str,
) -> Result<Response<Full<Bytes>>, Refusal> {
    let segments: Vec<&str> = rest.trim_start_matches('/').split('/').collect();
    let request = match (method, segments.as_slice()) {
        (&Method::GET, [""]) => crate::task::Request::Harnesses,
        (&Method::GET, [id, "offer"]) => crate::task::Request::Ask {
            harness: id.to_string(),
            model: query(target, "model"),
        },
        _ => return Err(Refusal::new(StatusCode::NOT_FOUND, "no such route")),
    };
    Ok(reply(StatusCode::OK, &task(&request).await?))
}

/// A query parameter, percent-decoded.
fn query(target: &str, name: &str) -> Option<String> {
    let (_, query) = target.split_once('?')?;
    let url = Url::parse(&format!("https://x/?{query}")).ok()?;
    url.query_pairs()
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.into_owned())
        .filter(|value| !value.is_empty())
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
    let here = agents_of(config, &host);
    let segments: Vec<&str> = rest.trim_start_matches('/').split('/').collect();
    match (&method, segments.as_slice()) {
        (&Method::GET, [""]) => Ok(reply(StatusCode::OK, &listing(config, &here))),
        (&Method::POST, [""]) => create(config, &host, body).await,
        (&Method::POST, [pubkey, "activate"]) => {
            let agents = with_pubkey(config, &here, pubkey)?;
            activate(config, agents[0], pubkey, body).await
        }
        (&Method::POST, [pubkey, "edit"]) => {
            let agents = with_pubkey(config, &here, pubkey)?;
            edit(agents[0], body).await
        }
        (&Method::POST, [pubkey, "delete"]) => {
            let agents = with_pubkey(config, &here, pubkey)?;
            let name = agents[0].name.clone();
            let found = task(&crate::task::Request::Delete { name }).await?;
            Ok(reply(StatusCode::OK, &found))
        }
        (&Method::POST, [pubkey, verb @ ("disable" | "enable")]) => {
            let agents = with_pubkey(config, &here, pubkey)?;
            switch(config, agents[0], *verb == "enable").await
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
/// The key a request's NIP-98 header is signed with, for this exact request.
fn signer(
    host: &str,
    method: &Method,
    target: &str,
    authorization: &str,
    body: &[u8],
) -> Result<String, Refusal> {
    let url = Url::parse(&format!("https://{host}{target}"))
        .map_err(|_| Refusal::new(StatusCode::BAD_REQUEST, "bad URL"))?;
    let http_method = match *method {
        Method::GET => HttpMethod::GET,
        Method::POST => HttpMethod::POST,
        _ => return Err(Refusal::new(StatusCode::METHOD_NOT_ALLOWED, "GET or POST")),
    };
    let body = (*method == Method::POST).then_some(body);
    verify_auth_header(authorization, &url, http_method, Timestamp::now(), body)
        .map(|signer| signer.to_hex())
        .map_err(|e| Refusal::new(StatusCode::UNAUTHORIZED, format!("signature: {e}")))
}

/// `localhost:8443` for `wss://localhost:8443/`.
pub(crate) fn relay_host(relay: &str) -> String {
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

fn agents_of<'a>(config: &'a Config, host: &str) -> Vec<&'a Agent> {
    config
        .agents
        .iter()
        .filter(|agent| relay_host(config.relay_for(agent)) == host)
        .collect()
}

/// An agent as the community's members see it.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct Shown {
    pubkey: String,
    name: String,
    about: String,
    /// Whose logo it shows.
    harness: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    model: Option<String>,
    owner: String,
    respond_to: String,
    allowlist: Vec<String>,
}

/// The community's agents that run: added by their owner and not disabled.
fn directory(config: &Config, host: &str) -> Result<Vec<Shown>> {
    agents_of(config, host)
        .into_iter()
        .filter(|agent| {
            config.attestation_of(agent).is_some() && !config.disabled_marker(agent).exists()
        })
        .filter_map(|agent| Some((agent, config.pubkey_of(agent)?)))
        .map(|(agent, pubkey)| {
            let set = settings::effective(config, agent, &Settings::of(config, agent)?);
            Ok(Shown {
                pubkey,
                name: agent.shown_name().to_string(),
                about: crate::profiles::about(config, agent, set.effort.as_deref()),
                harness: agent.harness.name(),
                model: agent.model.clone(),
                owner: config.owner.to_lowercase(),
                // Kept while another setting is on, so not what holds now.
                allowlist: if set.respond_to == "allowlist" { set.allowlist } else { Vec::new() },
                respond_to: set.respond_to,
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

#[derive(Deserialize)]
struct Creation {
    name: String,
    harness: String,
    model: Option<String>,
    mode: Option<String>,
    effort: Option<String>,
}

/// A new agent in this community; the web app activates it next.
async fn create(config: &Config, host: &str, body: &[u8]) -> Result<Response<Full<Bytes>>, Refusal> {
    let wanted: Creation = serde_json::from_slice(body)
        .map_err(|e| Refusal::new(StatusCode::BAD_REQUEST, format!("body: {e}")))?;
    let relay = config
        .communities
        .iter()
        .find(|relay| relay_host(relay) == host)
        .ok_or_else(|| Refusal::new(StatusCode::NOT_FOUND, "not a community on this server"))?
        .clone();
    let found = task(&crate::task::Request::Create {
        relay,
        name: wanted.name,
        harness: wanted.harness,
        model: wanted.model.filter(|m| !m.is_empty()),
        mode: wanted.mode.filter(|m| !m.is_empty()),
        effort: wanted.effort.filter(|m| !m.is_empty()),
    })
    .await?;
    Ok(reply(StatusCode::OK, &found))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Edit {
    model: Option<String>,
    mode: Option<String>,
    display_name: Option<String>,
    about: Option<String>,
    memory_max: Option<String>,
}

async fn edit(agent: &Agent, body: &[u8]) -> Result<Response<Full<Bytes>>, Refusal> {
    let wanted: Edit = serde_json::from_slice(body)
        .map_err(|e| Refusal::new(StatusCode::BAD_REQUEST, format!("body: {e}")))?;
    task(&crate::task::Request::Edit {
        name: agent.name.clone(),
        model: wanted.model,
        mode: wanted.mode,
        display_name: wanted.display_name,
        about: wanted.about,
        memory_max: wanted.memory_max,
    })
    .await?;
    Ok(done())
}

/// Disable keeps it off across restarts and updates (`run` refuses while
/// the marker is there); Enable starts it again.
async fn switch(config: &Config, agent: &Agent, on: bool) -> Result<Response<Full<Bytes>>, Refusal> {
    let marker = config.disabled_marker(agent);
    if on {
        if marker.exists() {
            std::fs::remove_file(&marker)
                .with_context(|| format!("removing {}", marker.display()))?;
        }
        units::restart(config, &Selection::Names(vec![agent.name.clone()])).await?;
        info!("{}: enabled in the web app", agent.name);
    } else {
        write_public(&marker, "disabled in the web app")?;
        units::stop(&agent.name).await?;
        info!("{}: disabled in the web app", agent.name);
    }
    Ok(done())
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
    // Every agent of this key, in any community, carries it from its next
    // start; one already carrying it needs no restart.
    let names: Vec<String> = config
        .agents
        .iter()
        .filter(|a| a.key_stem() == agent.key_stem())
        .map(|a| a.name.clone())
        .collect();
    if !unchanged {
        units::restart(config, &Selection::Names(names)).await?;
    }
    Ok(done())
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Runtime {
    status: units::AgentStatus,
    /// Disabled in the web app: kept off until enabled.
    disabled: bool,
    harness: &'static str,
    /// The harness has a preset: the web app can ask what it offers.
    preset: bool,
    command: String,
    acp: String,
    model: Option<String>,
    permission_mode: Option<String>,
    memory_max: Option<String>,
    display_name: Option<String>,
    about: Option<String>,
    /// Another community's agent has its key: Delete leaves the key, user
    /// and home to it.
    shared_key: bool,
    /// The owner's settings over agents.toml.
    #[serde(flatten)]
    settings: settings::Effective,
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
    let status = units::agent_status(config, agent).await?;
    let saved = Settings::of(config, agent)?;
    Ok(reply(
        StatusCode::OK,
        &Runtime {
            status,
            disabled: config.disabled_marker(agent).exists(),
            harness: agent.harness.name(),
            preset: agent.preset().is_some(),
            command: agent.command(),
            acp: config.buzz_acp.display().to_string(),
            model: agent.model.clone(),
            permission_mode: agent.permission_mode().map(str::to_string),
            memory_max: agent
                .memory_max
                .clone()
                .or(agent.preset().map(|p| p.memory_max.to_string())),
            display_name: agent.display_name.clone(),
            about: agent.about.clone(),
            shared_key: config
                .agents
                .iter()
                .any(|a| a.name != agent.name && a.key_name() == agent.key_name()),
            settings: settings::effective(config, agent, &saved),
        },
    ))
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
    if verb != "stop" && config.disabled_marker(agent).exists() {
        return Err(Refusal::new(
            StatusCode::CONFLICT,
            "This agent is disabled; enable it first",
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
        // other.example has no agent yet: its owner still adds them from there.
        let config =
            crate::config::tests::parse("[[agent]]\nname = \"opus\"\nharness = \"claude\"")
                .unwrap();
        assert_eq!(
            community_origins(&config),
            ["https://relay.example", "https://other.example"]
        );
    }

    #[test]
    fn members_see_the_agents_that_run_and_who_may_instruct_them() {
        let base = tempfile::tempdir().unwrap();
        let mut config = crate::config::tests::parse(
            "[[agent]]\nname = \"opus\"\nharness = \"claude\"\nmodel = \"opus\"\n\
             [[agent]]\nname = \"sol\"\nharness = \"codex\"\nabout = \"Fixes things.\"\n\
             [[agent]]\nname = \"off\"\nharness = \"claude\"\n\
             [[agent]]\nname = \"unadded\"\nharness = \"claude\"\n\
             [[agent]]\nname = \"elsewhere\"\nharness = \"claude\"\nrelay = \"wss://other.example\"",
        )
        .unwrap();
        config.auth = base.path().join("auth");
        config.instructions = base.path().join("instructions");
        for dir in [&config.auth, &config.instructions] {
            std::fs::create_dir_all(dir).unwrap();
        }
        let owner = nostr::Keys::generate();
        config.owner = owner.public_key().to_hex();
        for agent in &config.agents {
            let key = nostr::Keys::generate().public_key();
            let kept = |ending: &str| config.auth.join(format!("{}.{ending}", agent.key_stem()));
            std::fs::write(kept("pub"), key.to_hex()).unwrap();
            if agent.name != "unadded" {
                let tag = buzz_sdk::nip_oa::compute_auth_tag(&owner, &key, "").unwrap();
                std::fs::write(kept("tag"), tag).unwrap();
            }
        }
        let agent = |name: &str| config.agent(name).unwrap();
        std::fs::write(config.disabled_marker(agent("off")), "").unwrap();
        let nora = "cd".repeat(32);
        let set = |name: &str, mode: &str| {
            let text = json!({ "respondTo": mode, "allowlist": [nora], "effort": "max" }).to_string();
            std::fs::write(config.settings_of(agent(name)), text).unwrap();
        };
        set("opus", "owner-only");
        set("sol", "allowlist");

        let shown = directory(&config, "relay.example").unwrap();
        let seen: Vec<_> = shown
            .iter()
            .map(|a| (a.name.as_str(), a.about.as_str(), a.harness, a.respond_to.as_str(), a.allowlist.len()))
            .collect();
        assert_eq!(
            seen,
            [
                ("opus", "opus · Max · Claude", "claude", "owner-only", 0),
                ("sol", "Fixes things.", "codex", "allowlist", 1),
            ]
        );
        assert!(shown.iter().all(|a| a.owner == config.owner));
    }

    #[test]
    fn a_relay_url_names_its_host() {
        assert_eq!(relay_host("wss://localhost:8443"), "localhost:8443");
        assert_eq!(relay_host("wss://Buzz.Example.org/"), "buzz.example.org");
    }
}
