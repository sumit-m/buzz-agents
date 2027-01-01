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
        // Killing `docker exec` leaves the query running in the container,
        // so the server ends it within the collector's step limit.
        command.args(["exec", "-i", "-e", "PGOPTIONS=-c statement_timeout=110s"]);
        command.args([&self.container, "psql", "-X", "-q", "-At"]);
        command.args(["-v", "ON_ERROR_STOP=1", "-U", user, "-d", &self.name]);
        for (name, value) in vars {
            command.arg("-v").arg(format!("{name}={value}"));
        }
        let mut child = command
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true)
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

    /// `sql`'s answer as the read-only role, made first when it's missing.
    async fn ask(&self, vars: &[(&str, &str)], sql: &str) -> Result<String> {
        match self.psql(ROLE, vars, sql).await {
            Err(e) if format!("{e:#}").contains(&format!("role \"{ROLE}\" does not exist")) => {
                self.ensure_role().await?;
                self.psql(ROLE, vars, sql).await
            }
            answer => answer,
        }
    }

    /// The members of `host` (hex keys), without its guests.
    pub async fn people(&self, host: &str) -> Result<Vec<String>> {
        const SQL: &str = "select lower(rm.pubkey) from relay_members rm
            join communities c on c.id = rm.community_id
            where lower(c.host) = lower(:'host') and c.deleted_at is null
              and rm.role <> 'guest';";
        let text = self.ask(&[("host", host)], SQL).await?;
        Ok(text.lines().map(str::to_string).collect())
    }

    /// Everyone who reads a channel in `host`. Deleted channels and
    /// communities have none.
    pub async fn readers(&self, host: &str) -> Result<Vec<Reader>> {
        const SQL: &str = "select m.channel_id::text, encode(m.pubkey, 'hex'),
              m.role::text <> 'guest' and ch.archived_at is null
            from channel_members m
            join communities c on c.id = m.community_id
            join channels ch on ch.community_id = m.community_id and ch.id = m.channel_id
            where lower(c.host) = lower(:'host') and c.deleted_at is null
              and ch.deleted_at is null and m.removed_at is null and m.role::text <> 'writer';";
        let text = self.ask(&[("host", host)], SQL).await?;
        Ok(text
            .lines()
            .filter_map(|line| {
                let mut fields = line.split('|').map(str::to_string);
                Some(Reader {
                    channel: fields.next()?,
                    key: fields.next()?,
                    writes: fields.next()? == "t",
                })
            })
            .collect())
    }

    /// buzz-acp's turn records (kind 44200) from `agents` (hex keys) in
    /// `host` since `since` (Unix seconds): (event id, agent, created at,
    /// owner from the p tag, encrypted content).
    pub async fn turn_records(
        &self,
        host: &str,
        agents: &[String],
        since: u64,
    ) -> Result<Vec<TurnRecord>> {
        const SQL: &str = "select encode(e.id, 'hex'), encode(e.pubkey, 'hex'),
              extract(epoch from e.created_at)::bigint,
              coalesce((select t ->> 1 from jsonb_array_elements(e.tags) t where t ->> 0 = 'p' limit 1), ''),
              e.content
            from events e join communities c on c.id = e.community_id
            where lower(c.host) = lower(:'host') and c.deleted_at is null
              and e.kind = 44200 and e.deleted_at is null
              and encode(e.pubkey, 'hex') = any(string_to_array(:'agents', ','))
              and e.created_at >= to_timestamp(:'since'::bigint);";
        if agents.is_empty() {
            return Ok(Vec::new());
        }
        let (agents, since) = (agents.join(","), since.to_string());
        let vars = [("host", host), ("agents", agents.as_str()), ("since", since.as_str())];
        let text = self.ask(&vars, SQL).await?;
        Ok(text
            .lines()
            .filter_map(|line| {
                let mut f = line.splitn(5, '|');
                Some(TurnRecord {
                    id: f.next()?.to_string(),
                    agent: f.next()?.to_string(),
                    at: f.next()?.parse().ok()?,
                    owner: f.next()?.to_string(),
                    content: f.next()?.to_string(),
                })
            })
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
        let text = self.ask(&vars, COMMUNITY).await?;
        let line = text.lines().last().unwrap_or_default();
        serde_json::from_str(line).context("the dashboard query's JSON")
    }
}

/// Someone in a channel (UUID) who reads it, by their hex key.
pub struct Reader {
    pub channel: String,
    pub key: String,
    /// More than a viewer, in a channel that isn't archived.
    pub writes: bool,
}

/// A kind 44200 record as stored, still encrypted.
pub struct TurnRecord {
    pub id: String,
    pub agent: String,
    pub at: u64,
    pub owner: String,
    pub content: String,
}
