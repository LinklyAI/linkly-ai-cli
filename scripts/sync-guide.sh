#!/usr/bin/env bash
# sync-guide.sh - Refresh the bundled guide from a linkly-ai-skills guide release.
#
# The binary bundles all three parts (src/guide.rs): `linkly guide` serves the
# CLI part, and `linkly mcp` answers from the Desktop or gateway part when its
# upstream cannot. The tests replay the release's guide-cases.json, so every
# file must come from the same release.
#
# Usage: scripts/sync-guide.sh <version>     e.g. scripts/sync-guide.sh 1.0.0

set -euo pipefail

VERSION="${1:?Usage: $0 <version>}"
ROOT_DIR="$(cd "$(dirname "$0")/.." && pwd)"
TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT

gh release download "guide-v$VERSION" -R LinklyAI/linkly-ai-skills \
  -p guide-cli.json -p guide-desktop.json -p guide-gateway.json -p guide-cases.json -D "$TMP"

for audience in cli desktop gateway; do
  got=$(jq -r '"\(.schema) \(.audience) \(.version)"' "$TMP/guide-$audience.json")
  [[ "$got" == "1 $audience $VERSION" ]] || { echo "Unexpected guide-$audience.json: $got" >&2; exit 1; }
done

cp "$TMP"/guide-*.json "$ROOT_DIR/guide/"
echo "Guide $VERSION synced. Run: cargo test guide"
