#!/usr/bin/env bash
# Backs up the Buzz server into BACKUP_DIR/<UTC time>/:
#   postgres.dump      pg_dump of the relay database (custom format)
#   minio.tar.gz       relay media (the MinIO volume)
#   git.tar.gz         relay git data
#   caddy.tar.gz       Caddy's certificates and its local authority
#   config.tar.gz      ~/.config/buzz-server: the relay .env
#   agents.tar.gz      /etc/buzz-agents: the agents' config and Nostr keys
#                      (harness sign-ins in their homes are redone)
#   SHA256SUMS, manifest.txt
# Redis is left out: it holds only presence, rate limits and caches.
# Agent homes are left out: their workspaces are clones that can be made again.
#
# Keeps the newest 7 sets plus the newest set of each of the 4 weeks before.
# The folder holds keys and tokens, so it is created mode 700.
#
#   BACKUP_DIR=/mnt/d/buzz-backups server/backup.sh
set -euo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
up="$here/up.sh"
env_file="${BUZZ_SERVER_ENV:-$HOME/.config/buzz-server/.env}"
BACKUP_DIR="${BACKUP_DIR:-$HOME/.local/share/buzz-backups}"
project=buzz-prod
tool_image=postgres:17-alpine   # already pulled for the stack; has tar and gzip

# The stack's named volume; never let `docker run -v` make an empty one.
stack_volume() {
  local volume="${project}_buzz-$1-data"
  docker volume inspect "$volume" > /dev/null 2>&1 || {
    echo "volume $volume does not exist" >&2
    return 1
  }
  echo "$volume"
}

set -a
# shellcheck disable=SC1090
. "$env_file"
set +a

umask 077
mkdir -p "$BACKUP_DIR"
chmod 700 "$BACKUP_DIR"
stamp="$(date -u +%Y%m%dT%H%M%SZ)"
out="$BACKUP_DIR/$stamp"
partial="$out.partial"
mkdir "$partial"
trap 'rm -rf "$partial"' ERR

echo "postgres"
"$up" exec -T postgres pg_dump -U "${POSTGRES_USER:-buzz}" -d "${POSTGRES_DB:-buzz}" -Fc \
  > "$partial/postgres.dump"
"$up" exec -T postgres pg_restore --list < "$partial/postgres.dump" > /dev/null

for name in minio git caddy; do
  volume="$(stack_volume "$name")"
  echo "$name"
  docker run --rm --entrypoint sh \
    -v "$volume:/volume:ro" -v "$partial:/out" "$tool_image" \
    -c "tar -C /volume -czf /out/$name.tar.gz . && chown $(id -u):$(id -g) /out/$name.tar.gz && chmod 600 /out/$name.tar.gz"
done

echo "config"
tar -C "$HOME" -czf "$partial/config.tar.gz" .config/buzz-server
# The agents' config and Nostr keys (harness sign-ins in their homes are
# signed in again after a restore).
tar -C / -czf "$partial/agents.tar.gz" etc/buzz-agents
chmod 600 "$partial/config.tar.gz" "$partial/agents.tar.gz"

{
  echo "created $stamp"
  echo "image ${BUZZ_IMAGE:-}"
  for repo in "${BUZZ_SRC:-$HOME/src/buzz-relay-build}" "${BUZZ_WEB:-$HOME/src/buzz-web}"; do
    echo "$(basename "$repo") $(git -C "$repo" rev-parse --short=10 HEAD 2>/dev/null || echo '?')"
  done
} > "$partial/manifest.txt"
(cd "$partial" && sha256sum -- *.dump *.tar.gz manifest.txt > SHA256SUMS)
mv "$partial" "$out"
trap - ERR
du -sh "$out"

# Retention: newest 7, then the newest of each earlier ISO week, 4 weeks.
mapfile -t sets < <(find "$BACKUP_DIR" -mindepth 1 -maxdepth 1 -type d -name '20*T*Z' -printf '%f\n' | sort -r)
keep=() weeks=()
for i in "${!sets[@]}"; do
  set_name="${sets[$i]}"
  if ((i < 7)); then keep+=("$set_name"); continue; fi
  day="${set_name:0:8}"
  week="$(date -u -d "$day" +%G-%V)"
  if [[ " ${weeks[*]} " != *" $week "* ]] && ((${#weeks[@]} < 4)); then
    weeks+=("$week")
    keep+=("$set_name")
  fi
done
for set_name in "${sets[@]}"; do
  if [[ " ${keep[*]} " != *" $set_name "* ]]; then
    echo "removing old set $set_name"
    rm -rf -- "${BACKUP_DIR:?}/$set_name"
  fi
done
