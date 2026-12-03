#!/usr/bin/env bash
# sync-guide.sh - Refresh the bundled guide from a linkly-ai-skills guide release.
#
# The binary bundles all three parts (src/guide.rs): `linkly guide` serves the
# CLI part, and `linkly mcp` answers from the Desktop or gateway part when its
# upstream cannot. The tests replay the release's guide-cases.json, so every
# file must come from the same release.
#
# scripts/release.sh runs it before every release, so a release always carries
# the newest guide.
#
# Usage: scripts/sync-guide.sh [version]     default: the newest guide release

set -euo pipefail

ROOT_DIR="$(cd "$(dirname "$0")/.." && pwd)"
REPO=LinklyAI/linkly-ai-skills

VERSION="${1:-}"
if [[ -z "$VERSION" ]]; then
  VERSION=$(gh release list -R "$REPO" --limit 100 --json tagName --jq '.[].tagName' \
    | grep -E '^guide-v[0-9]+\.[0-9]+\.[0-9]+$' | sed 's/^guide-v//' | sort -t. -k1,1n -k2,2n -k3,3n | tail -1)
  [[ -n "$VERSION" ]] || { echo "No guide release found in $REPO" >&2; exit 1; }
fi

TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT

gh release download "guide-v$VERSION" -R "$REPO" \
  -p guide-cli.json -p guide-desktop.json -p guide-gateway.json -p guide-cases.json -D "$TMP"

for audience in cli desktop gateway; do
  got=$(jq -r '"\(.schema) \(.audience) \(.version)"' "$TMP/guide-$audience.json")
  [[ "$got" == "1 $audience $VERSION" ]] || { echo "Unexpected guide-$audience.json: $got" >&2; exit 1; }
done

cp "$TMP"/guide-*.json "$ROOT_DIR/guide/"
if git -C "$ROOT_DIR" diff --quiet -- guide/; then
  echo "Guide $VERSION: already bundled."
else
  echo "Guide $VERSION synced. Run: cargo test guide"
fi
