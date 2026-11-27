# buzz-agents

Runs Buzz agents on a Linux server: one `buzz-acp` per configured agent
(Claude Code, Codex, mage-agent, imagine-agent, or any ACP command), kept
running by one supervisor under systemd.

- **Restarts** a crashed agent with backoff (1 s doubling to 5 min; a run of
  2 minutes resets it), and kills whatever its process tree left behind.
- **Memory limits per agent.** With `Delegate=yes` the supervisor owns its
  cgroup and puts each agent in its own leaf with `memory.max` (and no swap).
  Over the limit the kernel kills the biggest process in that agent, normally
  the runaway build, so the agent itself lives to report it. The unit's
  `MemoryMax` caps all agents together.
- **Logs** go to journald, each line prefixed with `[agent]`:
  `journalctl --user -u buzz-agents -f`.
- **Secrets** are files only the service user can read (mode 600 is
  enforced), or systemd credentials. The config holds none. Each agent gets
  only its own key and secrets; the rest of the environment is set
  explicitly.
- **Status** from the shell (`buzz-agents status`) or in chat, from an
  optional status identity that answers the owner's mentions.

## Install or update

```sh
scripts/install.sh
```

Builds and installs, from the sibling checkouts in `~/src` (see the script's
header for the variables):

- `~/.local/lib/buzz-agents/bin/`: `buzz-agents`, `buzz-acp`, `buzz`,
  `git-credential-nostr`, `mage-agent`, `mage`, `imagine-agent`;
- `~/.local/lib/buzz-agents/node/`: the Claude adapter,
  `@agentclientprotocol/claude-agent-acp`, pinned to 0.63.0 (0.112 fails ACP
  `initialize` with the current buzz-acp), with its Claude Code raised by npm
  `overrides` to `CLAUDE_CODE_SDK_VERSION` (0.3.332, Claude Code 2.1.332): the
  2.1.220 it bundles breaks auto mode on Sonnet. One copy serves every Claude
  agent; after it changes, restart them;
- `~/.config/buzz-agents/imagine/`: `imagine` with its ini files (it keeps its
  sign-in, `config.ini`, beside the exe);
- `~/.grok/`: the Grok Build CLI for the grok agent, from xAI's installer
  (`curl -fsSL https://x.ai/cli/install.sh | bash`), only when it's missing;
  it updates itself. Skip it with `--no-grok`. The installer adds
  `~/.grok/bin` to `PATH` in `~/.bashrc`, so `grok` works in a new terminal;
  the agents use the full path and need no restart for it.

A binary is replaced only when it differs, so running the script again is the
update: afterwards it runs `buzz-agents restart --changed`, which restarts only
the agents whose `buzz-acp`, harness command or `watch` files changed. When
`buzz-agents` itself changes, restart the service.

The `buzz-*` crates come from the sumit-m/buzz checkout (`BUZZ_SRC`), whose
buzz-acp trusts the system certificate store and `SSL_CERT_FILE`.

## Configure

Copy [agents.example.toml](agents.example.toml) to
`~/.config/buzz-agents/agents.toml`. For each agent:

1. Make its key: `buzz-agents keygen claude.key` prints the public key.
2. Add that key to the relay (`buzz-admin add-member --pubkey <hex>`) and to
   the channels it serves.
3. Sign its harness in, once:
   - Claude Code: `claude setup-token`, saved to `secrets/claude-token`.
   - Codex: `codex login`.
   - mage: its `config.ini` in `MAGE_HOME`.
   - imagine: `~/.config/buzz-agents/imagine/imagine login --no-browser`.
   - Grok: `~/.grok/bin/grok login --device-auth`. It renews itself with a
     refresh token; xAI's 7-day limit likely applies only when it goes unused.
4. `buzz-agents check` reads every key and secret without starting anything.

At start the supervisor publishes each agent's profile (kind 0) on its
relay: `name` and `display_name` (the agent's `display_name`, else its
`name`), `about` (its
`about`, else a line naming the harness and model) and `is_agent`. Clients
find an agent by that name when mentioning it and show it as an agent; no
desktop client makes the profile for a server agent. The same name goes to
the agent as `BUZZ_ACP_DISPLAY_NAME`, which harnesses strip from prompts
(`@mage …`) and buzz-acp signs git commits with.

Coding agents need a permission mode that never asks (`auto` or
`bypassPermissions`). Buzz has no one to answer a prompt, so any mode that
asks turns tool calls into refusals and the agent goes silent.

Each Claude agent's effort is Claude Code's `effortLevel`, set in
`<workspace>/.claude/settings.json` (for example `{"effortLevel": "high"}`).

An agent works in the config's `relay` unless it names its own: `relay =
"wss://…"` puts it in another community. One identity can serve several
communities as separate entries with the same `key`, each its own buzz-acp
with its own sessions, parallelism and workspace; `display_name` keeps the
name people see the same (`name` must be unique in the config). Add the key
as a member of each community and of its channels.

The supervisor reads the config only when it starts: after editing it,
restart the service (`buzz-agents restart` reuses the loaded config).

## Run under systemd

User unit, for one person's machine or server:

```sh
install -m 644 systemd/user/buzz-agents.service ~/.config/systemd/user/
systemctl --user daemon-reload
systemctl --user enable --now buzz-agents
loginctl enable-linger "$USER"      # keep running with no one logged in
```

[systemd/system/buzz-agents.service](systemd/system/buzz-agents.service) is
the same unit for a dedicated `buzz-agents` user on a server.

## Use

```sh
buzz-agents status            # state, uptime, restarts, memory, last exit
buzz-agents restart mage      # or --all, or --changed
```

In chat, the owner mentions the status identity: `@agents` (status),
`@agents restart claude`, `@agents restart changed`, `@agents help`.
