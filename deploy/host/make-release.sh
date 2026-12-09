#!/usr/bin/env bash
# Pack the FoundryPDM server for a host install. The server's files come out of the image, at the
# image's own paths, so the host runs what the image ran. The install kit goes in beside them, at
# /opt/foundrypdm. The result is one release file and its .sha256. install.sh installs it.
#
# Usage: bash deploy/host/make-release.sh <image> <release name> [output folder]
#   image          the image that deploy/build-image.sh made, e.g. foundrypdm-server:<tag>
#   release name   a short name for this release, e.g. 0.1.0. Letters, digits, dots and dashes.
#   output folder  where the release file goes. Default: the current folder.
# Writes foundrypdm-host-<release name>.tar.gz and its .sha256.
set -euo pipefail
usage() { echo "usage: bash deploy/host/make-release.sh <image> <release name> [output folder]" >&2; exit 2; }
[ $# -ge 2 ] || usage
image=$1
release=$2
out=${3:-.}
[[ "$release" =~ ^[A-Za-z0-9._-]+$ ]] || { echo "the release name may hold letters, digits, dots and dashes only" >&2; exit 2; }
command -v docker >/dev/null 2>&1 || { echo "docker not found" >&2; exit 1; }
docker image inspect "$image" > /dev/null 2>&1 || { echo "no image $image here" >&2; exit 1; }

here=$(cd "$(dirname "$0")" && pwd)
deploy=$(cd "$here/.." && pwd)
name="foundrypdm-host-$release"
mkdir -p "$out"
out=$(cd "$out" && pwd)

# The kit's files, as they go to /opt/foundrypdm. backup.sh, restore.sh and pdm.env.example come
# from deploy/, the Docker kit, so both kits share them.
kit=$(mktemp -d)
trap 'rm -rf "$kit"' EXIT
mkdir -p "$kit/systemd"
cp "$here/install.sh" "$here/foundrypdm-cli" "$here/foundrypdm.env.example" "$kit/"
cp "$here"/systemd/foundrypdm-* "$kit/systemd/"
cp "$deploy/backup.sh" "$deploy/restore.sh" "$deploy/pdm.env.example" "$kit/"
kit_commit=$(git -C "$deploy" rev-parse --short=12 HEAD 2> /dev/null || echo unknown)
{
    echo "release: $release"
    echo "image: $image"
    echo "image id: $(docker image inspect -f '{{.Id}}' "$image")"
    echo "image arch: $(docker image inspect -f '{{.Architecture}}' "$image")"
    echo "scripts: deploy/ at $kit_commit"
    echo "made: $(date -u +%FT%TZ)"
} > "$kit/RELEASE"

# Packed inside the image, as root, so the modes and owners are Linux ones. RELEASE lists the
# SHA-256 of every file. solidcraft-cli is added only when the image holds it.
docker run --rm --user 0 --network none -v "$kit:/kit:ro" --entrypoint bash "$image" -c '
set -euo pipefail
files=""
for f in usr/local/bin/pdm-server usr/local/bin/pdm-cli usr/local/bin/sparrow usr/local/bin/solidcraft-cli opt/pdm/portal; do
    [ -e "/$f" ] && files="$files $f"
done
mkdir -p /tmp/k/opt/foundrypdm/systemd
cp -r /kit/. /tmp/k/opt/foundrypdm/
find /tmp/k/opt/foundrypdm -type d -exec chmod 755 {} +
find /tmp/k/opt/foundrypdm -type f -exec chmod 644 {} +
chmod 755 /tmp/k/opt/foundrypdm/install.sh /tmp/k/opt/foundrypdm/foundrypdm-cli /tmp/k/opt/foundrypdm/backup.sh /tmp/k/opt/foundrypdm/restore.sh
{ echo "files:"; cd / && find $files -type f -print0 | sort -z | xargs -0 sha256sum; } >> /tmp/k/opt/foundrypdm/RELEASE
tar --owner=0 --group=0 --numeric-owner -czf - -C / $files -C /tmp/k opt/foundrypdm
' > "$out/$name.tar.gz.part"
mv "$out/$name.tar.gz.part" "$out/$name.tar.gz"
(cd "$out" && sha256sum "$name.tar.gz" > "$name.tar.gz.sha256")
echo "release file: $out/$name.tar.gz ($(du -h "$out/$name.tar.gz" | cut -f1)), and its .sha256"
