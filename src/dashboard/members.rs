//! Who belongs to each community on this server, from the relay database, so
//! the API can answer its members and not only its owner. The Folder access
//! timer refreshes it every 10 seconds. Guests of a community aren't in it.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::Result;
use nix::unistd::Group;

use super::server::read_json;
use super::MEMBERS;
use crate::api::relay_host;
use crate::config::Config;
use crate::units::API_USER;

/// Hex keys by the community's host.
type Members = BTreeMap<String, BTreeSet<String>>;

pub async fn refresh(config: &Config) -> Result<()> {
    let database = super::collect::setup()?.database;
    let mut members = Members::new();
    for relay in &config.communities {
        let host = relay_host(relay);
        let people = database.people(&host).await?;
        members.insert(host, people.into_iter().collect());
    }
    let file = super::path(MEMBERS);
    if read_json::<Members>(&file).as_ref() != Some(&members) {
        if let Some(dir) = file.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let api = Group::from_name(API_USER)?.map(|group| group.gid);
        crate::safe_file::put(&file, &serde_json::to_vec(&members)?, None, api, 0o640)?;
    }
    Ok(())
}

pub fn is_member(host: &str, key: &str) -> bool {
    read_json::<Members>(&super::path(MEMBERS))
        .is_some_and(|members| members.get(host).is_some_and(|keys| keys.contains(key)))
}
