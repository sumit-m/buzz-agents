#!/usr/bin/env bash
# Health check for the Buzz server, run every 15 minutes by a timer:
#   - the relay answers NIP-11 over HTTPS (through Caddy);
#   - every stack container is running, and healthy where it has a check;
#   - every agent is running (`buzz-agents status`);
#   - disk use of the filesystems holding $HOME, the backups and Docker
#     (and a server's data volume):
#     warning at DISK_WARN % (75), alert at DISK_ALERT % (90).
# It posts to HEALTH_CHANNEL as the status bot only when the findings change
# (a new problem, or recovery), so a lasting problem isn't repeated every run.
# `--report` posts the weekly size report instead: media, git data, Postgres,
# workspaces, backups, Docker images.
#
# Settings come from the server .env: HEALTH_URL (https://$BUZZ_DOMAIN),
# HEALTH_CHANNEL (channel UUID), HEALTH_KEY (the status bot's key file),
# HEALTH_CA (a CA bundle, for a private authority).
set -uo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
up="$here/up.sh"
env_file="${BUZZ_SERVER_ENV:-$HOME/.config/buzz-server/.env}"
set -a
# shellcheck disable=SC1090
. "$env_file"
set +a
agents_bin="${BUZZ_AGENTS_BIN:-/opt/buzz-agents/bin}"
url="${HEALTH_URL:-https://${BUZZ_DOMAIN:-localhost}${CADDY_HTTPS_PORT:+:$CADDY_HTTPS_PORT}}"
key_file="${HEALTH_KEY:-/etc/buzz-agents/secrets/status.key}"
backups="${BACKUP_DIR:-$HOME/.local/share/buzz-backups}"
disks=("$HOME" "$backups")
# A server's encrypted data volume (server/vps/buzz-server).
mountpoint -q /srv/buzz-data && disks+=(/srv/buzz-data)
state_dir="${XDG_STATE_HOME:-$HOME/.local/state}/buzz-server"
warn_at="${DISK_WARN:-75}" alert_at="${DISK_ALERT:-90}"
mkdir -p "$state_dir"
# A private authority (Caddy's `tls internal`): trust it for curl and buzz.
curl_ca=()
if [[ -n "${HEALTH_CA:-}" ]]; then
  export SSL_CERT_FILE="$HEALTH_CA"
  curl_ca=(--cacert "$HEALTH_CA")
fi

post() {
  if [[ -z "${HEALTH_CHANNEL:-}" || ! -r "$key_file" ]]; then
    printf '%s\n' "$1"
    return
  fi
  BUZZ_PRIVATE_KEY="$(cat "$key_file")" BUZZ_RELAY_URL="$url" \
    "$agents_bin/buzz" messages send --channel "$HEALTH_CHANNEL" --content "$1" > /dev/null ||
    printf 'could not post: %s\n' "$1" >&2
}

human() { numfmt --to=iec --suffix=B "$1" 2>/dev/null || echo "$1"; }

if [[ "${1:-}" == "--report" ]]; then
  size_of_volume() {
    docker run --rm -v "buzz-prod_buzz-$1:/v:ro" --entrypoint du postgres:17-alpine -sb /v 2>/dev/null | cut -f1
  }
  report="**Weekly server size report**"$'\n'
  for v in minio-data git-data postgres-data; do
    report+="- ${v%-data}: $(human "$(size_of_volume "$v")")"$'\n'
  done
  report+="- agent homes: $(du -sh /var/lib/buzz-agents 2>/dev/null | cut -f1)"$'\n'
  report+="- backups: $(du -sh "$backups" 2>/dev/null | cut -f1)"$'\n'
  report+="- docker images: $(docker system df --format '{{.Type}} {{.Size}}' | awk '$1=="Images"{print $2}')"$'\n'
  while read -r use target; do
    report+="- disk $target: $use used"$'\n'
  done < <(df --output=pcent,target "${disks[@]}" 2>/dev/null | tail -n +2 | sort -u -k2)
  post "$report"
  exit 0
fi

problems=()
code="$(curl -sS "${curl_ca[@]}" -o /dev/null -w '%{http_code}' --max-time 10 \
  -H 'Accept: application/nostr+json' "$url/" 2>/dev/null)"
[[ "$code" == 200 ]] || problems+=("relay: NIP-11 at $url answered ${code:-nothing}")

while read -r name state health; do
  [[ "$name" == *minio-init* ]] && continue
  if [[ "$state" != running ]]; then
    problems+=("container $name is $state")
  elif [[ -n "$health" && "$health" != healthy ]]; then
    problems+=("container $name is $health")
  fi
done < <("$up" ps --all --format '{{.Name}} {{.State}} {{.Health}}' 2>/dev/null)
for service in relay postgres redis minio caddy; do
  "$up" ps --services --status running 2>/dev/null | grep -qx "$service" ||
    problems+=("service $service is not running")
done

if status="$("$agents_bin/buzz-agents" status --json 2>&1)"; then
  while read -r line; do
    [[ -n "$line" ]] && problems+=("$line")
  done < <(python3 -c "$(cat << 'PY'
import json, sys
for agent in json.load(sys.stdin):
    if agent["state"] != "running":
        why = f" (last exit: {agent['last_exit']})" if agent.get("last_exit") else ""
        print(f"agent {agent['name']} is {agent['state']}{why}")
PY
)" <<< "$status")
else
  problems+=("buzz-agents is not answering: $(head -1 <<< "$status")")
fi

warnings=()
while read -r use target; do
  use="${use%\%}"
  if ((use >= alert_at)); then
    problems+=("disk $target is $use% full")
  elif ((use >= warn_at)); then
    warnings+=("disk $target is $use% full")
  fi
done < <(df --output=pcent,target "${disks[@]}" 2>/dev/null | tail -n +2 | sort -u -k2)

findings="$(printf '%s\n' "${problems[@]}" "${warnings[@]}" | sed '/^$/d' | sort)"
last="$(cat "$state_dir/health.last" 2>/dev/null || true)"
printf '%s' "$findings" > "$state_dir/health.last"
if [[ "$findings" != "$last" ]]; then
  if [[ -z "$findings" ]]; then
    post "**Server healthy again.** All checks pass."
  else
    level=Warning
    ((${#problems[@]})) && level=Alert
    post "**$level**"$'\n'"$(sed 's/^/- /' <<< "$findings")"
  fi
fi
[[ -z "$findings" ]] && echo "healthy" || printf '%s\n' "$findings"
((${#problems[@]} == 0))
