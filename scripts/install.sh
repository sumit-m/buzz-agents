#!/usr/bin/env bash
# Builds and installs the agents' own binaries (buzz-agents, buzz-acp, buzz,
# buzz-tasks, git-credential-nostr, buzz-harness), then restarts the agents
# whose binaries changed. Run it again to update. No sudo: it runs as a member
# of buzz-agents-admin, after `sudo buzz-agents install` set up the users and
# folders (see README). The harnesses agents run on (Claude, Codex, Grok, OpenCode,
# mage, imagine, gpt-image) come from `sudo buzz-harness install|sign-in|update`.
#
#   scripts/install.sh [--no-build] [--no-restart]
#
# Sources (override with the variable):
#   BUZZ_SRC         sumit-m/buzz checkout (buzz-acp, buzz, git-credential-nostr)
#   BUZZ_TASKS_SRC   sumit-m/buzz-tasks checkout (buzz-tasks; tasks/build.mjs)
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
OPT=/opt/buzz-agents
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

all=0   # something every agent runs changed

mark() { all=1; }

# put <source> <dest> <all|none>: install when the contents differ, for all
# agents to restart, or none.
put() {
  local from="$1" to="$2" what="$3"
  [[ -f "$from" ]] || { echo "missing $from" >&2; exit 1; }
  if [[ -f "$to" ]] && cmp -s "$from" "$to"; then return; fi
  install -m 755 "$from" "$to.new"
  mv -f "$to.new" "$to"
  echo "updated $to"
  [[ "$what" == none ]] || mark
}

cargo_build() {
  [[ $build == 1 ]] || return 0
  echo "building $1"
  (cd "$1" && cargo build --release --quiet ${2:+-p "$2"})
}

cargo_build "$here"
api=0   # the API (Server agents, Dashboard) runs buzz-agents too
cmp -s "$here/target/release/buzz-agents" "$OPT/bin/buzz-agents" 2>/dev/null || api=1
put "$here/target/release/buzz-agents" "$OPT/bin/buzz-agents" all

if [[ $build == 1 ]]; then
  echo "building $BUZZ_SRC (buzz-acp, buzz, git-credential-nostr)"
  (cd "$BUZZ_SRC" && cargo build --release --quiet -p buzz-acp -p buzz-cli -p git-credential-nostr)
fi
for b in buzz-acp buzz git-credential-nostr; do
  put "$BUZZ_SRC/target/release/$b" "$OPT/bin/$b" all
done

if [[ $build == 1 ]]; then
  echo "building buzz-tasks"
  PATH="$OPT/node/bin:$PATH" BUZZ_TASKS_SRC="${BUZZ_TASKS_SRC:-$src/buzz-tasks}" node "$here/tasks/build.mjs"
fi
# Nothing to restart for these: buzz-tasks starts anew for each use, and root
# runs buzz-harness.
put "$here/target/release/buzz-tasks" "$OPT/bin/buzz-tasks" none
put "$here/scripts/buzz-harness" "$OPT/bin/buzz-harness" none

if [[ $api == 1 && $restart == 1 ]]; then
  systemctl try-restart buzz-agents-api.service && echo "restarted the API"
fi

if [[ $all == 1 ]]; then
  "$OPT/bin/buzz-agents" mark-updated --all
  if [[ $restart == 1 ]]; then
    "$OPT/bin/buzz-agents" restart --changed
  fi
else
  echo "everything up to date"
fi
