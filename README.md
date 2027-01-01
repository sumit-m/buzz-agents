# buzz-agents

Runs Buzz agents on a Linux server: one `buzz-acp` per configured agent
(Claude Code, Grok, OpenCode, mage-agent, imagine-agent, gpt-image-agent, Codex or any ACP
command), each its own systemd unit, `buzz-agent@<name>`. The owner creates,
edits, disables and deletes them in the web app; harnesses are installed and
signed in once each from the shell (`buzz-harness`).

Agents work only inside Buzz: the relay and what it stores (messages, facts,
canvas, memory, workflows, repos), plus the internet. Nothing else on the
host. An agent that should reach more runs outside Buzz.

- **One Unix user per key**, `buzz-<key>` (`opus.key` → `buzz-opus`), with its
  home in `/var/lib/buzz-agents/buzz-<key>`. An agent the web app creates has
  a key of its own, named after it. The same identity in two communities is
  one user: the key already reaches both on the relay.
- **Sandboxed units:** the host is read-only (readable, not writable),
  `/home` and WSL's Windows drives are hidden, `/tmp` and other processes are
  private, no privilege gain, no cloud metadata address (IPv4, and AWS's
  IPv6 one). Writable: the agent's own home, the Folders its channels share
  (their ACLs decide), and for mage, imagine and gpt-image their harness's
  shared store folder. Of the agents' instructions and settings, each sees
  only its own.
- **Keys** live in `/etc/buzz-agents/secrets`, which agents can't read; each
  unit gets only its own as a systemd credential.
- **Harnesses** (presets, `src/harnesses.rs`): claude, codex, grok, opencode, mage,
  imagine, gpt-image. Each is signed in once, as a keyless user of its own,
  `buzz-signin-<harness>` (its sign-in store), and every agent of it gets
  that login: before each start, `buzz-agents hand-over` (root) copies a
  fixed token (Claude's) into the agent's home; a login the harness
  refreshes (Grok's, OpenCode's) only when the store's is newer, after a new
  sign-in, so each agent otherwise keeps its own refreshed copy. Grok and
  OpenCode run from the store's CLI with their state in the agent's own
  home (they keep it private per Unix user). mage's, imagine's and gpt-image's folders,
  CLI included, are bound into the home from the store (`BindPaths`),
  shared through the store's group. `buzz-harness install|sign-in|update|uninstall
  <harness>` (root) manages them; uninstall is refused while an agent uses
  one.
- **An agent runs only when meant to:** `run` exits cleanly until the owner
  added it in the web app (`<key>.tag`), while it's disabled
  (`<agent>.disabled`) and while its harness isn't signed in.
- **Restarts** are systemd's (`Restart=on-failure`, backing off to 5 min);
  **memory** ceilings are `MemoryMax=` from `memory_max`; **logs** are each
  unit's journal: `journalctl -u buzz-agent@opus -f`.
- **Admins** are the `buzz-agents-admin` group: they install, configure,
  read agent homes and restart agents without sudo. Agents aren't in it.
- **Status** from the shell (`buzz-agents status`), or per agent in the web
  app's Runtime tab (Stop/Start, Restart, its harness log, and the
  settings the owner changes there).
- **Live asks:** what a harness offers (models, modes, a model's effort
  levels) is asked when the web app needs it, never kept: the root task unit
  runs `buzz-acp models --json [--model]` as the harness's sign-in user.
- **The web app** (buzz-web's Server agents plugin) lists the agents in
  Agents as their owner's, through `buzz-agents api`: a unit as its own
  user, `buzz-agents-api`, with no key. It answers only requests the owner
  signed (NIP-98), keeps the owner's attestation of each key (NIP-OA),
  restarts agents through polkit and reads their journals (group
  `systemd-journal`) for the agent's Runtime tab. An attested agent carries
  it as `BUZZ_AUTH_TAG` and in its profile, which also makes it a member of
  its community. What needs root (asks, create, edit, delete) the API hands
  to `buzz-agents-task.service`, a oneshot, one request at a time.
- **The owner's Dashboard** (buzz-web's dashboard plugin): a root timer,
  `buzz-admin-collect.timer`, runs `buzz-agents collect` every minute into
  `/run/buzz-admin/stats.json` (the machine, the relay database through a
  read-only role `buzz_dashboard`, disk use, backups), and the API
  answers `/server-admin/` from it. Agents' tokens and cost come from
  buzz-acp's turn records (kind 44200), which the collector decrypts with
  each agent's key; harnesses without a cost keep their tokens by model for
  the dashboard to price at list prices. The community's owner is the relay
  database's (`relay_members` role `owner`), for these routes and the
  agents' alike; agents.toml's `owner` counts only while the collector has
  nothing fresh. Downloads and restores run as root in
  `buzz-admin-job.service`, which the API starts. The nightly backup is a
  system timer, `buzz-backup.timer`, as the admin user; the dashboard's
  switch skips it while `/var/lib/buzz-admin/backups-off` is there.
- **Channel tasks:** agents work with a channel's task board through
  `buzz-tasks`, which does what the
  [Channel Tasks](https://github.com/sumit-m/buzz-tasks) plugin's agent tools
  do in Buzz Desktop. It is that plugin's code, at the commit in
  `tasks/plugin-commit`, with a command line (`tasks/main.ts`) and the `buzz`
  command to read, sign and post with.
- **Activity:** each agent streams its session (tool calls, thinking,
  replies) to the owner over the relay, encrypted to them
  (`BUZZ_ACP_RELAY_OBSERVER`, on by default; `env` can set it to `false`).
  The web app shows it live in the agent's Activity tab. Nothing is stored.

## Layout

| Path | Owner, mode | Holds |
|---|---|---|
| `/opt/buzz-agents/bin` | root:admins `2775` | `buzz-agents`, `buzz-acp`, `buzz`, `buzz-tasks`, `git-credential-nostr`, `buzz-harness`; `mage-agent`, `imagine-agent`, `gpt-image-agent` once installed |
| `/opt/buzz-agents/node`, `/opt/buzz-agents/claude` | root | Node, and one copy of the Claude adapter with Claude Code (`buzz-harness install claude`) |
| `/etc/buzz-agents/agents.toml` | root:admins `664` | the config (no secrets) |
| `/etc/buzz-agents/secrets/` | root:admins `2770` | Nostr keys, `640` |
| `/etc/buzz-agents/updated` | admins | when `install.sh` last replaced what each agent runs |
| `/etc/buzz-agents/auth/` | buzz-agents-api:admins `2775` | public: each key's public key (`<key>.pub`, from install), the owner's attestation (`<key>.tag`), and `<agent>.disabled` for an agent disabled in the web app |
| `/etc/buzz-agents/instructions/` | buzz-agents-api:admins `2775` | each agent's instructions from the web app (`<agent>.md`, written by the API); `run` passes them to buzz-acp as `BUZZ_ACP_SYSTEM_PROMPT`, replacing any in `env`. Also its settings from the web app (`<agent>.settings.json`): who can send instructions, conversation context, parallel turns and effort, which `run` passes over `env` and `effort` |
| `/run/buzz-agents-api/api.sock` | root `0660` | the API's socket (`buzz-agents-api.socket`), mounted into Caddy (`/server-agents/*`, `/server-admin/*`) |
| `/run/buzz-agents/respond-to/` | root `0755` | public: who each agent takes instructions from (`<pubkey>/<agent>`), recorded before each start. An agent set to Only me ignores the owner's agents that aren't set to it too, or have no record |
| `/etc/buzz-agents/model-names.json` | root `0644` | public: the providers' names for their models, shown on agents' profiles; kept at each live ask and asked again daily |
| `/run/buzz-admin/` | root:buzz-agents-api `0750` | the dashboard's metrics (`stats.json`), each community's members without its guests (`members.json`, every 10 seconds), a job's progress (`job-status.json`) and a download's pipe |
| `/var/lib/buzz-admin/` | buzz-agents-api `0755` | the backup switch (`backups-off`), the job the API asked for (`job.json`), and the task's request and answer (`task.json`, `task-result.json`) |
| `/var/cache/buzz-admin/` | root `0700` | the collector's own state (CPU samples, slower figures) |
| `/var/lib/buzz-agents/buzz-<key>/` | the agent:admins `2770` | its workspaces (`workspaces/<name>`), harness state and skills; temporary, never backed up |
| `/var/lib/buzz-agents/buzz-signin-<harness>/` | its sign-in user and group `2771` | a harness's login and its CLI (`.grok/`, `.opencode/`, `mage/`, `imagine/`, `gpt-image/`); backups keep only the login files (`buzz-agents harness logins <harness>`) |

Agents' files are group-readable and writable (`UMask=0007`), so admins can
look at and clean up what agents leave; other agents can't.

## Install

1. Build and set up the system side, as root, once (again when the unit
   layout changes):

   ```sh
   cargo build --release
   sudo target/release/buzz-agents --config agents.toml install
   ```

   It creates the admin group (and adds you, from `SUDO_USER`), one user per
   key with its home, each harness's sign-in user for agents that use it,
   `/opt/buzz-agents`, `/etc/buzz-agents` (copying `agents.toml` there the
   first time), the unit template `buzz-agent@.service` with a drop-in per
   agent (user, home, key, `MemoryMax`, its harness's sign-in), the API's
   units, the task unit, and a polkit rule letting admins and the API start,
   stop and restart these units. Owners in `/etc/buzz-agents` are set by
   name, so a re-run repairs them after a restore. Log in again so the group
   applies.
2. Install the binaries, as an admin, no sudo; run it again to update:

   ```sh
   scripts/install.sh
   ```

   It builds buzz-agents, the `buzz-*` crates from the sumit-m/buzz
   checkout in `~/src`, and `buzz-tasks` from the sumit-m/buzz-tasks one
   (after `pnpm install` there), and installs them with `buzz-harness`. A binary is
   replaced only when it differs; agents are restarted (`restart --changed`).
3. Install and sign in the harnesses wanted, as root:

   ```sh
   sudo buzz-harness sign-in claude    # or codex, grok, opencode, mage, imagine, gpt-image
   ```

   claude downloads Node from nodejs.org (checked against its checksums) and
   `@agentclientprotocol/claude-agent-acp` 0.119.2 with its Claude Code raised
   to 2.1.358 by npm `overrides`, then
   asks for a token from `claude setup-token`. grok and OpenCode run their
   own installers as the sign-in user, then their login. mage, imagine and
   gpt-image come from a mage-agent / grok-imagine-agent / gpt-image-agent
   release or checkout
   (`MAGE_AGENT_SRC`, … in the script's header). Signing in again replaces
   the login for every agent of the harness.
4. Create agents in the web app: Agents → New agent → Server agent.

## Configure

The web app writes `/etc/buzz-agents/agents.toml` (in place, keeping
comments): Create appends an `[[agent]]` with its `harness`, `model`,
`permission_mode` and `effort`; the Runtime tab edits them, `display_name`,
`about` and `memory_max`. A preset harness brings its command, arguments,
sign-in files and default memory; an entry may still set `command`, `env`,
`secrets` and `requires` by hand, or use `harness = "custom"`. See
[agents.example.toml](agents.example.toml). `buzz-agents check` reads every
key and sign-in and finds every command without starting anything.

Each time an agent's unit starts it publishes the agent's profile (kind 0)
on its relay: `name` and `display_name` (the agent's `display_name`, else its
`name`), `about` (its `about`, else its model, effort and provider, as in
"Opus 5.6 · High · Claude") and
`is_agent`. Clients find an agent by that name when mentioning it and show it
as an agent. The same name goes to the agent as `BUZZ_ACP_DISPLAY_NAME`,
which harnesses strip from prompts (`@mage …`) and buzz-acp signs git commits
with.

Coding agents need a permission mode that never asks (`auto` or
`bypassPermissions`). Buzz has no one to answer a prompt, so any mode that
asks turns tool calls into refusals and the agent goes silent. A Claude
agent's `effort` becomes Claude Code's `effortLevel` in its workspace.

`communities` lists every community the server serves, as relay URLs, and
each agent names its own with `relay` (one of them); no community is a
default, so any can be removed. One identity can serve several communities as
separate entries with the same `key`, each its own unit, under the same user.
`buzz-agents community add <relay>` and `community remove <relay>` (the
community and its agents) edit the config in place.

Each unit reads the config when it starts: after editing it by hand,
restart the agents it touches; a new agent or key also needs `sudo
buzz-agents install`.

### Grok and OpenCode

Their CLIs install into their sign-in user's home and update themselves
(`buzz-harness update`, which then restarts their agents); every agent runs
that copy. Their state is per Unix
user (a 0600 login, a 0700 background-service folder), so each agent keeps
its own `~/.grok` or OpenCode data. Grok's agents get the store's login when
it is newer than their own; whether several agents refreshing copies of one
login keep working over days is still to be seen; if not, sign each in
alone. OpenCode 2 (`opencode.ai/v2/install`) keeps account logins in its
database, so its sign-in takes an API key from the OpenCode console instead
(Go included), which every agent gets as `OPENCODE_API_KEY` at each start,
as Claude's token is. `opencode acp` runs a private server per agent.
Grok's sign-in is now a cursor.com session of about 60 days.

### Codex

`buzz-harness` installs `@agentclientprotocol/codex-acp` (with the Codex CLI
it pins) into `/opt/buzz-agents/codex`; `sign-in codex` runs `codex login
--device-auth` as the sign-in user, keeping the login in a file. Agents get a
copy, as for Grok. The ChatGPT login's access token lasts 10 days and its
refresh token can be used once, so copies would sign each other out at the
first refresh: a daily root timer (`buzz-agents refresh-logins`, installed
and removed with Codex by `buzz-harness`) refreshes
the store's login once less than 3 days are left and hands it to every Codex
agent; Codex re-reads its login from disk before refreshing, so agents never
refresh it themselves. `sudo buzz-agents refresh-logins --force` refreshes
now. buzz-acp asks codex-acp 2.x for ACP v1 (it refuses buzz-acp's draft
v2). New agents get Full access (`agent-full-access`, the one mode that
never asks) and High effort.

### Folders

An agent reaches a Folder only when it is in the Folder's channel, as the
relay decides for repositories: it reads and writes, but only reads when it is
there for viewing only or the channel is archived. `buzz-agents folder-access` (root,
`buzz-folder-access.timer`, every 10 seconds) reads the channels' members
from the relay database and, for each Folder where they or their roles changed, gives
its folders and files an ACL naming those agents' Unix users, with a default
ACL so what is made inside inherits it; other agents get "permission
denied". The collector's minute run walks every Folder from the same list,
for files moved in with another ACL and ownership. The Folders' group (`buzz-folders`) holds
only the admin user and the folder server. ACLs are never restored from a
backup (they hold user numbers); the restore job grants them again. Deleting
an agent takes its user number out of every ACL first.

## Use

```sh
buzz-agents status            # state, uptime, restarts, memory, last exit
buzz-agents restart mage      # or --all, or --changed
journalctl -u buzz-agent@mage -f
systemctl start buzz-agents.target   # or stop
```

In chat, the owner can send an agent buzz-acp's own commands, mentioning
it in the conversation: `@opus !rotate` starts that conversation's next turn
in a fresh session, `@opus !cancel` stops its running turn, and `/compact`
passes through to the harness.

### In the web app

**New agent** (Agents → New agent → Server agent) lists the server's
harnesses under Provider with their state; a ready one is asked what it
offers ("Fetching models…") and shows Model, Effort and Mode, with its
preferred picks (Claude: High, Auto). Create makes the key, the
`[[agent]]`, its user, home and unit, then the web app adds it to Agents
(the owner's attestation), which starts it. Settings → Server agents adds one
the server has that isn't in Agents.

On its profile: **Stop/Start**, **Restart**, **Disable** (off on the server
until enabled, and its identity archived so nothing offers it; it stays in
its channels) and the Runtime tab (model, effort, mode, about and memory,
asked of the harness live; saving restarts it). Renaming it renames it on
the server. **Delete** archives its identity and deletes it from the server:
its entry, settings, instructions, workspace, and its user, home and key
unless another community's agent has the key.

The API, for reference (Host = the community): `GET /server-agents/harnesses`,
`GET /server-agents/harnesses/<id>/offer[?model=]`; under
`/server-agents/agents`: `GET` lists, `POST` creates `{name, harness, model,
mode, effort}`, `POST <pubkey>/activate {auth}`, `<pubkey>/edit {model, mode,
displayName, about, memoryMax}`, `<pubkey>/delete`, `<pubkey>/disable`,
`<pubkey>/enable`, `<pubkey>/start`, `<pubkey>/stop`, `<pubkey>/restart`,
`<pubkey>/instructions {instructions}`, `<pubkey>/settings`; `GET
<pubkey>/instructions`, `GET <pubkey>/runtime` (unit state and setup),
`<pubkey>/log?lines=N` (journal tail, at most 1000). These are the owner's.
`GET /server-agents/directory` is for every member except guests: the agents
in use, each with its harness and model, its owner and who can use it. The
dashboard's routes are listed in `src/dashboard/api.rs`. Cancelling a turn isn't here: the web
app sends buzz-acp an owner-signed `cancel_turn` observer frame over the
relay.
