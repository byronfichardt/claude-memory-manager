#!/usr/bin/env bash
# Generate the `latest.json` manifest the Tauri updater reads.
#
# Kept so the usual command still works; the work is done by the Node script
# next to this file, which runs on macOS and Windows alike and needs no jq.
#
# Usage:
#   scripts/generate-latest-json.sh <version> [release-notes]
# Example:
#   scripts/generate-latest-json.sh 0.2.2 "Bug fixes and auto-updater."

set -euo pipefail

exec node "$(dirname "$0")/generate-latest-json.mjs" "$@"
