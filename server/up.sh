#!/usr/bin/env bash
# docker compose for the Buzz server stack:
#   - the relay stack from the sumit-m/buzz checkout (deploy/compose: relay,
#     Postgres, Redis, MinIO, Caddy),
#   - Caddy serving the web client, from the buzz-web checkout (deploy/),
#   - this folder's server overrides (fork image, media GC, log caps).
# The agents run under systemd, not here (see ../systemd).
#
#   server/up.sh up -d --wait | ps | logs relay | down
#
# BUZZ_SRC, BUZZ_WEB and BUZZ_SERVER_ENV override where those live.
set -euo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
BUZZ_SRC="${BUZZ_SRC:-$HOME/src/buzz}"
BUZZ_WEB="${BUZZ_WEB:-$HOME/src/buzz-web}"
export BUZZ_SERVER_ENV="${BUZZ_SERVER_ENV:-$HOME/.config/buzz-server/.env}"

[[ -f "$BUZZ_SERVER_ENV" ]] || {
  echo "no $BUZZ_SERVER_ENV; start from $here/env.example" >&2
  exit 1
}

files=(
  -f "$BUZZ_SRC/deploy/compose/compose.yml"
  -f "$BUZZ_SRC/deploy/compose/compose.caddy.yml"
  -f "$BUZZ_WEB/deploy/compose.web.yml"
  -f "$here/compose.server.yml"
)
# Communities are on domains or on the server's IP address: Caddy gets the two
# apart, and an address with a port has that port lead to Caddy's 443 too.
names=() ports=() BUZZ_IP=""
for address in $(sed -n 's/^BUZZ_DOMAINS=//p' "$BUZZ_SERVER_ENV" | tail -1 | tr -d '"'); do
  if [[ ! "$address" =~ ^[0-9.]+(:[0-9]+)?$ ]]; then
    names+=("$address")
    continue
  fi
  BUZZ_IP="${address%:*}"
  [[ "$address" != *:* ]] || ports+=("${address##*:}")
done
[[ -z "$BUZZ_IP" || ${#names[@]} -gt 0 ]] || names=(http://no-domain.invalid)
export BUZZ_IP BUZZ_DOMAINS="${names[*]}"
if ((${#ports[@]})); then
  ports_file="$(dirname "$BUZZ_SERVER_ENV")/ports.yml"
  {
    printf 'services:\n  caddy:\n    ports:\n'
    # shellcheck disable=SC2016
    printf '      - "${CADDY_BIND:-127.0.0.1}:%s:443"\n' "${ports[@]}"
  } >"$ports_file.$$"
  mv "$ports_file.$$" "$ports_file"
  files+=(-f "$ports_file")
fi
# The dev host's second community port (compose.c2.yml), only when set.
grep -q '^CADDY_HTTPS_PORT_2=.' "$BUZZ_SERVER_ENV" && files+=(-f "$here/compose.c2.yml")

exec docker compose --env-file "$BUZZ_SERVER_ENV" "${files[@]}" "$@"
