#!/usr/bin/env bash
# Usage: GN=/path/to/gn bash import.sh <fresh-store> <single-tip.git> <benchmark-key>
set -euo pipefail
store=$(realpath -m "$1"); repo=$(realpath "$2"); key=$(realpath "$3")
[[ ! -e $store ]] || { echo "Store must be fresh: $store" >&2; exit 1; }
args=(--config "signing.key='$key'" --config "user.name='Bench'" --config "user.email='bench@example.org'" --config "debug.commit-timestamp='2026-01-01T00:00:00Z'" -S "file://$store")
"${GN:-gn}" "${args[@]}" workspace create bench >&2
"${GN:-gn}" "${args[@]}" -W bench git fetch --remote "$repo" >&2
node "$(dirname "$0")/${MEASURE:-measure-composite.mjs}" "$store" "$repo"
