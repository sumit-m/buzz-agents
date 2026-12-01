#!/usr/bin/env bash
# Builds and installs the agents' binaries, then restarts the agents whose
# binaries changed. Run it again to update. No sudo: it runs as a member of
# buzz-agents-admin, after `sudo buzz-agents install` set up the users and
# folders (see README).
#
#   scripts/install.sh [--no-build] [--no-restart]
#
# Sources (override with the variables):
#   BUZZ_SRC           sumit-m/buzz checkout (buzz-acp, buzz, git-credential-nostr)
#   MAGE_AGENT_SRC     mage-agent checkout
#   MAGE_CLI_SRC       mage CLI checkout
#   IMAGINE_AGENT_SRC  grok-imagine-agent checkout
#   IMAGINE_CLI_SRC    grok-imagine-cli checkout
# Layout:
#   /opt/buzz-agents/bin      buzz-agents, buzz-acp, buzz, git-credential-nostr,
#                             mage-agent, imagine-agent (read-only to agents)
#   /opt/buzz-agents/node     Node, for the Claude adapter
#   /opt/buzz-agents/claude   the Claude adapter and Claude Code, one copy
#   HOMES/buzz-mage/mage      the mage CLI, beside the files it rewrites
#   HOMES/buzz-imagine/imagine  the imagine CLI, likewise
#
# The Grok CLI installs itself into the grok user's home (README: Grok).
#
# A binary is replaced only when its contents differ, by rename, so running
# agents keep their old copy until restarted; changed agents are recorded and
# `restart --changed` restarts exactly those.
set -euo pipefail

GROUP=buzz-agents-admin
if ! id -Gn | tr ' ' '\n' | grep -qx "$GROUP"; then
  if getent group "$GROUP" | cut -d: -f4 | tr ',' '\n' | grep -qx "$(id -un)"; then
    echo "install: you were added to $GROUP after this login; log in again so it applies" >&2
  else
    echo "install: $(id -un) is not in $GROUP; run \`sudo buzz-agents install\` first (README)" >&2
  fi
  exit 1
fi

here="$(cd "$(dirname "$0")/.." && pwd)"
src="${SRC:-$HOME/src}"
BUZZ_SRC="${BUZZ_SRC:-$src/buzz}"
MAGE_AGENT_SRC="${MAGE_AGENT_SRC:-$src/mage-agent}"
# A server has each CLI inside its agent's release (mage-agent/mage-cli);
# a dev machine has its own checkout.
MAGE_CLI_SRC="${MAGE_CLI_SRC:-$([[ -d "$MAGE_AGENT_SRC/mage-cli" ]] && echo "$MAGE_AGENT_SRC/mage-cli" || echo "$src/mage-cli")}"
IMAGINE_AGENT_SRC="${IMAGINE_AGENT_SRC:-$src/grok-imagine-agent}"
IMAGINE_CLI_SRC="${IMAGINE_CLI_SRC:-$([[ -d "$IMAGINE_AGENT_SRC/grok-imagine-cli" ]] && echo "$IMAGINE_AGENT_SRC/grok-imagine-cli" || echo "$src/grok-imagine-cli")}"
OPT=/opt/buzz-agents
HOMES="${HOMES:-/var/lib/buzz-agents}"
NODE_VERSION="${NODE_VERSION:-24.18.0}"
CLAUDE_ACP_VERSION="${CLAUDE_ACP_VERSION:-0.63.0}"
# The adapter's SDK pins an older Claude Code (0.3.220 = Claude Code 2.1.220),
# whose auto mode fails on Sonnet; npm overrides raise it.
CLAUDE_CODE_SDK_VERSION="${CLAUDE_CODE_SDK_VERSION:-0.3.332}"

build=1 restart=1
for arg in "$@"; do
  case "$arg" in
    --no-build) build=0 ;;
    --no-restart) restart=0 ;;
    *) echo "unknown option $arg" >&2; exit 1 ;;
  esac
done

# Group-writable for the other admins; agents aren't in the group.
umask 002
[[ -w "$OPT/bin" ]] || { echo "install: $OPT/bin isn't writable; run \`sudo buzz-agents install\`" >&2; exit 1; }

all=0          # something every agent runs changed
harnesses=()   # else, the harnesses whose agents changed

mark() { if [[ $1 == all ]]; then all=1; else harnesses+=("$1"); fi; }

# put <source> <dest> <all|harness>: install when the contents differ.
put() {
  local from="$1" to="$2" what="$3"
  [[ -f "$from" ]] || { echo "missing $from" >&2; exit 1; }
  if [[ -f "$to" ]] && cmp -s "$from" "$to"; then return; fi
  install -m 755 "$from" "$to.new"
  mv -f "$to.new" "$to"
  echo "updated $to"
  mark "$what"
}

# seed <source> <dest>: copy only if the destination is missing (edited files).
seed() {
  [[ -f "$2" ]] || { install -m 664 "$1" "$2"; echo "seeded $2"; }
}

cargo_build() {
  [[ $build == 1 ]] || return 0
  echo "building $1"
  (cd "$1" && cargo build --release --quiet ${2:+-p "$2"})
}

cargo_build "$here"
put "$here/target/release/buzz-agents" "$OPT/bin/buzz-agents" all

if [[ $build == 1 ]]; then
  echo "building $BUZZ_SRC (buzz-acp, buzz, git-credential-nostr)"
  (cd "$BUZZ_SRC" && cargo build --release --quiet -p buzz-acp -p buzz-cli -p git-credential-nostr)
fi
for b in buzz-acp buzz git-credential-nostr; do
  put "$BUZZ_SRC/target/release/$b" "$OPT/bin/$b" all
done

if [[ -d "$MAGE_AGENT_SRC" && -d "$HOMES/buzz-mage/mage" ]]; then
  cargo_build "$MAGE_AGENT_SRC"
  put "$MAGE_AGENT_SRC/target/release/mage-agent" "$OPT/bin/mage-agent" mage
  # Its CLI may be missing: the agent stays without it.
  if [[ -d "$MAGE_CLI_SRC" ]]; then
    cargo_build "$MAGE_CLI_SRC"
    put "$MAGE_CLI_SRC/target/release/mage" "$HOMES/buzz-mage/mage/mage" mage
    seed "$MAGE_CLI_SRC/models.ini" "$HOMES/buzz-mage/mage/models.ini"
    seed "$MAGE_CLI_SRC/presets.ini" "$HOMES/buzz-mage/mage/presets.ini"
  else
    echo "no $MAGE_CLI_SRC: the mage agent has no mage CLI"
  fi
fi

if [[ -d "$IMAGINE_AGENT_SRC" && -d "$HOMES/buzz-imagine/imagine" ]]; then
  cargo_build "$IMAGINE_AGENT_SRC"
  put "$IMAGINE_AGENT_SRC/target/release/imagine-agent" "$OPT/bin/imagine-agent" imagine
  # Its CLI may be missing: the agent stays without it.
  if [[ -d "$IMAGINE_CLI_SRC" ]]; then
    cargo_build "$IMAGINE_CLI_SRC"
    put "$IMAGINE_CLI_SRC/target/release/imagine" "$HOMES/buzz-imagine/imagine/imagine" imagine
    seed "$IMAGINE_CLI_SRC/models.ini" "$HOMES/buzz-imagine/imagine/models.ini"
    seed "$IMAGINE_CLI_SRC/presets.ini" "$HOMES/buzz-imagine/imagine/presets.ini"
  else
    echo "no $IMAGINE_CLI_SRC: the imagine agent has no imagine CLI"
  fi
fi

# Node for the Claude adapter, from nodejs.org, checked against its sums.
node="$OPT/node/bin/node"
if [[ "$("$node" --version 2>/dev/null)" != "v$NODE_VERSION" ]]; then
  case "$(uname -m)" in
    x86_64) arch=x64 ;;
    aarch64) arch=arm64 ;;
    *) echo "install: no Node build for $(uname -m)" >&2; exit 1 ;;
  esac
  name="node-v$NODE_VERSION-linux-$arch.tar.xz"
  tmp="$(mktemp -d)"
  echo "installing Node $NODE_VERSION"
  curl -fsSL -o "$tmp/$name" "https://nodejs.org/dist/v$NODE_VERSION/$name"
  curl -fsSL -o "$tmp/SHASUMS256.txt" "https://nodejs.org/dist/v$NODE_VERSION/SHASUMS256.txt"
  (cd "$tmp" && grep " $name\$" SHASUMS256.txt | sha256sum -c --quiet)
  mkdir -p "$tmp/node"
  tar -xJf "$tmp/$name" -C "$tmp/node" --strip-components=1
  rm -rf "$OPT/node.old"
  [[ -d "$OPT/node" ]] && mv "$OPT/node" "$OPT/node.old"
  mv "$tmp/node" "$OPT/node"
  rm -rf "$OPT/node.old" "$tmp"
  mark claude
fi

node_modules="$OPT/claude/node_modules"
version_of() { grep -oP '"version":\s*"\K[^"]+' "$1/package.json" 2>/dev/null || true; }
have_acp="$(version_of "$node_modules/@agentclientprotocol/claude-agent-acp")"
have_cli="$(version_of "$(ls -d "$node_modules"/@anthropic-ai/claude-agent-sdk-*-* 2>/dev/null | head -1)")"
if [[ "$have_acp" != "$CLAUDE_ACP_VERSION" || "$have_cli" != "$CLAUDE_CODE_SDK_VERSION" ]]; then
  echo "installing claude-agent-acp $CLAUDE_ACP_VERSION, Claude Code SDK $CLAUDE_CODE_SDK_VERSION"
  mkdir -p "$OPT/claude"
  overrides=""
  for platform in linux-x64 linux-arm64 linux-x64-musl linux-arm64-musl; do
    overrides+="${overrides:+,}\"@anthropic-ai/claude-agent-sdk-$platform\":\"$CLAUDE_CODE_SDK_VERSION\""
  done
  printf '{"name":"buzz-agents-claude","private":true,"dependencies":{"@agentclientprotocol/claude-agent-acp":"%s"},"overrides":{%s}}\n' \
    "$CLAUDE_ACP_VERSION" "$overrides" > "$OPT/claude/package.json"
  # Node gives each address 250 ms by default, too little on a slow link.
  (cd "$OPT/claude" &&
    PATH="$OPT/node/bin:$PATH" \
    NODE_OPTIONS="${NODE_OPTIONS:-} --network-family-autoselection-attempt-timeout=3000" \
      npm install --no-fund --no-audit --cache "$OPT/claude/.npm-cache")
  mark claude
fi

if [[ ! -x "$HOMES/buzz-grok/.grok/bin/grok" && -d "$HOMES/buzz-grok" ]]; then
  echo "the grok agent has no Grok CLI yet: see README (Grok) for the one-time install and sign-in"
fi

if [[ $all == 1 ]] || ((${#harnesses[@]})); then
  if [[ $all == 1 ]]; then
    "$OPT/bin/buzz-agents" mark-updated --all
  else
    "$OPT/bin/buzz-agents" mark-updated $(printf -- '--harness %s ' $(printf '%s\n' "${harnesses[@]}" | sort -u))
  fi
  if [[ $restart == 1 ]]; then
    "$OPT/bin/buzz-agents" restart --changed
  fi
else
  echo "everything up to date"
fi
