//! `buzz-agents env`: the variables every agent gets (agents.toml's `[env]`),
//! edited in place like the communities. buzz-server's `install` commands
//! run these for what they add to the server.

use std::path::Path;

use anyhow::{bail, Result};
use toml_edit::{value, Item, Table};

use crate::communities::{load, save};

fn valid(name: &str) -> Result<()> {
    let mut chars = name.chars();
    let first = chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_');
    if !first || !chars.all(|c| c.is_ascii_alphanumeric() || c == '_') {
        bail!("`{name}` isn't a variable name");
    }
    Ok(())
}

pub fn set(path: &Path, name: &str, to: &str) -> Result<()> {
    valid(name)?;
    let mut doc = load(path)?;
    let env = doc
        .entry("env")
        .or_insert_with(|| Item::Table(Table::new()));
    let Some(env) = env.as_table_like_mut() else {
        bail!("`env` isn't a table");
    };
    env.insert(name, value(to));
    save(path, &doc)
}

/// False when it wasn't set.
pub fn unset(path: &Path, name: &str) -> Result<bool> {
    valid(name)?;
    let mut doc = load(path)?;
    let gone = doc
        .get_mut("env")
        .and_then(Item::as_table_like_mut)
        .and_then(|env| env.remove(name))
        .is_some();
    if gone {
        save(path, &doc)?;
    }
    Ok(gone)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;

    #[test]
    fn variables_come_and_go_and_the_rest_stays() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let path = file.path();
        std::fs::write(
            path,
            "communities = [\"wss://buzz.example.org\"]\nowner = \"abababababababababababababababababababababababababababababababab\"\n\n[env]\n# for the adapter\nPATH = \"/usr/bin\"\n\n[[agent]]\nname = \"opus\"\nharness = \"claude\"\nrelay = \"wss://buzz.example.org\"\n",
        )
        .unwrap();
        set(path, "NODE_PATH", "/opt/x/node_modules").unwrap();
        let config = Config::load(path).unwrap();
        assert_eq!(config.env["NODE_PATH"], "/opt/x/node_modules");
        assert_eq!(config.env["PATH"], "/usr/bin");
        assert!(std::fs::read_to_string(path)
            .unwrap()
            .contains("# for the adapter"));

        assert!(unset(path, "NODE_PATH").unwrap());
        assert!(!unset(path, "NODE_PATH").unwrap());
        assert!(!Config::load(path).unwrap().env.contains_key("NODE_PATH"));
        assert!(set(path, "NOT-A-NAME", "x").is_err());
    }
}
