# buzz-agents

Runs Buzz agents on a Linux server: one `buzz-acp` per configured agent
(Claude Code, Codex, mage-agent, imagine-agent, or any ACP command), each its
own systemd unit, `buzz-agent@<name>`.

Agents work only inside Buzz: the relay and what it stores (messages, facts,
canvas, memory, workflows, repos), plus the internet. Nothing else on the
host. An agent that should reach more runs outside Buzz.

- **One Unix user per key**, `buzz-<key>` (`opus.key` → `buzz-opus`), with its
  home in `/var/lib/buzz-agents/buzz-<key>`. The same identity in two
  communities is one user: the key already reaches both on the relay.
- **Sandboxed units:** the host is read-only, `/home` and WSL's Windows drives
  are hidden, `/tmp` and other processes are private, no privilege gain, no
  cloud metadata address. Only the agent's own home is writable.
- **Keys** live in `/etc/buzz-agents/secrets`, which agents can't read; each
  unit gets only its own as a systemd credential. **Harness sign-ins** (the
  Claude token, grok's `auth.json`, mage's and imagine's `config.ini`) live
  in the agent's home, since the programs rewrite theirs.
- **Restarts** are systemd's (`Restart=on-failure`, backing off to 5 min);
  **memory** ceilings are `MemoryMax=` from `memory_max`; **logs** are each
  unit's journal: `journalctl -u buzz-agent@opus -f`.
- **Admins** are the `buzz-agents-admin` group: they install, configure,
  read agent homes and restart agents without sudo. Agents aren't in it.
- **Status** from the shell (`buzz-agents status`), or per agent in the web
  app's Runtime tab (Stop/Start, Restart, its harness log, and the
  settings the owner changes there).
- **Effort levels:** each start, `run` asks the harness which effort levels
  its model offers (`buzz-acp models --json --model`, once per model and
  buzz-acp build, cached in the workspace) and prints them to the journal
  (`buzz-agents capabilities {json}`), where the API reads them for the web
  app's Effort picker.
- **The web app** (buzz-web's Server agents plugin) lists the agents in
  Agents as their owner's, through `buzz-agents api`: a unit as its own
  user, `buzz-agents-api`, with no key. It answers only requests the owner
  signed (NIP-98), keeps the owner's attestation of each key (NIP-OA),
  restarts agents through polkit and reads their journals (group
  `systemd-journal`) for the agent's Runtime tab. An attested agent carries
  it as `BUZZ_AUTH_TAG` and in its profile.
- **The owner's Dashboard** (buzz-web's dashboard plugin): a root timer,
  `buzz-admin-collect.timer`, runs `buzz-agents collect` every minute into
  `/run/buzz-admin/stats.json` (the machine, the relay database through a
  read-only role `buzz_dashboard`, disk use, backups), and the API
  answers `/server-admin/` from it. The community's owner is the relay
  database's (`relay_members` role `owner`), for these routes and the
  agents' alike; agents.toml's `owner` counts only while the collector has
  nothing fresh. Downloads and restores run as root in
  `buzz-admin-job.service`, which the API starts. The nightly backup is a
  system timer, `buzz-backup.timer`, as the admin user; the dashboard's
  switch skips it while `/var/lib/buzz-admin/backups-off` is there.
- **Activity:** each agent streams its session (tool calls, thinking,
  replies) to the owner over the relay, encrypted to them
  (`BUZZ_ACP_RELAY_OBSERVER`, on by default; `env` can set it to `false`).
  The web app shows it live in the agent's Activity tab. Nothing is stored.

## Layout

| Path | Owner, mode | Holds |
|---|---|---|
| `/opt/buzz-agents/bin` | root:admins `2775` | `buzz-agents`, `buzz-acp`, `buzz`, `git-credential-nostr`, `mage-agent`, `imagine-agent` |
| `/opt/buzz-agents/node`, `/opt/buzz-agents/claude` | admins | Node, and one copy of the Claude adapter with Claude Code |
| `/etc/buzz-agents/agents.toml` | root:admins `664` | the config (no secrets) |
| `/etc/buzz-agents/secrets/` | root:admins `2770` | Nostr keys, `640` |
| `/etc/buzz-agents/updated` | admins | when `install.sh` last replaced what each agent runs |
| `/etc/buzz-agents/auth/` | buzz-agents-api:admins `2775` | public: each key's public key (`<key>.pub`, from install), the owner's attestation (`<key>.tag`), and `<agent>.removed` for an agent deleted in the web app |
| `/etc/buzz-agents/instructions/` | buzz-agents-api:admins `2775` | each agent's instructions from the web app (`<agent>.md`, written by the API); `run` passes them to buzz-acp as `BUZZ_ACP_SYSTEM_PROMPT`, replacing any in `env`. Also its settings from the web app (`<agent>.settings.json`): who can send instructions, conversation context, parallel turns and effort, which `run` passes over `env` and `effort` |
| `/run/buzz-agents-api/api.sock` | root `0660` | the API's socket (`buzz-agents-api.socket`), mounted into Caddy (`/server-agents/*`, `/server-admin/*`) |
| `/run/buzz-admin/` | root:buzz-agents-api `0750` | the dashboard's metrics (`stats.json`), a job's progress (`job-status.json`) and a download's pipe |
| `/var/lib/buzz-admin/` | buzz-agents-api `0755` | the backup switch (`backups-off`) and the job the API asked for (`job.json`) |
| `/var/cache/buzz-admin/` | root `0700` | the collector's own state (CPU samples, slower figures) |
| `/var/lib/buzz-agents/buzz-<key>/` | the agent:admins `2770` | its workspaces (`workspaces/<name>`), harness state, skills and sign-ins; mage's and imagine's binary with their files in `mage/`, `imagine/`; grok in `.grok/` |

Agents' files are group-readable and writable (`UMask=0007`), so admins can
look at and clean up what agents leave; other agents can't.

## Install

1. Build and set up the system side, as root, once (again after adding an
   agent with a new key, or when the unit layout changes):

   ```sh
   cargo build --release
   sudo target/release/buzz-agents --config agents.toml install
   ```

   It creates the admin group (and adds you, from `SUDO_USER`), one user per
   key with its home, `/opt/buzz-agents`, `/etc/buzz-agents` (copying
   `agents.toml` there the first time), the unit template
   `buzz-agent@.service` with a drop-in per agent (user, home, key,
   `MemoryMax`), `buzz-agents.target`, the API's units, and a polkit rule
   letting admins and the API start, stop and restart these units. Log in again so the group applies.
2. Install the binaries, as an admin, no sudo; run it again to update:

   ```sh
   scripts/install.sh
   ```

   It builds from the sibling checkouts in `~/src` (see the script's header):
   the `buzz-*` crates from the sumit-m/buzz checkout, mage and imagine and
   their agents; downloads Node from nodejs.org (checked against its
   checksums); and installs `@agentclientprotocol/claude-agent-acp` 0.63.0
   (0.112 fails ACP `initialize` with the current buzz-acp) with its Claude
   Code raised by npm `overrides` to 2.1.332: the 2.1.220 it bundles breaks
   auto mode on Sonnet. A binary is replaced only when it differs; the
   agents it affects are recorded and restarted (`restart --changed`).
3. Put the keys and sign-ins in place (below), then
   `systemctl start buzz-agents.target`.

## Configure

Start from [agents.example.toml](agents.example.toml), installed as
`/etc/buzz-agents/agents.toml`. For each agent:

1. Make its key: `buzz-agents keygen opus.key` prints the public key. The key
   names the Unix user, so keep it a short lowercase name.
2. Add that key to the relay (`buzz-admin add-member --pubkey <hex>`) and to
   the channels it serves.
3. Sign its harness in, once, as the agent's user where it needs one:
   - Claude Code: `claude setup-token`, saved as `claude-token` (`640`) in
     the home of each agent that uses it.
   - Codex: `sudo -u buzz-codex -H codex login`.
   - mage: its `config.ini` in `~buzz-mage/mage/`.
   - imagine: `sudo -u buzz-imagine -H ~buzz-imagine/imagine/imagine login --no-browser --manual-paste`.
   - Grok: see below.
4. `buzz-agents check` reads every key and sign-in and finds every command
   without starting anything.

Each time an agent's unit starts it publishes the agent's profile (kind 0)
on its relay: `name` and `display_name` (the agent's `display_name`, else its
`name`), `about` (its `about`, else a line naming the harness and model) and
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
separate entries with the same `key`, each its own unit with its own sessions,
parallelism and workspace, under the same user; `display_name` keeps the name
people see the same (`name` must be unique in the config). Add the key as a
member of each community and of its channels. `buzz-agents community add
<relay>`, `community copy <relay> <agent...>` (same key and shown name, named
`<agent>-<first label of the host>`) and `community remove <relay>` (the
community and its agents) edit the config in place, keeping its comments.

Each unit reads the config when it starts: after editing it, restart the
agents it touches. A new agent or key also needs `sudo buzz-agents install`.

### Grok

The Grok Build CLI installs itself into the grok user's home and updates
itself (on a VPS, `buzz-server setup` installs it); sign it in there once:

```sh
sudo -u buzz-grok -H bash -c 'curl -fsSL https://x.ai/cli/install.sh | bash'
sudo -u buzz-grok -H /var/lib/buzz-agents/buzz-grok/.grok/bin/grok login --device-auth
```

It renews itself with a refresh token; xAI's 7-day limit likely applies only
when it goes unused. Use its own sign-in, not a copy of yours: two copies of
a refreshing sign-in can invalidate each other.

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

Settings → Server agents lists the agents running for the community you're
in; **Add** puts one in Agents as yours, so New message can start a DM with
it. Adding signs your attestation of its key in the browser and hands it to
the API, which keeps it and restarts that key's agents to carry it. One key
in two communities is added once in each (the attestation is shared).

Names and pictures stay in `agents.toml`. **Delete** in Agents takes the
agent out of every channel and archives it in that community, and stops it on
the server, where it stays off (`/etc/buzz-agents/auth/<agent>.removed`)
until it's added again; its key, home and config stay. Adding it again
unarchives it; add it back to its channels by hand.

The API, for reference (`/server-agents/agents`, Host = the community):
`GET` lists, `POST <pubkey>/activate {auth}`, `<pubkey>/profile
{name,picture}`, `<pubkey>/remove`, `<pubkey>/start`, `<pubkey>/stop`,
`<pubkey>/restart`, `<pubkey>/instructions {instructions}` (keeps them and
restarts the agent if it runs); `GET <pubkey>/instructions`, `GET
<pubkey>/runtime` (unit state and setup), `<pubkey>/log?lines=N` (journal
tail, at most 1000). The dashboard's routes are listed in
`src/dashboard/api.rs`. Cancelling a turn isn't here: the web app sends
buzz-acp an owner-signed `cancel_turn` observer frame over the relay.
