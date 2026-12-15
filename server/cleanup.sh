#!/usr/bin/env bash
# Weekly cleanup of what the agents leave behind (see the spec's Storage
# growth table), in each agent's home under HOMES (an admin reads and writes
# them through the buzz-agents-admin group):
#   - build output (`target/`, `.next/`, `dist/` under a Cargo or package
#     project) in workspaces untouched for IDLE_DAYS;
#   - repository checkouts in `REPOS/` untouched for IDLE_DAYS, unless they
#     hold uncommitted, stashed or unpushed work (listed as kept); an agent
#     clones again when it next needs one;
#   - Claude Code and Codex session logs older than LOG_DAYS;
#   - cargo downloads unused for 30 days;
#   - apt's downloaded packages (`apt-get clean`), where sudo needs no
#     password, as on a server set up by buzz-server.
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

# Prints why a checkout in home $2 can't go: work that exists nowhere else.
# Git runs as the home's owner: a repository's config can run commands, and
# an agent's must never run as the admin. Not possible here, it stays.
unsaved() {
  local owner git
  owner="$(stat -c %u "$2")"
  if [[ "$owner" == "$(id -u)" ]]; then
    git=(git)
  elif sudo -n -u "#$owner" true 2>/dev/null; then
    git=(sudo -n -u "#$owner" -- git)
  else
    echo "cannot be checked as its owner"
    return 0
  fi
  git+=(--no-optional-locks -C "$1")
  "${git[@]}" rev-parse --git-dir >/dev/null 2>&1 || { echo "not a git checkout"; return 0; }
  [[ -z "$("${git[@]}" status --porcelain 2>&1)" ]] || { echo "uncommitted changes"; return 0; }
  [[ -z "$("${git[@]}" stash list 2>&1)" ]] || { echo "stashed changes"; return 0; }
  [[ -z "$("${git[@]}" rev-list --branches --not --remotes -1 2>&1)" ]] || { echo "unpushed commits"; return 0; }
  return 1
}

# HOMES itself can't be listed (0751): the agent users' passwd entries name
# the homes in it.
homes() {
  if [[ -r "$HOMES" ]]; then
    for home in "$HOMES"/*/; do echo "${home%/}"; done
  else
    getent passwd | cut -d: -f6 | grep -F "$HOMES/"
  fi
}

for home in $(homes); do
  [[ -d "$home" ]] || continue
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
  for repos in "$workspaces"/*/REPOS "$home/.buzz/REPOS"; do
    [[ -d "$repos" && ! -L "$repos" ]] || continue
    [[ "$(realpath -e "$repos")" == "$(realpath -e "$home")"/* ]] || continue
    for checkout in "$repos"/*/; do
      checkout="${checkout%/}"
      [[ -L "$checkout" ]] && continue
      idle_project "$checkout" || continue
      if reason="$(unsaved "$checkout" "$home")"; then
        echo "keep $checkout: $reason"
      else
        remove "$checkout"
      fi
    done
  done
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
if ((dry)); then
  echo "apt-get clean (dry run: skipped)"
elif sudo -n true 2>/dev/null; then
  sudo -n apt-get clean && echo "apt-get clean"
fi
echo "cleanup done"
