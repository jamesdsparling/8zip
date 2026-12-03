#!/bin/sh
# Project checks (issues, format, lint, tests). Exit non-zero on failure. tools/e2e/all.sh is run separately.
set -e
cd "$(git rev-parse --show-toplevel)"
if command -v team >/dev/null; then team lint; fi
nix develop -c sh -ec 'cargo fmt --check; cargo clippy -q --all-targets -- -D warnings; cargo test -q'
