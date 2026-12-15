#!/bin/sh
# Build the FoundryPDM panel plugin: the wasm component and the installable zip.
set -eu

cd "$(dirname "$0")"

cargo build --release --target wasm32-unknown-unknown
wasm-tools component new "${CARGO_TARGET_DIR:-target}/wasm32-unknown-unknown/release/foundrypdm_panel.wasm" -o foundrypdm-panel/foundrypdm-panel.wasm

rm -f foundrypdm-panel.zip
(
    cd foundrypdm-panel
    python3 -I -m zipfile -c ../foundrypdm-panel.zip plugin.json foundrypdm-panel.wasm tests
)

if command -v sha256sum >/dev/null 2>&1; then
    sha256sum foundrypdm-panel.zip
else
    shasum -a 256 foundrypdm-panel.zip
fi
