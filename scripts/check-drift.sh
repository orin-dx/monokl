#!/usr/bin/env bash
# Fails when a copy of a fact disagrees with its owner. Owners:
#   Callisto version and plugin commit: .prototools
set -euo pipefail

cd "$(dirname "$0")/.."

status=0
fail() {
  echo "drift: $1" >&2
  status=1
}

version=$(sed -n 's/^callisto = "\([0-9][0-9.]*\)"$/\1/p' .prototools)
commit=$(sed -n 's|.*orin-dx/callisto/\([0-9a-f]\{40\}\)/.*|\1|p' .prototools)
[[ -n "$version" ]] || fail ".prototools has no callisto version"
[[ -n "$commit" ]] || fail ".prototools has no callisto plugin commit"

for file in .github/workflows/*.yml; do
  # The setup-callisto action installs the release its pinned commit belongs to, so the `# vX.Y.Z` comment after the
  # pin is the only place a workflow spells the version.
  while read -r found; do
    [[ "$found" == "$version" ]] || fail "$file spells callisto v$found; .prototools pins $version"
  done < <(grep -oE 'orin-dx/callisto/[^@ ]*@[0-9a-f]{40} # v[0-9]+\.[0-9]+\.[0-9]+' "$file" | sed 's/.*# v//')
  if grep -qE 'callisto@[0-9]+\.[0-9]+\.[0-9]+' "$file"; then
    fail "$file spells a callisto@X.Y.Z version; Callisto 0.24 pins write # vX.Y.Z and setup-callisto takes no version input"
  fi
  while read -r found; do
    [[ "$found" == "$commit" ]] || fail "$file pins orin-dx/callisto at $found; .prototools pins $commit"
  done < <(grep -o 'orin-dx/callisto/[^@ ]*@[0-9a-f]\{40\}' "$file" | sed 's/.*@//')
done

exit "$status"
