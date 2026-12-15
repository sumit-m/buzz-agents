#!/usr/bin/env bash
# restic on the server's backup repository, in the buzz-backup image:
#   repository  BACKUP_DIR/restic (BACKUP_DIR from the server .env)
#   password    restic-password beside the server .env (mode 600); keep a
#               copy in a password manager: without it no backup can be read
#
#   server/restic.sh snapshots
#   server/restic.sh ls latest /srv/buzz-folders
#   server/restic.sh restore latest --include /srv/buzz-folders/<path> --target out
#
# The current folder is the working folder, so `--target out` lands in
# ./out. Files restored this way belong to you. To browse every snapshot as
# folders, use the host's restic: `restic -r <repository> --password-file
# <password> mount <dir>`.
#
# backup.sh and restore.sh source this file for restic_run.
set -euo pipefail
here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
env_file="${BUZZ_SERVER_ENV:-$HOME/.config/buzz-server/.env}"
set -a
# shellcheck disable=SC1090
. "$env_file"
set +a
BACKUP_DIR="${BACKUP_DIR:-$HOME/.local/share/buzz-backups}"
repo="$BACKUP_DIR/restic"
password="$(dirname "$env_file")/restic-password"
restic_cache="${XDG_CACHE_HOME:-$HOME/.cache}/buzz-restic"
restic_image=buzz-backup:2
# The encrypted data volume, where the server has one (buzz-server).
data_mnt=/srv/buzz-data

# Where a backup or restore holds data in the clear while it runs (the
# database dump, a restored snapshot): on the data volume when there is one
# (buzz-server makes the folder at each unlock), else beside the repository.
work_dir() {
  if mountpoint -q "$data_mnt"; then
    [[ -d "$data_mnt/backup-work" && -w "$data_mnt/backup-work" ]] || {
      echo "$data_mnt/backup-work is missing; run buzz-server unlock" >&2
      return 1
    }
    echo "$data_mnt/backup-work"
  else
    echo "$BACKUP_DIR"
  fi
}

restic_image() {
  docker image inspect "$restic_image" > /dev/null 2>&1 ||
    docker build -q -t "$restic_image" - < "$here/backup.Dockerfile" > /dev/null
}

# restic_run [--root] [docker run options...] -- <restic arguments>
# As the admin user by default (owner of the repository and the cache);
# --root keeps files' owners on restore, and leaves the cache alone.
restic_run() {
  local as=(--user "$(id -u):$(id -g)"
    -e RESTIC_CACHE_DIR=/cache -v "$restic_cache:/cache")
  local extra=()
  if [[ "$1" == --root ]]; then
    as=()
    extra=(--no-cache)
    shift
  fi
  local options=()
  while [[ "$1" != -- ]]; do
    options+=("$1")
    shift
  done
  shift
  [[ -s "$password" ]] || {
    echo "no $password; run server/backup.sh --init once" >&2
    return 1
  }
  restic_image
  mkdir -p "$restic_cache"
  # The image's restic carries the capability; without it, it can't start.
  docker run --rm -i --hostname "$(hostname)" --cap-add DAC_READ_SEARCH "${as[@]}" \
    -e RESTIC_REPOSITORY=/repo -e RESTIC_PASSWORD_FILE=/password \
    -v "$repo:/repo" -v "$password:/password:ro" \
    "${options[@]}" "$restic_image" restic "${extra[@]}" "$@"
}

if [[ "${BASH_SOURCE[0]}" == "$0" ]]; then
  restic_run -v "$PWD:/work" -w /work -- "$@"
fi
