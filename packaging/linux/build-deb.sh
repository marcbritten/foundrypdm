#!/usr/bin/env bash
# Build a Debian/Ubuntu .deb package for FoundryPDM from built binaries and static portal assets.
#
# Usage:
#   bash packaging/linux/build-deb.sh [options]
#     --version <ver>     Package version (default: workspace version from Cargo.toml)
#     --arch <arch>       Debian arch: amd64 or arm64 (default: host dpkg arch or uname -m)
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

default_arch() {
    case "$(uname -m)" in
        x86_64|amd64) echo amd64 ;;
        aarch64|arm64) echo arm64 ;;
        *) echo "unsupported host architecture: $(uname -m)" >&2; exit 1 ;;
    esac
}

version=$(default_version)
arch=$(default_arch)
bin_dir="$repo/target/release"
portal_dir="$repo/crates/pdm-api/static"
out_dir="$repo/dist"

while [ $# -gt 0 ]; do
    case "$1" in
        --version) version=$2; shift 2 ;;
        --arch) arch=$2; shift 2 ;;
        --bin-dir) bin_dir=$2; shift 2 ;;
        --portal-dir) portal_dir=$2; shift 2 ;;
        --out-dir) out_dir=$2; shift 2 ;;
        -h|--help)
            sed -n '2,10p' "$0"
            exit 0
            ;;
        *) echo "unknown option: $1" >&2; exit 2 ;;
    esac
done

[[ "$version" =~ ^[0-9A-Za-z.+~-]+$ ]] || { echo "invalid deb version: $version" >&2; exit 2; }
case "$arch" in
    amd64|arm64) ;;
    *) echo "unsupported arch: $arch (use amd64 or arm64)" >&2; exit 2 ;;
esac
command -v dpkg-deb >/dev/null 2>&1 || { echo "dpkg-deb not found" >&2; exit 1; }
[ -x "$bin_dir/pdm-server" ] || { echo "missing executable: $bin_dir/pdm-server" >&2; exit 1; }
[ -x "$bin_dir/pdm-cli" ] || { echo "missing executable: $bin_dir/pdm-cli" >&2; exit 1; }
[ -d "$portal_dir" ] || { echo "missing portal dir: $portal_dir" >&2; exit 1; }

stage=$(mktemp -d)
trap 'rm -rf "$stage"' EXIT

root="$stage/foundrypdm_${version}_${arch}"
mkdir -p \
    "$root/DEBIAN" \
    "$root/usr/bin" \
    "$root/usr/sbin" \
    "$root/usr/share/foundrypdm/portal" \
    "$root/lib/systemd/system"

install -m 755 "$bin_dir/pdm-server" "$root/usr/bin/pdm-server"
install -m 755 "$bin_dir/pdm-cli" "$root/usr/bin/pdm-cli"
for opt in sparrow solidcraft-cli; do
    if [ -x "$bin_dir/$opt" ]; then
        install -m 755 "$bin_dir/$opt" "$root/usr/bin/$opt"
    fi
done

cp -a "$portal_dir/." "$root/usr/share/foundrypdm/portal/"
find "$root/usr/share/foundrypdm/portal" -type d -exec chmod 755 {} +
find "$root/usr/share/foundrypdm/portal" -type f -exec chmod 644 {} +

install -m 755 "$here/deb/foundrypdm-env-init" "$root/usr/share/foundrypdm/foundrypdm-env-init"
install -m 755 "$deploy/backup.sh" "$root/usr/share/foundrypdm/backup.sh"
install -m 755 "$deploy/restore.sh" "$root/usr/share/foundrypdm/restore.sh"
install -m 644 "$deploy/pdm.env.example" "$root/usr/share/foundrypdm/pdm.env.example"
install -m 644 "$deploy/host/foundrypdm.env.example" "$root/usr/share/foundrypdm/foundrypdm.env.example"

install -m 755 "$here/deb/foundrypdm-cli" "$root/usr/sbin/foundrypdm-cli"

install -m 644 "$here/deb/foundrypdm-server.service" "$root/lib/systemd/system/foundrypdm-server.service"
install -m 644 "$here/deb/foundrypdm-backup.service" "$root/lib/systemd/system/foundrypdm-backup.service"
install -m 644 "$here/deb/foundrypdm-backup.timer" "$root/lib/systemd/system/foundrypdm-backup.timer"

sed \
    -e "s/@VERSION@/$version/g" \
    -e "s/@ARCH@/$arch/g" \
    "$here/deb/control.in" > "$root/DEBIAN/control"
install -m 755 "$here/deb/postinst" "$root/DEBIAN/postinst"
install -m 755 "$here/deb/prerm" "$root/DEBIAN/prerm"
install -m 755 "$here/deb/postrm" "$root/DEBIAN/postrm"

mkdir -p "$out_dir"
out_dir=$(cd "$out_dir" && pwd)
deb="$out_dir/foundrypdm_${version}_${arch}.deb"
dpkg-deb --build --root-owner-group "$root" "$deb"
(cd "$out_dir" && sha256sum "$(basename "$deb")" > "$(basename "$deb").sha256")
echo "built: $deb"
echo "sha256: $deb.sha256"
