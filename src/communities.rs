//! `buzz-agents community`: the communities in agents.toml and the agents in
//! each, edited in place so comments and layout stay. buzz-server's
//! `community` commands run these; every change is checked as a whole
//! config before it is written.

use std::path::Path;

use anyhow::{bail, Context, Result};
use toml_edit::{value, Array, DocumentMut, Item, Table};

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

/// `opus-lab2` for `opus` in `lab2.example.org`.
fn copy_name(shown: &str, host: &str) -> String {
    let label = host.split(['.', ':']).next().unwrap_or(host);
    let clean = |s: &str| -> String {
        s.chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                    c.to_ascii_lowercase()
                } else {
                    '-'
                }
            })
            .collect()
    };
    format!("{}-{}", clean(shown), clean(label))
}

/// A copy of each named agent (by its name or the name it shows) working in
/// `relay`: the same key, so the same Unix user and sign-ins, and the same
/// shown name; its own config name and workspace. Returns the new names.
pub fn copy(path: &Path, relay: &str, names: &[String]) -> Result<Vec<String>> {
    let host = community_of(relay)?;
    let config = Config::load(path)?;
    let Some(relay) = config
        .communities
        .iter()
        .find(|r| community_of(r).ok().as_deref() == Some(host.as_str()))
        .cloned()
    else {
        bail!("{host} isn't one of the communities; add it first");
    };
    let mut doc = load(path)?;
    let mut made = Vec::new();
    for wanted in names {
        let Some(source) = config
            .agents
            .iter()
            .find(|a| a.name == *wanted || a.shown_name() == wanted)
        else {
            bail!("no agent named `{wanted}`");
        };
        let key = source.key_name();
        if let Some(there) = config
            .agents
            .iter()
            .find(|a| a.relay == relay && a.key_name() == key)
        {
            bail!("{host} already has `{}` with {key}", there.name);
        }
        let name = copy_name(source.shown_name(), &host);
        let index = config
            .agents
            .iter()
            .position(|a| a.name == source.name)
            .expect("found above");
        let agents = agents(&mut doc).context("no agents")?;
        let mut table: Table = agents.get(index).context("the agent's table")?.clone();
        table.decor_mut().clear();
        table.insert("name", value(&name));
        table.insert("display_name", value(source.shown_name()));
        table.insert("relay", value(&relay));
        table.insert("key", value(&key));
        agents.push(table);
        made.push(name);
    }
    save(path, &doc)?;
    Ok(made)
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
    fn a_community_gets_copies_and_goes_with_them() {
        let f = file(START);
        let path = f.path();
        assert!(add(path, "wss://lab2.example.org").unwrap());
        assert!(!add(path, "wss://lab2.example.org/").unwrap());
        assert_eq!(
            copy(path, "wss://lab2.example.org", &["opus".into()]).unwrap(),
            ["opus-lab2"]
        );
        let config = Config::load(path).unwrap();
        let twin = config.agent("opus-lab2").unwrap();
        assert_eq!(twin.shown_name(), "opus");
        assert_eq!(twin.key_name(), "opus.key");
        assert_eq!(twin.model.as_deref(), Some("opus"));
        assert_eq!(config.user_for(twin), "buzz-opus");
        assert!(std::fs::read_to_string(path)
            .unwrap()
            .contains("# Claude with a 1M context"));
        // One copy per key in a community.
        assert!(copy(path, "wss://lab2.example.org", &["opus".into()]).is_err());

        // The first community goes; its agent with it, the copy stays.
        assert_eq!(remove(path, "wss://buzz.example.org").unwrap(), ["opus"]);
        let config = Config::load(path).unwrap();
        assert_eq!(config.communities, ["wss://lab2.example.org"]);
        assert!(std::fs::read_to_string(path)
            .unwrap()
            .contains("communities = [\"wss://lab2.example.org\"]"));
        assert_eq!(config.agents.len(), 1);
        // A copy of a copy, by the name it shows.
        add(path, "wss://lab3.example.org").unwrap();
        assert_eq!(
            copy(path, "wss://lab3.example.org", &["opus".into()]).unwrap(),
            ["opus-lab3"]
        );
        assert!(remove(path, "wss://gone.example.org").is_err());
    }

    #[test]
    fn the_last_community_stays() {
        let f = file(START);
        assert!(remove(f.path(), "wss://buzz.example.org").is_err());
        assert!(copy(f.path(), "wss://lab2.example.org", &["opus".into()]).is_err());
    }
}
