#!/usr/bin/env bash
# Restores the Buzz server from a backup.sh snapshot. This REPLACES the
# stack's data (the relay database, media, git data, Caddy's certificates)
# and the Folders with their list.
#
#   server/restore.sh <snapshot> --yes [--config]
#
# <snapshot>: latest, a snapshot ID, or a UTC date (YYYY-MM-DD: that day's
# last snapshot); `server/restic.sh snapshots` lists them. The snapshot is
# restored to a folder beside the repository first, so a failed read leaves
# everything as it was.
#
# --config also puts back ~/.config/buzz-server and /etc/buzz-agents (for a
# new machine, after `sudo buzz-agents install`); without it the current
# config is kept. Files keep their owners' numeric IDs: on a new machine,
# make the admin user, the agents and buzz-repo-files first.
#
# Single files: server/restic.sh restore latest --include <path> --target out
#
# One backup or restore runs at a time; another waits up to an hour. A
# restore that finishes is recorded in BACKUP_DIR/last-restore.
set -euo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
# shellcheck source=restic.sh
. "$here/restic.sh"
up="$here/up.sh"
project=buzz-prod
folders=/srv/buzz-folders
folder_list=/var/lib/buzz-folders
config_dir="$(dirname "$env_file")"

# The stack's named volume; never let `docker run -v` make an empty one.
stack_volume() {
  local volume="${project}_buzz-$1-data"
  docker volume inspect "$volume" > /dev/null 2>&1 || {
    echo "volume $volume does not exist" >&2
    return 1
  }
  echo "$volume"
}

wanted="${1:?snapshot: latest, an ID or YYYY-MM-DD}"
shift
yes=0 config=0
for arg in "$@"; do
  case "$arg" in
    --yes) yes=1 ;;
    --config) config=1 ;;
    *) echo "unknown option $arg" >&2; exit 1 ;;
  esac
done
((yes)) || { echo "this replaces the stack's data; pass --yes" >&2; exit 1; }

exec 9> "$BACKUP_DIR/.lock"
flock -w 3600 9 || { echo "another backup or restore is still running" >&2; exit 1; }

snapshot="$wanted"
if [[ "$wanted" =~ ^[0-9]{4}-[0-9]{2}-[0-9]{2}$ ]]; then
  snapshot="$(restic_run -- snapshots --json --tag nightly |
    jq -r --arg day "$wanted" '[.[] | select(.time | startswith($day))] | last | .short_id // empty')"
  [[ -n "$snapshot" ]] || { echo "no snapshot on $wanted" >&2; exit 1; }
fi
echo "snapshot $snapshot"

# Read as root, so files keep their owners; removed the same way.
restored="$BACKUP_DIR/restore"
as_root() { docker run --rm -v "$restored:/restored" "$@"; }
clear_restored() {
  [[ -d "$restored" ]] || return 0
  as_root "$restic_image" sh -c 'rm -rf /restored/* /restored/.[!.]*'
  rmdir "$restored"
}
restic_image
clear_restored
mkdir -m 700 "$restored"
trap clear_restored EXIT
restic_run --root -v "$restored:/restored" -- --no-lock restore "$snapshot" --target /restored
[[ -s "$restored/staging/postgres.dump" ]] || {
  echo "snapshot $snapshot has no database dump" >&2
  exit 1
}

# put_back <path in the snapshot> <host path> [--replace]
put_back() {
  [[ -d "$restored$1" ]] || return 0
  local clear=""
  [[ "${3:-}" == --replace ]] && clear='find "$to" -mindepth 1 -delete;'
  as_root -v "$2:/to" -e from="/restored$1" -e to=/to "$restic_image" \
    sh -euc "$clear"' cp -a "$from/." "$to/"'
}

# put_files <path in the snapshot> <host path>: its files only, into the
# folders already there, which keep their owners and modes.
put_files() {
  [[ -d "$restored$1" ]] || return 0
  as_root -v "$2:/to" -e from="/restored$1" "$restic_image" sh -euc '
    cd "$from"
    find . -type f | while IFS= read -r file; do cp -p "$file" "/to/$file"; done'
}

if ((config)); then
  echo "config"
  put_back "$config_dir" "$config_dir"
  put_back /etc/buzz-agents /etc/buzz-agents
fi

set -a
# shellcheck disable=SC1090
. "$env_file"
set +a

echo "removing the current stack and its data"
"$up" down --volumes --remove-orphans
"$up" create

for name in minio git caddy; do
  echo "$name"
  put_back "/volumes/$name" "$(stack_volume "$name")"
done

echo "postgres"
"$up" up -d --wait postgres
"$up" exec -T postgres pg_restore -U "${POSTGRES_USER:-buzz}" -d "${POSTGRES_DB:-buzz}" \
  --no-owner --exit-on-error < "$restored/staging/postgres.dump"

if [[ -d "$restored$folders" ]]; then
  echo "folders"
  put_back "$folders" "$folders" --replace
  put_files "/staging/sqlite$folders" "$folders"
  put_back "$folder_list" "$folder_list" --replace
fi

echo "starting the stack"
"$up" up -d --wait
"$up" ps --format '{{.Name}} {{.Status}}'
printf '{"at": "%s", "snapshot": "%s"}\n' "$(date -u +%Y-%m-%dT%H:%M:%SZ)" "$snapshot" > "$BACKUP_DIR/last-restore"
