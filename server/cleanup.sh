#!/usr/bin/env bash
# Weekly cleanup of what the agents leave behind (see the spec's Storage
# growth table), in each agent's home under HOMES (an admin reads and writes
# them through the buzz-agents-admin group):
#   - build output (`target/`, `.next/`, `dist/` under a Cargo or package
#     project) in workspaces untouched for IDLE_DAYS;
#   - Claude Code and Codex session logs older than LOG_DAYS;
#   - cargo downloads unused for 30 days.
#
#   server/cleanup.sh [--dry-run]
set -euo pipefail
HOMES="${HOMES:-/var/lib/buzz-agents}"
IDLE_DAYS="${IDLE_DAYS:-7}"
LOG_DAYS="${LOG_DAYS:-30}"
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

for home in "$HOMES"/*/; do
  home="${home%/}"
  workspaces="$home/workspaces"
  if [[ -d "$workspaces" ]]; then
    while IFS= read -r -d '' manifest; do
      project="$(dirname "$manifest")"
      idle_project "$project" || continue
      for build in target .next dist; do
        [[ -d "$project/$build" ]] && remove "$project/$build"
      done
    done < <(find "$workspaces" \( -name node_modules -o -name target -o -name .git \) -prune \
      -o \( -name Cargo.toml -o -name package.json \) -type f -print0)
  fi
  # Claude Code keeps one folder per working directory under ~/.claude/projects.
  for logs in "$home/.claude/projects" "$home/.codex/sessions"; do
    [[ -d "$logs" ]] || continue
    while IFS= read -r -d '' log; do
      remove "$log"
    done < <(find "$logs" -type f -name '*.jsonl' -mtime "+$LOG_DAYS" -print0)
  done
  if [[ -d "$home/.cargo/registry/cache" ]]; then
    find "$home/.cargo/registry/cache" -type f -name '*.crate' -atime +30 -print0 |
      while IFS= read -r -d '' crate; do remove "$crate"; done
  fi
done
echo "cleanup done"
