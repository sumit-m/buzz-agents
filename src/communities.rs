//! `buzz-agents community`: the communities in agents.toml and the agents in
//! each, edited in place so comments and layout stay. buzz-server's
//! `community` commands run these; every change is checked as a whole
//! config before it is written.

use std::path::Path;

use anyhow::{bail, Context, Result};
use toml_edit::{Array, DocumentMut, Item};

use crate::config::Config;
use crate::folders::community_of;

pub fn load(path: &Path) -> Result<DocumentMut> {
    let text =
        std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    text.parse()
        .with_context(|| format!("parsing {}", path.display()))
}

/// Writes `doc` once it is a valid config. In place, so the file keeps its
/// owner and mode.
pub fn save(path: &Path, doc: &DocumentMut) -> Result<()> {
    let text = doc.to_string();
    let config: Config = toml::from_str(&text).context("the changed config")?;
    config.validate()?;
    std::fs::write(path, text).with_context(|| format!("writing {}", path.display()))
}

fn communities(doc: &mut DocumentMut) -> Result<&mut Array> {
    doc.get_mut("communities")
        .and_then(Item::as_array_mut)
        .context("no `communities` list")
}

fn agents(doc: &mut DocumentMut) -> Option<&mut toml_edit::ArrayOfTables> {
    doc.get_mut("agent").and_then(Item::as_array_of_tables_mut)
}

fn listed(list: &Array, host: &str) -> Option<usize> {
    list.iter().position(|relay| {
        relay
            .as_str()
            .and_then(|r| community_of(r).ok())
            .is_some_and(|h| h == host)
    })
}

/// Lists `relay`; false when it already was.
pub fn add(path: &Path, relay: &str) -> Result<bool> {
    let host = community_of(relay)?;
    let mut doc = load(path)?;
    let list = communities(&mut doc)?;
    if listed(list, &host).is_some() {
        return Ok(false);
    }
    list.push(relay);
    save(path, &doc)?;
    Ok(true)
}

/// Takes `relay` and every agent working there out of the config; returns
/// those agents' names. The last community can't go.
pub fn remove(path: &Path, relay: &str) -> Result<Vec<String>> {
    let host = community_of(relay)?;
    let mut doc = load(path)?;
    let list = communities(&mut doc)?;
    let Some(at) = listed(list, &host) else {
        bail!("{host} isn't one of the communities");
    };
    if list.len() == 1 {
        bail!("{host} is the only community; wipe the server instead");
    }
    list.remove(at);
    list.fmt();
    let mut gone = Vec::new();
    if let Some(agents) = agents(&mut doc) {
        agents.retain(|agent| {
            let here = agent
                .get("relay")
                .and_then(Item::as_str)
                .and_then(|r| community_of(r).ok())
                .is_some_and(|h| h == host);
            if here {
                gone.push(
                    agent
                        .get("name")
                        .and_then(Item::as_str)
                        .unwrap_or_default()
                        .to_string(),
                );
            }
            !here
        });
    }
    save(path, &doc)?;
    Ok(gone)
}

#[cfg(test)]
mod tests {
    use super::*;

    const START: &str = r#"# the server's agents
communities = ["wss://buzz.example.org"]
owner = "abababababababababababababababababababababababababababababababab"

[[agent]]
name = "opus"
# Claude with a 1M context
harness = "claude"
model = "opus"
relay = "wss://buzz.example.org"
"#;

    fn file(text: &str) -> tempfile::NamedTempFile {
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), text).unwrap();
        file
    }

    #[test]
    fn a_community_goes_with_its_agents() {
        let f = file(START);
        let path = f.path();
        assert!(add(path, "wss://lab2.example.org").unwrap());
        assert!(!add(path, "wss://lab2.example.org/").unwrap());
        assert_eq!(remove(path, "wss://buzz.example.org").unwrap(), ["opus"]);
        let config = Config::load(path).unwrap();
        assert_eq!(config.communities, ["wss://lab2.example.org"]);
        assert!(config.agents.is_empty());
        assert!(std::fs::read_to_string(path).unwrap().contains("# the server's agents"));
        assert!(remove(path, "wss://gone.example.org").is_err());
    }

    #[test]
    fn the_last_community_stays() {
        let f = file(START);
        assert!(remove(f.path(), "wss://buzz.example.org").is_err());
    }
}
