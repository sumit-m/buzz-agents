//! The local control socket: one JSON request line, one JSON reply line.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tracing::warn;

use crate::config::Config;
use crate::supervisor::{AgentStatus, Selection, Supervisor};

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "lowercase")]
pub enum Request {
    Status,
    Restart { selection: Selection },
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Reply {
    Status(Vec<AgentStatus>),
    Restarted(Vec<String>),
    Error(String),
}

pub fn socket_path(config: &Config) -> PathBuf {
    if let Some(path) = &config.control_socket {
        return path.clone();
    }
    match std::env::var_os("XDG_RUNTIME_DIR") {
        Some(dir) => Path::new(&dir).join("buzz-agents/control.sock"),
        None => PathBuf::from("/run/buzz-agents/control.sock"),
    }
}

pub fn listen(path: &Path) -> Result<UnixListener> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    if path.exists() {
        std::fs::remove_file(path)?;
    }
    let listener =
        UnixListener::bind(path).with_context(|| format!("binding {}", path.display()))?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    Ok(listener)
}

pub async fn serve(listener: UnixListener, supervisor: Arc<Supervisor>) {
    loop {
        let Ok((stream, _)) = listener.accept().await else {
            continue;
        };
        let supervisor = supervisor.clone();
        tokio::spawn(async move {
            if let Err(e) = answer(stream, &supervisor).await {
                warn!("control request failed: {e:#}");
            }
        });
    }
}

async fn answer(stream: UnixStream, supervisor: &Supervisor) -> Result<()> {
    let (read, mut write) = stream.into_split();
    let mut line = String::new();
    BufReader::new(read).read_line(&mut line).await?;
    let reply = match serde_json::from_str::<Request>(&line) {
        Ok(Request::Status) => Reply::Status(supervisor.status().await),
        Ok(Request::Restart { selection }) => match supervisor.restart(&selection).await {
            Ok(names) => Reply::Restarted(names),
            Err(e) => Reply::Error(format!("{e:#}")),
        },
        Err(e) => Reply::Error(format!("bad request: {e}")),
    };
    let mut text = serde_json::to_string(&reply)?;
    text.push('\n');
    write.write_all(text.as_bytes()).await?;
    Ok(())
}

pub async fn call(path: &Path, request: &Request) -> Result<Reply> {
    let stream = UnixStream::connect(path)
        .await
        .with_context(|| format!("connecting to {} (is buzz-agents running?)", path.display()))?;
    let (read, mut write) = stream.into_split();
    let mut text = serde_json::to_string(request)?;
    text.push('\n');
    write.write_all(text.as_bytes()).await?;
    let mut line = String::new();
    BufReader::new(read).read_line(&mut line).await?;
    match serde_json::from_str(&line)? {
        Reply::Error(e) => bail!(e),
        reply => Ok(reply),
    }
}
