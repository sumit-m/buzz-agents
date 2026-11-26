#!/usr/bin/env bash
# Builds the relay image from the sumit-m/buzz checkout and prints its tag,
# buzz-relay-fork:<commit>, with -dirty when the checkout has local changes.
# Set BUZZ_IMAGE in the server .env to it, then `server/up.sh up -d --wait`.
set -euo pipefail
BUZZ_SRC="${BUZZ_SRC:-$HOME/src/buzz-relay-build}"
cd "$BUZZ_SRC"
tag="buzz-relay-fork:$(git rev-parse --short=10 HEAD)"
git diff --quiet HEAD || tag="$tag-dirty"
docker build --target runtime -t "$tag" . >&2
echo "$tag"
