#!/usr/bin/env bash
# Regenerates docs/referensi/cli.md from `clite-rust --help`, command by command.
# Run it after adding or changing a command; CI fails while the file is out of date.
set -euo pipefail
cd "$(dirname "$0")/.."
UPDATE_CLI_REFERENCE=1 cargo test -p clite-cli --test cli_reference cli_reference_matches_the_binary -- --exact
echo "docs/referensi/cli.md updated"
