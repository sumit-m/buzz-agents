#!/usr/bin/env bash
# Restores the Buzz server from a backup.sh snapshot. This REPLACES the
# stack's data (the relay database, media, git data, Caddy's certificates),
# the Folders with their list, and the agents: they come back as the
# snapshot had them, and agents made since are deleted (buzz-agents
# restore-agents, as root through sudo; it changes only the harnesses that
# differ and keeps a staying harness's newer login).
#
#   server/restore.sh <snapshot> --yes [--agents-later]
#   server/restore.sh --file <backup.tar> --yes [--agents-later]
#
# <snapshot>: latest, a snapshot ID, or a UTC date (YYYY-MM-DD: that day's
# last snapshot); `server/restic.sh snapshots` lists them. --file takes the
# unencrypted archive the dashboard's Download makes (restic dump), from
# this server or any other. Either is unpacked to a folder beside the
# repository first, so a failed read leaves everything as it was.
#
# A backup another server made (its relay key differs) brings that
# server's settings the data needs into ~/.config/buzz-server/.env (the
# relay key, database, Redis and storage passwords, domains, owner and
# operator keys) and its operator key; what belongs to this machine stays
# (BACKUP_DIR, BUZZ_IMAGE, ports, the web client paths, HEALTH_CA). A
# backup from this server leaves the settings as they are. The restic
# password and the data volume's passphrase are never in a backup and
# never change here. Owners come from names, not the snapshot's numbers
# (IDs differ on a new machine): the Folders are the folder server's
# (buzz-files:buzz-folders), the agents' files as `install` sets them.
# --agents-later leaves the agents and the restored snapshot (in restic.sh's
# work_dir: on the encrypted data volume) to the caller: the dashboard's
# restore job, as root.
#
# On a new machine: point DNS at it, and stop the old server's agents first
# if it still runs (two servers refreshing one harness login break it).
# Communities at the old server's IP address can't open on another one: a
# backup with no others isn't restored.
#
# Single files: server/restic.sh restore latest --include <path> --target out
#
# One backup or restore runs at a time; another waits up to an hour. A
# restore that finishes is recorded in BACKUP_DIR/last-restore.
set -euo pipefail
# buzz-server's lock (see there): a restore doesn't run beside an update or
# a backup, unless the buzz-server command holding it ran this.
if [[ -z "${BUZZ_SERVER_LOCKED:-}" ]]; then
  # A machine without buzz-server's lock folder (a development one) locks
  # in the user's own runtime folder.
  lock_file=/run/buzz-server/lock
  [[ -d /run/buzz-server ]] || lock_file="${XDG_RUNTIME_DIR:-$HOME/.cache}/buzz-server.lock"
  exec 9>>"$lock_file"
  flock -n 9 || { echo "restore: a buzz-server command or a backup is running; try again once it finishes" >&2; exit 1; }
  export BUZZ_SERVER_LOCKED=1
fi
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

wanted="${1:?snapshot: latest, an ID or YYYY-MM-DD; or --file <backup.tar>}"
shift
archive=""
if [[ "$wanted" == --file ]]; then
  archive="$(realpath "${1:?--file needs a path}")"
  shift
  [[ -f "$archive" ]] || { echo "no file $archive" >&2; exit 1; }
fi
yes=0 later=0
for arg in "$@"; do
  case "$arg" in
    --yes) yes=1 ;;
    --agents-later) later=1 ;;
    *) echo "unknown option $arg" >&2; exit 1 ;;
  esac
done
((yes)) || { echo "this replaces the stack's data; pass --yes" >&2; exit 1; }

exec 8> "$BACKUP_DIR/.lock"
flock -w 3600 8 || { echo "another backup or restore is still running" >&2; exit 1; }

snapshot="$wanted"
[[ -n "$archive" ]] && snapshot="file"
if [[ -z "$archive" && "$wanted" =~ ^[0-9]{4}-[0-9]{2}-[0-9]{2}$ ]]; then
  snapshot="$(restic_run -- snapshots --json --tag nightly |
    jq -r --arg day "$wanted" '[.[] | select(.time | startswith($day))] | last | .short_id // empty')"
  [[ -n "$snapshot" ]] || { echo "no snapshot on $wanted" >&2; exit 1; }
fi
echo "snapshot $snapshot"

# Read as root, so files keep their owners; removed the same way.
restored="$(work_dir)/restore"
as_root() { docker run --rm -v "$restored:/restored" "$@"; }
clear_restored() {
  [[ -d "$restored" ]] || return 0
  as_root "$restic_image" sh -c 'rm -rf /restored/* /restored/.[!.]*'
  rmdir "$restored"
}
restic_image
clear_restored
mkdir -m 700 "$restored"
((later)) || trap clear_restored EXIT
if [[ -n "$archive" ]]; then
  # Owners by number, as restic restore keeps them; never the ACLs.
  as_root -v "$archive:/backup.tar:ro" "$restic_image" \
    tar -xpf /backup.tar -C /restored --numeric-owner --no-acls --no-xattrs
else
  # Folder ACLs name users by number, which another machine gives others:
  # never restored, buzz-agents folder-access grants them again by name.
  restic_run --root -v "$restored:/restored" -- --no-lock restore "$snapshot" --target /restored \
    --exclude-xattr 'system.posix_acl_*'
fi
# The dump and the folder databases are read from here directly; the
# snapshot gives them the backing-up admin's uid, which may not be ours.
[[ ! -d "$restored/staging" ]] ||
  as_root "$restic_image" chown -R "$(id -u):$(id -g)" /restored/staging
[[ -s "$restored/staging/postgres.dump" ]] || {
  what="snapshot $snapshot"
  [[ -n "$archive" ]] && what="$archive isn't a Buzz backup: it"
  echo "$what has no database dump" >&2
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

# The backup's ~/.config/buzz-server: its admin user's home may differ.
backup_config() {
  as_root "$restic_image" sh -c 'for f in /restored/home/*/.config/buzz-server/'"$1"' /restored/root/.config/buzz-server/'"$1"'; do [ -f "$f" ] && cat "$f" && exit 0; done; exit 1'
}
setting() { grep -m1 "^$1=" | cut -d= -f2-; }
elsewhere=()
theirs="$(backup_config .env)" || { echo "the backup holds no ~/.config/buzz-server/.env" >&2; exit 1; }
if [[ "$(setting BUZZ_RELAY_PRIVATE_KEY <<< "$theirs")" != "$(setting BUZZ_RELAY_PRIVATE_KEY < "$env_file")" ]]; then
  echo "config: another server's backup; its data settings come with it"
  data_settings=(BUZZ_DOMAIN BUZZ_DOMAINS RELAY_URL BUZZ_MEDIA_BASE_URL BUZZ_MEDIA_SERVER_DOMAIN
    BUZZ_CORS_ORIGINS RELAY_OWNER_PUBKEY BUZZ_RELAY_PRIVATE_KEY BUZZ_GIT_HOOK_HMAC_SECRET
    POSTGRES_DB POSTGRES_USER POSTGRES_PASSWORD REDIS_PASSWORD
    BUZZ_S3_ACCESS_KEY BUZZ_S3_SECRET_KEY BUZZ_S3_BUCKET BUZZ_GIT_S3_BUCKET
    RELAY_OPERATOR_PUBKEYS RELAY_OPERATOR_API_ORIGIN)
  # The scripts load .env as shell, so a value from another server must be
  # plain: bare, or double-quoted with spaces; never `$`, backticks or other
  # shell syntax.
  plain='[A-Za-z0-9._:/@+=,%~-]'
  for name in "${data_settings[@]}"; do
    line="$(grep -m1 "^$name=" <<< "$theirs" || true)"
    if [[ -n "$line" && ! "$line" =~ ^$name=($plain*|\"($plain| )*\")$ ]]; then
      echo "the backup's $name is not a plain value; nothing was restored" >&2
      exit 1
    fi
  done
  own_ip="$(buzz-server own-ip 2>/dev/null || true)"
  opening=0
  for address in $(setting BUZZ_DOMAINS <<< "$theirs" | tr -d '"'); do
    if [[ "$address" =~ ^[0-9.]+(:[0-9]+)?$ && "${address%:*}" != "$own_ip" ]]; then
      elsewhere+=("$address")
    else
      opening=1
    fi
  done
  if ((${#elsewhere[@]} && !opening)); then
    echo "nothing was restored: every community in this backup is at another server's IP address (${elsewhere[*]}), so none would open here" >&2
    exit 1
  fi
  merged="$(mktemp "$config_dir/.env.XXXXXX")"
  cp "$env_file" "$merged"
  for name in "${data_settings[@]}"; do
    line="$(grep -m1 "^$name=" <<< "$theirs" || true)"
    [[ -n "$line" ]] || continue
    if grep -q "^$name=" "$merged"; then
      NAME="$name" LINE="$line" awk 'index($0, ENVIRON["NAME"] "=") == 1 { print ENVIRON["LINE"]; next } { print }' \
        "$merged" > "$merged.new"
      mv "$merged.new" "$merged"
    else
      echo "$line" >> "$merged"
    fi
  done
  chmod 600 "$merged"
  mv "$merged" "$env_file"
  if key="$(backup_config operator.key)"; then
    (umask 077; printf '%s\n' "$key" > "$config_dir/operator.key")
  fi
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
  # The folder server's and its group's (the admin user), never the
  # snapshot's numbers. The root stays open; each community folder is closed
  # to all but the group (folder-access lets its Folders' agents through).
  owner="$(id -u buzz-files 2>/dev/null || echo 0):$(getent group buzz-folders | cut -d: -f3)"
  as_root -v "$folders:$folders" -e owner="$owner" -e folders="$folders" "$restic_image" sh -euc '
    chown -R "$owner" "$folders"
    find "$folders" -mindepth 2 -type d -exec chmod 2770 {} +
    chmod 2755 "$folders"
    find "$folders" -mindepth 1 -maxdepth 1 -type d -exec chmod 2750 {} +
    find "$folders" -type f -exec chmod g+rw {} +'
fi

echo "starting the stack"
"$up" up -d --wait
"$up" ps --format '{{.Name}} {{.Status}}'
# The file server reads the communities from its own env file, as
# buzz-server's apply_domains writes it; another server's backup brings
# other ones. Idle between requests, it reads the file again when next
# started.
if [[ -f /etc/buzz-files/env && -n "${BUZZ_DOMAINS:-}" ]]; then
  origins=""
  for domain in $BUZZ_DOMAINS; do origins+="${origins:+,}https://$domain"; done
  sudo sed -i "s|^BUZZ_RELAY_URLS=.*|BUZZ_RELAY_URLS=$origins|" /etc/buzz-files/env
  sudo systemctl try-restart buzz-files.service
  sudo systemctl try-restart buzz-terminal.service 2>/dev/null || true
fi
# mage, imagine and gpt-image come as releases that only buzz-server fetches; a new
# server has none of those its restored agents need yet.
if command -v buzz-server >/dev/null; then
  mapfile -t used < <(as_root "$restic_image" cat /restored/etc/buzz-agents/agents.toml 2>/dev/null |
    sed -n 's/^harness = "\(.*\)"$/\1/p' | sort -u)
  if ((${#used[@]})); then
    buzz-server harness-releases "${used[@]}" ||
      echo "couldn't fetch every harness release; those agents wait for buzz-server sign-in"
  fi
fi

if ((!later)); then
  echo "agents"
  sudo "${BUZZ_AGENTS_BIN:-/opt/buzz-agents/bin/buzz-agents}" restore-agents "$restored"
fi
for address in "${elsewhere[@]}"; do
  echo "the community at $address can't open here: that's another server's IP address. To delete it: buzz-server community remove $address"
done
printf '{"at": "%s", "snapshot": "%s"}\n' "$(date -u +%Y-%m-%dT%H:%M:%SZ)" "$snapshot" > "$BACKUP_DIR/last-restore"
