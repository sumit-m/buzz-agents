#!/usr/bin/env bash
# Switches the stack to the latest relay release's image, as `buzz-server
# update` does on a server, then removes the image it replaced and images
# and build cache nothing uses any more. Volumes are never pruned.
#
#   server/update-relay.sh            the latest release's image from ghcr.io
#   server/update-relay.sh --build    an image built from the sumit-m/buzz
#                                     checkout (pull it first if you want news)
set -euo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
env_file="${BUZZ_SERVER_ENV:-$HOME/.config/buzz-server/.env}"
owner_repo="${BUZZ_GITHUB_OWNER:-sumit-m}"

# The latest release's tag, from where github.com redirects.
latest_tag() {
  curl -fsSI --retry 3 "https://github.com/$owner_repo/buzz/releases/latest" |
    awk 'tolower($1) == "location:" {n = split($2, p, "/"); print p[n]}' | tr -d '\r'
}

released_image() {
  local tag image
  tag="$(latest_tag)"
  [[ "$tag" == relay-[0-9]* ]] || { echo "update-relay: no relay release found (got '$tag')" >&2; exit 1; }
  image="$(curl -fsSL --retry 3 "https://github.com/$owner_repo/buzz/releases/download/$tag/relay-image.txt")"
  echo "update-relay: $tag" >&2
  # The image is public: an empty Docker config pulls it without the
  # credential helper, which WSL shells without Windows interop can't run.
  if ! docker image inspect "$image" >/dev/null 2>&1; then
    local config
    config="$(mktemp -d)"
    echo '{}' >"$config/config.json"
    DOCKER_CONFIG="$config" docker pull -q "$image" >&2
    rm -rf "$config"
  fi
  echo "$image"
}

case "${1:-}" in
  "") image="$(released_image)" ;;
  --build) image="$("$here/build-relay-image.sh")" ;;
  *) echo "usage: update-relay.sh [--build]" >&2; exit 2 ;;
esac

current="$(grep -oP '^BUZZ_IMAGE=\K.*' "$env_file" || true)"
if [[ "$image" != "$current" ]]; then
  sed -i "s|^BUZZ_IMAGE=.*|BUZZ_IMAGE=$image|" "$env_file"
  grep -q '^BUZZ_IMAGE=' "$env_file" || echo "BUZZ_IMAGE=$image" >> "$env_file"
  echo "BUZZ_IMAGE $current -> $image"
fi
"$here/up.sh" up -d --wait

# The replaced image is tagged or pulled by digest, so pruning wouldn't take
# it. Then dangling images only, and build cache older than a week: on a
# Docker shared with other projects, nothing they still use is touched.
if [[ -n "$current" && "$current" != "$image" ]]; then
  docker image rm "$current" >/dev/null 2>&1 || true
fi
docker image prune -f
docker builder prune -f --filter until=168h
