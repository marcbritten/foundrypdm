#!/usr/bin/env bash
# Assemble FoundryPDM.app (and optionally a .dmg on macOS).
#
# Usage:
#   bash packaging/macos/build-app.sh [options]
#     --version <ver>     App version (default: workspace version from Cargo.toml)
#     --bin-dir <dir>     Directory holding pdm-server and pdm-cli (default: target/release)
#     --portal-dir <dir>  Portal static files directory (default: crates/pdm-api/static)
#     --out-dir <dir>     Output directory (default: dist)
#     --dmg               Build a .dmg disk image (requires macOS hdiutil)
#     --no-dmg            Only build FoundryPDM.app (default)
set -euo pipefail

here=$(cd "$(dirname "$0")" && pwd)
repo=$(cd "$here/../.." && pwd)
deploy="$repo/deploy"

default_version() {
    sed -n '/^\[workspace.package\]/,/^\[/{s/^version = "\([^"]*\)".*/\1/p;}' "$repo/Cargo.toml" | head -n 1
}

version=$(default_version)
bin_dir="$repo/target/release"
portal_dir="$repo/crates/pdm-api/static"
out_dir="$repo/dist"
make_dmg=0

while [ $# -gt 0 ]; do
    case "$1" in
        --version) version=$2; shift 2 ;;
        --bin-dir) bin_dir=$2; shift 2 ;;
        --portal-dir) portal_dir=$2; shift 2 ;;
        --out-dir) out_dir=$2; shift 2 ;;
        --dmg) make_dmg=1; shift ;;
        --no-dmg) make_dmg=0; shift ;;
        -h|--help)
            sed -n '2,10p' "$0"
            exit 0
            ;;
        *) echo "unknown option: $1" >&2; exit 2 ;;
    esac
done

[ -x "$bin_dir/pdm-server" ] || { echo "missing executable: $bin_dir/pdm-server" >&2; exit 1; }
[ -x "$bin_dir/pdm-cli" ] || { echo "missing executable: $bin_dir/pdm-cli" >&2; exit 1; }
[ -d "$portal_dir" ] || { echo "missing portal dir: $portal_dir" >&2; exit 1; }

mkdir -p "$out_dir"
out_dir=$(cd "$out_dir" && pwd)
app="$out_dir/FoundryPDM.app"
rm -rf "$app"

mkdir -p \
    "$app/Contents/MacOS" \
    "$app/Contents/Resources/portal" \
    "$app/Contents/Resources/config" \
    "$app/Contents/Resources/scripts" \
    "$app/Contents/Resources/launchd"

sed "s/@VERSION@/$version/g" "$here/Info.plist.in" > "$app/Contents/Info.plist"
install -m 755 "$here/FoundryPDM" "$app/Contents/MacOS/FoundryPDM"
install -m 755 "$bin_dir/pdm-server" "$app/Contents/MacOS/pdm-server"
install -m 755 "$bin_dir/pdm-cli" "$app/Contents/MacOS/pdm-cli"
for opt in sparrow solidcraft-cli; do
    if [ -x "$bin_dir/$opt" ]; then
        install -m 755 "$bin_dir/$opt" "$app/Contents/MacOS/$opt"
    fi
done

cp -a "$portal_dir/." "$app/Contents/Resources/portal/"
install -m 644 "$deploy/pdm.env.example" "$app/Contents/Resources/config/pdm.env.example"
install -m 755 "$here/foundrypdm-cli" "$app/Contents/Resources/scripts/foundrypdm-cli"
install -m 755 "$here/backup.sh" "$app/Contents/Resources/scripts/backup.sh"
install -m 755 "$here/restore.sh" "$app/Contents/Resources/scripts/restore.sh"
install -m 644 "$here/com.foundrypdm.server.plist.in" "$app/Contents/Resources/launchd/com.foundrypdm.server.plist.in"

echo "built: $app"

if [ "$make_dmg" = "1" ]; then
    command -v hdiutil >/dev/null 2>&1 || { echo "hdiutil not found (DMG creation requires macOS)" >&2; exit 1; }
    arch=$(uname -m)
    dmg="$out_dir/FoundryPDM-${version}-macos-${arch}.dmg"
    rm -f "$dmg" "$dmg.sha256"
    stage=$(mktemp -d)
    trap 'rm -rf "$stage"' EXIT
    cp -a "$app" "$stage/FoundryPDM.app"
    ln -s /Applications "$stage/Applications"
    hdiutil create -volname "FoundryPDM" -srcfolder "$stage" -ov -format UDZO "$dmg"
    (cd "$out_dir" && shasum -a 256 "$(basename "$dmg")" > "$(basename "$dmg").sha256")
    echo "built: $dmg"
fi
