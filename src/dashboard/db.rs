//! The relay database, read-only: psql in the Postgres container as
//! `buzz_dashboard`, a role that may read everything and write nothing. The
//! collector makes the role on first use with the stack's own superuser.

use anyhow::{bail, Context, Result};
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

pub const ROLE: &str = "buzz_dashboard";
const COMMUNITY: &str = include_str!("community.sql");

/// The stack's Postgres container and its database and superuser.
#[derive(Debug, Clone)]
pub struct Database {
    pub container: String,
    pub name: String,
    pub superuser: String,
}

impl Database {
    async fn psql(&self, user: &str, vars: &[(&str, &str)], sql: &str) -> Result<String> {
        let mut command = Command::new("docker");
        command.args(["exec", "-i", &self.container, "psql", "-X", "-q", "-At"]);
        command.args(["-v", "ON_ERROR_STOP=1", "-U", user, "-d", &self.name]);
        for (name, value) in vars {
            command.arg("-v").arg(format!("{name}={value}"));
        }
        let mut child = command
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .context("running docker exec psql")?;
        let mut stdin = child.stdin.take().context("psql stdin")?;
        stdin.write_all(sql.as_bytes()).await?;
        drop(stdin);
        let output = child.wait_with_output().await?;
        if !output.status.success() {
            bail!("psql: {}", String::from_utf8_lossy(&output.stderr).trim());
        }
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    }

    /// Makes the read-only role when it's missing.
    pub async fn ensure_role(&self) -> Result<()> {
        let sql = format!(
            "do $$ begin
               if not exists (select from pg_roles where rolname = '{ROLE}') then
                 create role {ROLE} login;
               end if;
             end $$;
             grant pg_read_all_data to {ROLE};
             alter role {ROLE} set default_transaction_read_only = on;"
        );
        self.psql(&self.superuser, &[], &sql).await.map(|_| ())
    }

    /// Every channel's current members in `host`: (channel UUID, hex key).
    /// Deleted channels and communities have none.
    pub async fn members(&self, host: &str) -> Result<Vec<(String, String)>> {
        const SQL: &str = "select m.channel_id::text, encode(m.pubkey, 'hex')
            from channel_members m
            join communities c on c.id = m.community_id
            join channels ch on ch.community_id = m.community_id and ch.id = m.channel_id
            where lower(c.host) = lower(:'host') and c.deleted_at is null
              and ch.deleted_at is null and m.removed_at is null;";
        let vars = [("host", host)];
        let text = match self.psql(ROLE, &vars, SQL).await {
            Ok(text) => text,
            Err(e) if format!("{e:#}").contains(&format!("role \"{ROLE}\" does not exist")) => {
                self.ensure_role().await?;
                self.psql(ROLE, &vars, SQL).await?
            }
            Err(e) => return Err(e),
        };
        Ok(text
            .lines()
            .filter_map(|line| line.split_once('|'))
            .map(|(channel, key)| (channel.to_string(), key.to_string()))
            .collect())
    }

    /// One community's figures, or None when the relay doesn't serve `host`.
    /// `agents` and `bots` are this server's keys there (hex), which aren't
    /// people.
    pub async fn community(
        &self,
        host: &str,
        agents: &[String],
        bots: &[String],
    ) -> Result<serde_json::Value> {
        let (agents, bots) = (agents.join(","), bots.join(","));
        let vars = [("host", host), ("agents", agents.as_str()), ("bots", bots.as_str())];
        let text = match self.psql(ROLE, &vars, COMMUNITY).await {
            Ok(text) => text,
            Err(e) if format!("{e:#}").contains(&format!("role \"{ROLE}\" does not exist")) => {
                self.ensure_role().await?;
                self.psql(ROLE, &vars, COMMUNITY).await?
            }
            Err(e) => return Err(e),
        };
        let line = text.lines().last().unwrap_or_default();
        serde_json::from_str(line).context("the dashboard query's JSON")
    }
}
