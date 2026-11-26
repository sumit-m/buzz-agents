#!/usr/bin/env bash
# Weekly cleanup of what the agents leave behind (see the spec's Storage
# growth table). Only agent-owned paths are touched by default:
#   - build output (`target/`, `.next/`, `dist/` under a Cargo or package
#     project) in agent workspaces untouched for IDLE_DAYS;
#   - Claude Code session logs for the agent workspaces older than LOG_DAYS.
# With SHARED_CACHES=1 (a server where the agents' user owns them) it also
# prunes the pnpm store, old cargo downloads and old Codex sessions; leave it
# off on a machine where a person builds with the same caches.
#
#   server/cleanup.sh [--dry-run]
set -euo pipefail
WORKSPACES="${WORKSPACES:-$HOME/.local/state/buzz-agents}"
IDLE_DAYS="${IDLE_DAYS:-7}"
LOG_DAYS="${LOG_DAYS:-30}"
SHARED_CACHES="${SHARED_CACHES:-0}"
dry=0
[[ "${1:-}" == "--dry-run" ]] && dry=1

remove() {
  local path="$1"
  echo "remove $(du -sh "$path" 2>/dev/null | cut -f1) $path"
  ((dry)) || rm -rf -- "$path"
}

# A build folder is idle when nothing in its project changed for IDLE_DAYS.
idle_project() {
  [[ -z "$(find "$1" -path "$1/target" -prune -o -path "$1/node_modules" -prune \
    -o -type f -mtime "-$IDLE_DAYS" -print -quit 2>/dev/null)" ]]
}

if [[ -d "$WORKSPACES" ]]; then
  while IFS= read -r -d '' manifest; do
    project="$(dirname "$manifest")"
    idle_project "$project" || continue
    for build in target .next dist; do
      [[ -d "$project/$build" ]] && remove "$project/$build"
    done
  done < <(find "$WORKSPACES" \( -name node_modules -o -name target -o -name .git \) -prune \
    -o \( -name Cargo.toml -o -name package.json \) -type f -print0)
fi

# Claude Code keeps one folder per working directory under ~/.claude/projects,
# named after the path with / and . turned into -.
mangled="$(printf '%s' "$WORKSPACES" | tr '/.' '--')"
for dir in "$HOME/.claude/projects/$mangled"*; do
  [[ -d "$dir" ]] || continue
  while IFS= read -r -d '' log; do
    remove "$log"
  done < <(find "$dir" -type f -name '*.jsonl' -mtime "+$LOG_DAYS" -print0)
done

if [[ "$SHARED_CACHES" == 1 ]]; then
  command -v pnpm > /dev/null && { echo "pnpm store prune"; ((dry)) || pnpm store prune; }
  if [[ -d "$HOME/.cargo/registry/cache" ]]; then
    find "$HOME/.cargo/registry/cache" -type f -name '*.crate' -atime +30 -print0 |
      while IFS= read -r -d '' crate; do remove "$crate"; done
  fi
  if [[ -d "$HOME/.codex/sessions" ]]; then
    find "$HOME/.codex/sessions" -type f -mtime "+$LOG_DAYS" -print0 |
      while IFS= read -r -d '' log; do remove "$log"; done
  fi
fi
echo "cleanup done"
