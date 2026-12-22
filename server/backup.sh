#!/usr/bin/env bash
# Backs up the Buzz server into one restic repository (restic.sh: where it
# is, its password), one snapshot a run, tagged `nightly`:
#   /staging/postgres.dump   pg_dump of the relay database (custom format,
#                            uncompressed so restic can deduplicate it)
#   /staging/manifest.txt    relay image and checkouts
#   /volumes/minio           relay media (the MinIO volume)
#   /volumes/git             relay git data
#   /volumes/caddy           Caddy's certificates and its local authority
#   ~/.config/buzz-server    the relay .env and the operator key; never the
#                            restic password (the server's, like the data
#                            volume's passphrase: no backup holds either)
#   /etc/buzz-agents         the agents: config, Nostr keys, attestations,
#                            markers, settings and instructions
#   each harness's login     its sign-in store's login files (buzz-agents
#                            harness logins); not the harness itself
#   /srv/buzz-folders        Folders; each *.db, *.sqlite, *.sqlite3 in them
#                            as /staging/sqlite/srv/buzz-folders/<path>,
#                            copied with sqlite3 .backup, the live file left out
#   /var/lib/buzz-folders    the Folders list
#   /var/lib/buzz-board/boards  the members' task boards, their databases
#                            copied as the Folders' are
# Redis is left out: it holds only presence, rate limits and caches.
# Agent homes are left out: temporary data (workspaces are clones).
#
# Keeps 7 daily, 8 weekly, 12 monthly and 3 yearly snapshots; frees the space
# of dropped ones on Sundays and checks the repository on the 1st. Not
# grouped by host, so an adopted disk's snapshots from another server
# (another host name) share one timeline with this server's.
#
#   server/backup.sh          a snapshot
#   server/backup.sh --init   the password and the repository, once
#   server/backup.sh --before-restore <snapshot ID>
#                             the snapshot a restore takes first, tagged
#                             before-restore and restores:<ID>; the newest 5
#                             are kept
# One backup or restore runs at a time; another waits up to an hour.
set -euo pipefail
# buzz-server's lock (see there): waits up to an hour for a command or a
# restore to finish, unless the buzz-server command holding it ran this.
if [[ -z "${BUZZ_SERVER_LOCKED:-}" ]]; then
  # A machine without buzz-server's lock folder (a development one) locks
  # in the user's own runtime folder.
  lock_file=/run/buzz-server/lock
  [[ -d /run/buzz-server ]] || lock_file="${XDG_RUNTIME_DIR:-$HOME/.cache}/buzz-server.lock"
  exec 9>>"$lock_file"
  flock -w 3600 9 || { echo "backup: a buzz-server command or a restore held the lock for an hour" >&2; exit 1; }
  export BUZZ_SERVER_LOCKED=1
fi
here="$(cd "$(dirname "$0")" && pwd)"
# shellcheck source=restic.sh
. "$here/restic.sh"
up="$here/up.sh"
project=buzz-prod
folders=/srv/buzz-folders
folder_list=/var/lib/buzz-folders
boards=/var/lib/buzz-board/boards
config_dir="$(dirname "$env_file")"

init() {
  umask 077
  if [[ -f "$repo/config" ]]; then
    # A repository kept from before (a reinstalled server keeps its backup
    # disk) opens only with its own password: never make a new one for it.
    [[ -s "$password" ]] || {
      echo "$repo is a restic repository already, but $password is missing:" \
        "put its password there, or move the repository aside to start anew" >&2
      return 1
    }
    restic_run -- cat config > /dev/null 2>&1 || {
      echo "$password doesn't open $repo: put the repository's own password there," \
        "or move the repository aside to start anew" >&2
      return 1
    }
    echo "repository $repo is already there"
    return
  fi
  if [[ ! -s "$password" ]]; then
    head -c 32 /dev/urandom | base64 > "$password"
    echo "made $password: keep a copy in a password manager; without it no backup can be read"
  fi
  chmod 600 "$password"
  mkdir -p "$BACKUP_DIR"
  chmod 700 "$BACKUP_DIR"
  mkdir -m 700 "$repo"
  restic_run -- init
}

# The stack's named volume; never let `docker run -v` make an empty one.
stack_volume() {
  local volume="${project}_buzz-$1-data"
  docker volume inspect "$volume" > /dev/null 2>&1 || {
    echo "volume $volume does not exist" >&2
    return 1
  }
  echo "$volume"
}

if [[ "${1:-}" == --init ]]; then
  init
  exit
fi
[[ -f "$repo/config" ]] || {
  echo "no restic repository at $repo; run server/backup.sh --init once" >&2
  exit 1
}
tags=(--tag nightly)
if [[ "${1:-}" == --before-restore ]]; then
  tags=(--tag before-restore --tag "restores:${2:?the snapshot being restored}")
fi
exec 8> "$BACKUP_DIR/.lock"
flock -w 3600 8 || { echo "another backup or restore is still running" >&2; exit 1; }

umask 077
staging="$(work_dir)/staging"
rm -rf "$staging"
mkdir -m 700 "$staging"
trap 'rm -rf "$staging"' EXIT

echo "postgres"
"$up" exec -T postgres pg_dump -U "${POSTGRES_USER:-buzz}" -d "${POSTGRES_DB:-buzz}" -Fc -Z0 \
  > "$staging/postgres.dump"
"$up" exec -T postgres pg_restore --list < "$staging/postgres.dump" > /dev/null

{
  echo "image ${BUZZ_IMAGE:-}"
  for checkout in "${BUZZ_SRC:-$HOME/src/buzz}" "${BUZZ_WEB:-$HOME/src/buzz-web}"; do
    echo "$(basename "$checkout") $(git -C "$checkout" rev-parse --short=10 HEAD 2>/dev/null || echo '?')"
  done
} > "$staging/manifest.txt"

mounts=(-v "$staging:/staging:ro")
paths=(/staging)
for name in minio git caddy; do
  mounts+=(-v "$(stack_volume "$name"):/volumes/$name:ro")
  paths+=("/volumes/$name")
done
for dir in "$config_dir" /etc/buzz-agents "$folders" "$folder_list" "$boards"; do
  [[ -d "$dir" ]] || continue
  mounts+=(-v "$dir:$dir:ro")
  paths+=("$dir")
done
agents_bin="${BUZZ_AGENTS_BIN:-/opt/buzz-agents/bin/buzz-agents}"
for id in $("$agents_bin" harness list 2>/dev/null | cut -f1); do
  while IFS= read -r login; do
    [[ -e "$login" ]] || continue
    mounts+=(-v "$login:$login:ro")
    paths+=("$login")
  done < <("$agents_bin" harness logins "$id" 2>/dev/null || true)
done

# Where databases may be in use, so each is copied by sqlite.
live=()
for dir in "$folders" "$boards"; do [[ -d "$dir" ]] && live+=("$dir"); done
if ((${#live[@]})); then
  echo "folders and boards: databases"
  restic_image
  # As root, so sqlite can read a database in WAL mode (it may make the
  # -shm file, with the database's owner). Each copy keeps its database's
  # owner and mode; the folders holding them are the admin user's, who
  # removes them. A file that isn't a database is copied as it is.
  binds=()
  for dir in "${live[@]}"; do binds+=(-v "$dir:$dir"); done
  docker run --rm "${binds[@]}" -v "$staging:/staging" \
    -e owner="$(id -u):$(id -g)" "$restic_image" sh -euc '
      find "$@" -type f \( -iname "*.db" -o -iname "*.sqlite" -o -iname "*.sqlite3" \) |
        while IFS= read -r db; do
          copy="/staging/sqlite$db"
          mkdir -p "$(dirname "$copy")"
          sqlite3 "$db" ".backup \"$copy\"" 2> /dev/null || cp -p "$db" "$copy"
          chown "$(stat -c %u:%g "$db")" "$copy"
          chmod "$(stat -c %a "$db")" "$copy"
        done
      [ ! -d /staging/sqlite ] || find /staging/sqlite -type d -exec chown "$owner" {} +' copy "${live[@]}"
fi
excludes=()
for dir in "${live[@]}"; do
  for name in db sqlite sqlite3; do
    excludes+=(--iexclude "$dir/**/*.$name" --iexclude "$dir/**/*.$name-*")
  done
done

echo "restic backup"
restic_run "${mounts[@]}" -- backup "${tags[@]}" \
  "${excludes[@]}" \
  --exclude "$folders/**/.buzz-upload-*" --exclude "$folders/**/.upload-*.tmp" \
  --exclude "$folder_list/*.tmp" \
  --exclude "$password" --exclude "$config_dir/restic-password-saved" \
  "${paths[@]}"

echo "restic forget"
forget=(forget --tag nightly --group-by ''
  --keep-daily 7 --keep-weekly 8 --keep-monthly 12 --keep-yearly 3)
[[ "$(date -u +%u)" == 7 ]] && forget+=(--prune)
restic_run -- "${forget[@]}" | tail -3
restic_run -- forget --tag before-restore --group-by '' --keep-last 5 > /dev/null
if [[ "$(date -u +%d)" == 01 ]]; then
  echo "restic check"
  restic_run -- check
fi
du -sh "$repo"
