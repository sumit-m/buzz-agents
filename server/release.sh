#!/usr/bin/env bash
# Cuts a server release: tags the head of each repository's default branch
# on GitHub as <prefix>-<UTC date and time>, which starts its release
# workflow: relay (buzz), web, agents, mage, imagine, gpt-image, and
# <harness>-cli for a CLI repository.
# A server takes each repository's latest release (server/vps/buzz-server).
# Needs only gh, signed in as the repositories' owner; push first.
#
#   server/release.sh [repo...]   (default: the seven a server takes; a CLI
#                                 is rebuilt with its agent)
set -euo pipefail

owner="${BUZZ_GITHUB_OWNER:-sumit-m}"
repos=("$@")
((${#repos[@]})) || repos=(buzz-board buzz buzz-web buzz-agents mage-agent grok-imagine-agent gpt-image-agent)
stamp="$(date -u +%Y.%m.%d-%H%M)"
declare -A prefix=(
  [buzz]=relay [buzz-web]=web [buzz-agents]=agents [buzz-board]=board
  [mage-agent]=mage [grok-imagine-agent]=imagine [gpt-image-agent]=gpt-image
  [mage-cli]=mage-cli [grok-imagine-cli]=imagine-cli [gpt-image-cli]=gpt-image-cli
)

for repo in "${repos[@]}"; do
  [[ -n "${prefix[$repo]:-}" ]] || { echo "release: $repo has no tag prefix" >&2; exit 1; }
  tag="${prefix[$repo]}-$stamp"
  branch="$(gh api "repos/$owner/$repo" --jq .default_branch)"
  sha="$(gh api "repos/$owner/$repo/commits/$branch" --jq .sha)"
  gh api "repos/$owner/$repo/git/refs" -f ref="refs/tags/$tag" -f sha="$sha" >/dev/null
  echo "release: $owner/$repo $tag at ${sha:0:10} ($branch)"
done
echo "release: follow them with: gh run list -R $owner/<repo> -w Release (buzz, buzz-web, buzz-board: 'Server release')"
