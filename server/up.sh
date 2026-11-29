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
# The dev host's second community port (compose.c2.yml), only when set.
grep -q '^CADDY_HTTPS_PORT_2=.' "$BUZZ_SERVER_ENV" && files+=(-f "$here/compose.c2.yml")

exec docker compose --env-file "$BUZZ_SERVER_ENV" "${files[@]}" "$@"
