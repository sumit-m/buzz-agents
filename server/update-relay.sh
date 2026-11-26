#!/usr/bin/env bash
# Rebuilds the relay image from the sumit-m/buzz checkout, switches the
# stack to it and removes images and build cache nothing uses any more.
# Volumes are never pruned.
#
#   server/update-relay.sh        (pull the checkout first if you want news)
set -euo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
env_file="${BUZZ_SERVER_ENV:-$HOME/.config/buzz-server/.env}"

tag="$("$here/build-relay-image.sh")"
current="$(grep -oP '^BUZZ_IMAGE=\K.*' "$env_file" || true)"
if [[ "$tag" != "$current" ]]; then
  sed -i "s|^BUZZ_IMAGE=.*|BUZZ_IMAGE=$tag|" "$env_file"
  grep -q '^BUZZ_IMAGE=' "$env_file" || echo "BUZZ_IMAGE=$tag" >> "$env_file"
  echo "BUZZ_IMAGE $current -> $tag"
fi
"$here/up.sh" up -d --wait

# Dangling images only (old builds of this image, replaced tags), and build
# cache older than a week: on a Docker shared with other projects, nothing
# they still use is touched.
docker image prune -f
docker builder prune -f --filter until=168h
