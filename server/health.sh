#!/usr/bin/env bash
# Health check for the Buzz server, run every 15 minutes by a timer:
#   - the relay answers NIP-11 over HTTPS (through Caddy) for every community;
#   - every stack container is running, and healthy where it has a check;
#   - every agent meant to run is running (`buzz-agents status`; not one
#     disabled, not added in the web app yet or whose harness isn't signed in);
#   - the file server's and the agents API's sockets listen, and none of the
#     server's own units (file server, API, tasks, backup, dashboard
#     collector, Folder access, login refresh) has failed;
#   - disk use of the filesystems holding $HOME, the backups and Docker
#     (and a server's data volume):
#     warning at DISK_WARN % (75), alert at DISK_ALERT % (90).
# It sends the owner a DM as the status bot only when the findings change (a
# new problem, or recovery), so a lasting problem isn't repeated every run and
# nothing is sent while all is well. A DM that fails to send is tried again
# on the next run. The DM is in the home community (the
# relay's RELAY_URL).
#
# Settings come from the server .env: BUZZ_DOMAINS (every community),
# RELAY_URL, RELAY_OWNER_PUBKEY (who gets the DMs), HEALTH_URL
# (one URL to check instead), HEALTH_KEY (the status bot's key file),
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
port="${CADDY_HTTPS_PORT:+:$CADDY_HTTPS_PORT}"
port="${port/#:443/}"
urls=()
if [[ -n "${HEALTH_URL:-}" ]]; then
  urls=("$HEALTH_URL")
else
  for domain in ${BUZZ_DOMAINS:-localhost}; do urls+=("https://$domain$port"); done
fi
home="${RELAY_URL:-wss://localhost}"
home="https://${home#*://}"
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

# The DM with the owner, opened once per home community and kept.
dm_channel() {
  local file="$state_dir/health.dm" saved
  saved="$(cat "$file" 2>/dev/null || true)"
  if [[ "${saved%% *}" == "$home" && -n "${saved#* }" ]]; then
    echo "${saved#* }"
    return
  fi
  local opened
  opened="$(BUZZ_PRIVATE_KEY="$(cat "$key_file")" BUZZ_RELAY_URL="$home" \
    "$agents_bin/buzz" dms open --pubkey "$RELAY_OWNER_PUBKEY" 2>/dev/null |
    python3 -c 'import json, sys; v = json.load(sys.stdin); print(v.get("dm_id") or "")' 2>/dev/null)"
  [[ -n "$opened" ]] || return 1
  echo "$home $opened" > "$file"
  echo "$opened"
}

tell() {
  local channel
  if [[ -z "${RELAY_OWNER_PUBKEY:-}" || ! -r "$key_file" ]]; then
    printf '%s\n' "$1"
    return
  fi
  if channel="$(dm_channel)" &&
    BUZZ_PRIVATE_KEY="$(cat "$key_file")" BUZZ_RELAY_URL="$home" \
      "$agents_bin/buzz" messages send --channel "$channel" --content "$1" > /dev/null; then
    return
  fi
  rm -f "$state_dir/health.dm"
  printf 'could not send: %s\n' "$1" >&2
  return 1
}

problems=()
for url in "${urls[@]}"; do
  code="$(curl -sS "${curl_ca[@]}" -o /dev/null -w '%{http_code}' --max-time 10 \
    -H 'Accept: application/nostr+json' "$url/" 2>/dev/null)"
  [[ "$code" == 200 ]] || problems+=("relay: NIP-11 at $url answered ${code:-nothing}")
done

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
    if agent["state"] != "running" and not agent.get("waiting"):
        why = f" (last exit: {agent['last_exit']})" if agent.get("last_exit") else ""
        print(f"agent {agent['name']} is {agent['state']}{why}")
PY
)" <<< "$status")
else
  problems+=("buzz-agents is not answering: $(head -1 <<< "$status")")
fi

# Socket-activated units idle between requests, so their sockets are what
# must be up; a service that failed stays failed until it runs again.
for unit in buzz-files.socket buzz-agents-api.socket; do
  [[ "$(systemctl show -p LoadState --value "$unit" 2>/dev/null)" == loaded ]] || continue
  systemctl is-active --quiet "$unit" || problems+=("$unit is $(systemctl is-active "$unit")")
done
# The Terminal can be turned off (buzz-server terminal off).
if systemctl is-enabled --quiet buzz-terminal.socket 2>/dev/null; then
  systemctl is-active --quiet buzz-terminal.socket ||
    problems+=("buzz-terminal.socket is $(systemctl is-active buzz-terminal.socket)")
fi
for unit in buzz-files buzz-terminal buzz-agents-api buzz-agents-task buzz-backup buzz-admin-collect \
  buzz-folder-access buzz-agents-refresh-logins; do
  systemctl is-failed --quiet "$unit.service" 2>/dev/null && problems+=("$unit.service failed")
done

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
# Recorded only once told, so a DM that didn't go out goes out next run.
if [[ "$findings" != "$last" ]]; then
  if [[ -z "$findings" ]]; then
    message="**Server healthy again.** All checks pass."
  else
    level=Warning
    ((${#problems[@]})) && level=Alert
    message="**$level**"$'\n'"$(sed 's/^/- /' <<< "$findings")"
  fi
  tell "$message" && printf '%s' "$findings" > "$state_dir/health.last"
fi
[[ -z "$findings" ]] && echo "healthy" || printf '%s\n' "$findings"
((${#problems[@]} == 0))
