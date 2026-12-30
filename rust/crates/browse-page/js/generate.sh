#!/bin/sh
# Regenerates the vendored page scripts from their TypeScript sources (requires only bun):
#   naming.js           rust/crates/browse-page/js/src/naming.ts
#   capture.js          rust/crates/browse-page/js/src/browser-capture.ts (embeds naming)
#
# To also refresh injected-script.js (Playwright's InjectedScript, Apache-2.0, pinned to patchright-core@1.63.0),
# pass --injected <path-to-patchright-core> or set PATCHRIGHT_CORE (e.g. from a temporary `npm install patchright-core@1.63.0`).
# Pass --check to verify capture.js and naming.js match src/ without writing.
# Run from anywhere: rust/crates/browse-page/js/generate.sh [--check] [--injected <dir>]
set -eu
here=$(cd "$(dirname "$0")" && pwd)
repo=$(cd "$here/../../../.." && pwd)
exec bun "$repo/scripts/gen-snapshot-js.ts" "$@"
