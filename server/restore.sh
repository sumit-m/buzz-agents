#!/usr/bin/env bash
# Restores the Buzz server from a backup.sh set. This REPLACES the stack's
# data: the relay database, media, git data and Caddy's certificates.
#
#   server/restore.sh <backup set folder> --yes [--config]
#
# --config also puts back ~/.config/buzz-server and /etc/buzz-agents (for a
# new machine, after `sudo buzz-agents install`); without it the current
# config is kept.
set -euo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
up="$here/up.sh"
project=buzz-prod
tool_image=postgres:17-alpine

# The stack's named volume; never let `docker run -v` make an empty one.
stack_volume() {
  local volume="${project}_buzz-$1-data"
  docker volume inspect "$volume" > /dev/null 2>&1 || {
    echo "volume $volume does not exist" >&2
    return 1
  }
  echo "$volume"
}

set_dir="${1:?backup set folder}"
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
set_dir="$(cd "$set_dir" && pwd)"
(cd "$set_dir" && sha256sum --quiet -c SHA256SUMS)

if ((config)); then
  echo "config"
  tar -C "$HOME" -xzf "$set_dir/config.tar.gz"
  tar -C / -xzf "$set_dir/agents.tar.gz"
fi

env_file="${BUZZ_SERVER_ENV:-$HOME/.config/buzz-server/.env}"
set -a
# shellcheck disable=SC1090
. "$env_file"
set +a

echo "removing the current stack and its data"
"$up" down --volumes --remove-orphans
"$up" create

for name in minio git caddy; do
  volume="$(stack_volume "$name")"
  echo "$name"
  docker run --rm --entrypoint tar \
    -v "$volume:/volume" -v "$set_dir:/in:ro" "$tool_image" \
    -C /volume -xzf "/in/$name.tar.gz"
done

echo "postgres"
"$up" up -d --wait postgres
"$up" exec -T postgres pg_restore -U "${POSTGRES_USER:-buzz}" -d "${POSTGRES_DB:-buzz}" \
  --no-owner --exit-on-error < "$set_dir/postgres.dump"

echo "starting the stack"
"$up" up -d --wait
"$up" ps --format '{{.Name}} {{.Status}}'
