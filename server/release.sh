#!/usr/bin/env bash
# Cuts a server release: tags the head of each repository's default branch
# on GitHub as server-<UTC date and time>, which starts its release workflow.
# A server takes each repository's latest release (server/vps/buzz-server).
# Needs only gh, signed in as the repositories' owner; push first.
#
#   server/release.sh [repo...]   (default: the six a server takes; a CLI
#                                 is rebuilt with its agent)
set -euo pipefail

owner="${BUZZ_GITHUB_OWNER:-sumit-m}"
repos=("$@")
((${#repos[@]})) || repos=(buzz buzz-web buzz-agents mage-agent grok-imagine-agent gpt-image-agent)
tag="server-$(date -u +%Y.%m.%d-%H%M)"

for repo in "${repos[@]}"; do
  branch="$(gh api "repos/$owner/$repo" --jq .default_branch)"
  sha="$(gh api "repos/$owner/$repo/commits/$branch" --jq .sha)"
  gh api "repos/$owner/$repo/git/refs" -f ref="refs/tags/$tag" -f sha="$sha" >/dev/null
  echo "release: $owner/$repo $tag at ${sha:0:10} ($branch)"
done
echo "release: follow them with: gh run list -R $owner/<repo> -w Release (buzz, buzz-web: 'Server release')"
