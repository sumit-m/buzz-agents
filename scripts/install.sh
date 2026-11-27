#!/usr/bin/env bash
# Builds and installs buzz-agents and the agent tools, then restarts the
# agents whose binaries changed. Run it again to update.
#
#   scripts/install.sh [--no-build] [--no-restart] [--no-grok]
#
# Sources (override with the variables):
#   BUZZ_SRC           sumit-m/buzz checkout (buzz-acp, buzz, git-credential-nostr)
#   MAGE_AGENT_SRC     mage-agent checkout
#   MAGE_CLI_SRC       mage CLI checkout
#   IMAGINE_AGENT_SRC  grok-imagine-agent checkout
#   IMAGINE_CLI_SRC    grok-imagine-cli checkout
# Layout:
#   PREFIX   ($HOME/.local/lib/buzz-agents)  bin/ and node/ (the Claude adapter)
#   CONFIG   ($HOME/.config/buzz-agents)     agents.toml, secrets/, mage/, imagine/
#
# The Grok CLI comes from xAI's installer into ~/.grok, once; it updates itself.
#
# A binary is replaced only when its contents differ, by rename, so running
# agents keep their old copy until restarted and `restart --changed` restarts
# exactly the agents that were updated.
set -euo pipefail

here="$(cd "$(dirname "$0")/.." && pwd)"
src="${SRC:-$HOME/src}"
BUZZ_SRC="${BUZZ_SRC:-$src/buzz-relay-build}"
MAGE_AGENT_SRC="${MAGE_AGENT_SRC:-$src/mage-agent}"
MAGE_CLI_SRC="${MAGE_CLI_SRC:-$src/mage-cli}"
IMAGINE_AGENT_SRC="${IMAGINE_AGENT_SRC:-$src/grok-imagine-agent}"
IMAGINE_CLI_SRC="${IMAGINE_CLI_SRC:-$src/grok-imagine-cli}"
PREFIX="${PREFIX:-$HOME/.local/lib/buzz-agents}"
CONFIG="${CONFIG:-$HOME/.config/buzz-agents}"
CLAUDE_ACP_VERSION="${CLAUDE_ACP_VERSION:-0.63.0}"
# The adapter's SDK pins an older Claude Code (0.3.220 = Claude Code 2.1.220),
# whose auto mode fails on Sonnet; npm overrides raise it, one copy for all.
CLAUDE_CODE_SDK_VERSION="${CLAUDE_CODE_SDK_VERSION:-0.3.332}"

build=1 restart=1 grok=1
for arg in "$@"; do
  case "$arg" in
    --no-build) build=0 ;;
    --no-restart) restart=0 ;;
    --no-grok) grok=0 ;;
    *) echo "unknown option $arg" >&2; exit 1 ;;
  esac
done

changed=()

# put <source> <dest> [mode]: install when the contents differ.
put() {
  local from="$1" to="$2" mode="${3:-755}"
  [[ -f "$from" ]] || { echo "missing $from" >&2; exit 1; }
  if [[ -f "$to" ]] && cmp -s "$from" "$to"; then return; fi
  install -D -m "$mode" "$from" "$to.new"
  mv -f "$to.new" "$to"
  changed+=("$to")
}

# seed <source> <dest>: copy only if the destination is missing (user-edited files).
seed() {
  [[ -f "$2" ]] || { install -D -m 644 "$1" "$2"; echo "seeded $2"; }
}

cargo_build() {
  [[ $build == 1 ]] || return 0
  echo "building $1"
  (cd "$1" && cargo build --release --quiet ${2:+-p "$2"})
}

umask 077
mkdir -p "$PREFIX/bin" "$CONFIG/secrets" "$CONFIG/mage" "$CONFIG/imagine"
chmod 700 "$CONFIG" "$CONFIG/secrets" "$CONFIG/mage" "$CONFIG/imagine"

cargo_build "$here"
put "$here/target/release/buzz-agents" "$PREFIX/bin/buzz-agents"

if [[ $build == 1 ]]; then
  echo "building $BUZZ_SRC (buzz-acp, buzz, git-credential-nostr)"
  (cd "$BUZZ_SRC" && cargo build --release --quiet -p buzz-acp -p buzz-cli -p git-credential-nostr)
fi
for b in buzz-acp buzz git-credential-nostr; do
  put "$BUZZ_SRC/target/release/$b" "$PREFIX/bin/$b"
done

if [[ -d "$MAGE_AGENT_SRC" ]]; then
  cargo_build "$MAGE_AGENT_SRC"
  cargo_build "$MAGE_CLI_SRC"
  put "$MAGE_AGENT_SRC/target/release/mage-agent" "$PREFIX/bin/mage-agent"
  put "$MAGE_CLI_SRC/target/release/mage" "$PREFIX/bin/mage"
fi

if [[ -d "$IMAGINE_AGENT_SRC" ]]; then
  cargo_build "$IMAGINE_AGENT_SRC"
  cargo_build "$IMAGINE_CLI_SRC"
  put "$IMAGINE_AGENT_SRC/target/release/imagine-agent" "$PREFIX/bin/imagine-agent"
  # imagine keeps config.ini (its sign-in) and its ini files beside the exe.
  put "$IMAGINE_CLI_SRC/target/release/imagine" "$CONFIG/imagine/imagine"
  seed "$IMAGINE_CLI_SRC/models.ini" "$CONFIG/imagine/models.ini"
  seed "$IMAGINE_CLI_SRC/presets.ini" "$CONFIG/imagine/presets.ini"
fi

node_modules="$PREFIX/node/node_modules"
version_of() { grep -oP '"version":\s*"\K[^"]+' "$1/package.json" 2>/dev/null || true; }
have_acp="$(version_of "$node_modules/@agentclientprotocol/claude-agent-acp")"
have_cli="$(version_of "$(ls -d "$node_modules"/@anthropic-ai/claude-agent-sdk-*-* 2>/dev/null | head -1)")"
if [[ "$have_acp" != "$CLAUDE_ACP_VERSION" || "$have_cli" != "$CLAUDE_CODE_SDK_VERSION" ]]; then
  echo "installing claude-agent-acp $CLAUDE_ACP_VERSION, Claude Code SDK $CLAUDE_CODE_SDK_VERSION"
  mkdir -p "$PREFIX/node"
  overrides=""
  for platform in linux-x64 linux-arm64 linux-x64-musl linux-arm64-musl; do
    overrides+="${overrides:+,}\"@anthropic-ai/claude-agent-sdk-$platform\":\"$CLAUDE_CODE_SDK_VERSION\""
  done
  printf '{"name":"buzz-agents-node","private":true,"dependencies":{"@agentclientprotocol/claude-agent-acp":"%s"},"overrides":{%s}}\n' \
    "$CLAUDE_ACP_VERSION" "$overrides" > "$PREFIX/node/package.json"
  # Node gives each address 250 ms by default, too little on a slow link.
  (cd "$PREFIX/node" &&
    NODE_OPTIONS="${NODE_OPTIONS:-} --network-family-autoselection-attempt-timeout=3000" \
      npm install --no-fund --no-audit)
  changed+=("claude-agent-acp $CLAUDE_ACP_VERSION, Claude Code SDK $CLAUDE_CODE_SDK_VERSION")
  echo "Claude Code changed: restart the Claude agents (buzz-agents restart <name>)"
fi

# The grok agent's CLI. Signing in stays a one-time manual step.
if [[ $grok == 1 && ! -x "$HOME/.grok/bin/grok" ]]; then
  echo "installing the Grok CLI"
  curl -fsSL https://x.ai/cli/install.sh | bash
  changed+=("grok CLI")
  echo "sign the Grok CLI in once: ~/.grok/bin/grok login --device-auth"
fi

if ((${#changed[@]})); then
  printf 'updated %s\n' "${changed[@]}"
  if [[ " ${changed[*]} " == *"/bin/buzz-agents "* ]]; then
    echo "buzz-agents itself changed: restart the service to use it (this restarts every agent)"
  fi
else
  echo "everything up to date"
fi

if [[ $restart == 1 && -f "$CONFIG/agents.toml" ]]; then
  if "$PREFIX/bin/buzz-agents" --config "$CONFIG/agents.toml" status >/dev/null 2>&1; then
    "$PREFIX/bin/buzz-agents" --config "$CONFIG/agents.toml" restart --changed
  fi
fi
