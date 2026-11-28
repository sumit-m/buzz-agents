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
- **Status** from the shell (`buzz-agents status`) or in chat, from an
  optional status identity (`@agents`), itself a unit as `buzz-status`.

## Layout

| Path | Owner, mode | Holds |
|---|---|---|
| `/opt/buzz-agents/bin` | root:admins `2775` | `buzz-agents`, `buzz-acp`, `buzz`, `git-credential-nostr`, `mage-agent`, `imagine-agent` |
| `/opt/buzz-agents/node`, `/opt/buzz-agents/claude` | admins | Node, and one copy of the Claude adapter with Claude Code |
| `/etc/buzz-agents/agents.toml` | root:admins `664` | the config (no secrets) |
| `/etc/buzz-agents/secrets/` | root:admins `2770` | Nostr keys, `640` |
| `/etc/buzz-agents/updated` | admins | when `install.sh` last replaced what each agent runs |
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
   `MemoryMax`), the status bot's unit, `buzz-agents.target`, and a polkit
   rule letting admins and the status bot start, stop and restart these
   units. Log in again so the group applies.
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
   - imagine: `sudo -u buzz-imagine -H ~buzz-imagine/imagine/imagine login --no-browser`.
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

An agent works in the config's `relay` unless it names its own: `relay =
"wss://…"` puts it in another community. One identity can serve several
communities as separate entries with the same `key`, each its own unit with
its own sessions, parallelism and workspace, under the same user;
`display_name` keeps the name people see the same (`name` must be unique in
the config). Add the key as a member of each community and of its channels.

Each unit reads the config when it starts: after editing it, restart the
agents it touches. A new agent or key also needs `sudo buzz-agents install`.

### Grok

The Grok Build CLI installs itself into the grok user's home and updates
itself; sign it in there once:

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

In chat, the owner mentions the status identity: `@agents` (status),
`@agents restart opus`, `@agents restart changed`, `@agents help`.
