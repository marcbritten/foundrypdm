#!/usr/bin/env bash
# Build an RPM package for FoundryPDM (Fedora / RHEL / AlmaLinux / Rocky Linux).
#
# Usage:
#   bash packaging/linux/build-rpm.sh [options]
#     --version <ver>     Package version (default: workspace version from Cargo.toml)
#     --bin-dir <dir>     Directory holding pdm-server and pdm-cli (default: target/release)
#     --portal-dir <dir>  Portal static files directory (default: crates/pdm-api/static)
#     --out-dir <dir>     Output directory (default: dist)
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

while [ $# -gt 0 ]; do
    case "$1" in
        --version) version=$2; shift 2 ;;
        --bin-dir) bin_dir=$2; shift 2 ;;
        --portal-dir) portal_dir=$2; shift 2 ;;
        --out-dir) out_dir=$2; shift 2 ;;
        -h|--help)
            sed -n '2,9p' "$0"
            exit 0
            ;;
        *) echo "unknown option: $1" >&2; exit 2 ;;
    esac
done

command -v rpmbuild >/dev/null 2>&1 || { echo "rpmbuild not found" >&2; exit 1; }
[ -x "$bin_dir/pdm-server" ] || { echo "missing executable: $bin_dir/pdm-server" >&2; exit 1; }
[ -x "$bin_dir/pdm-cli" ] || { echo "missing executable: $bin_dir/pdm-cli" >&2; exit 1; }
[ -d "$portal_dir" ] || { echo "missing portal dir: $portal_dir" >&2; exit 1; }

topdir=$(mktemp -d)
trap 'rm -rf "$topdir"' EXIT
mkdir -p "$topdir"/{BUILD,BUILDROOT,RPMS,SOURCES,SPECS,SRPMS}

cp "$bin_dir/pdm-server" "$bin_dir/pdm-cli" "$topdir/SOURCES/"
with_sparrow=0
with_solidcraft_cli=0
if [ -x "$bin_dir/sparrow" ]; then
    cp "$bin_dir/sparrow" "$topdir/SOURCES/"
    with_sparrow=1
fi
if [ -x "$bin_dir/solidcraft-cli" ]; then
    cp "$bin_dir/solidcraft-cli" "$topdir/SOURCES/"
    with_solidcraft_cli=1
fi
cp -a "$portal_dir" "$topdir/SOURCES/portal"
cp "$here/deb/foundrypdm-env-init" "$here/deb/foundrypdm-cli" \
    "$here/deb/foundrypdm-server.service" "$here/deb/foundrypdm-backup.service" \
    "$here/deb/foundrypdm-backup.timer" "$topdir/SOURCES/"
cp "$deploy/backup.sh" "$deploy/restore.sh" "$deploy/pdm.env.example" \
    "$deploy/host/foundrypdm.env.example" "$topdir/SOURCES/"
cp "$here/foundrypdm.spec" "$topdir/SPECS/"

rpmbuild -bb \
    --define "_topdir $topdir" \
    --define "pdm_version $version" \
    --define "with_sparrow $with_sparrow" \
    --define "with_solidcraft_cli $with_solidcraft_cli" \
    "$topdir/SPECS/foundrypdm.spec"

mkdir -p "$out_dir"
out_dir=$(cd "$out_dir" && pwd)
find "$topdir/RPMS" -name '*.rpm' -exec cp {} "$out_dir/" \;
(cd "$out_dir" && for f in foundrypdm-"$version"*.rpm; do sha256sum "$f" > "$f.sha256"; done)
echo "built RPM(s) in $out_dir"
