#!/usr/bin/env bash
# Build the FoundryPDM server image from the last commit, and optionally save it to a file.
#
# It uses upstream's self-contained build: docker/Dockerfile.standalone, with the repository root
# as the build context. It needs no sibling checkout and no GPU. The build reads the committed
# files only (git archive HEAD). Uncommitted files, and this kit's local settings and keys, never
# enter the image.
#
# Usage: bash deploy/build-image.sh [tag] [output folder]
#   tag            the image is foundrypdm-server:<tag>. Default: the short commit hash.
#   output folder  if given, the image is saved there as foundrypdm-server-<tag>.tar.gz, with a
#                  .sha256 beside it. Copy that file to the server (DEPLOY.md, step 2).
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
repo=$(cd "$here/.." && pwd)
command -v docker >/dev/null 2>&1 || { echo "docker not found" >&2; exit 1; }
[ -f "$repo/docker/Dockerfile.standalone" ] || { echo "no docker/Dockerfile.standalone in $repo" >&2; exit 1; }

commit=$(git -C "$repo" rev-parse --short=12 HEAD)
tag=${1:-$commit}
out=${2:-}
image="foundrypdm-server:$tag"

if [ -n "$(git -C "$repo" status --porcelain --untracked-files=no)" ]; then
    echo "note: uncommitted changes are not in the image. The image is built from $commit." >&2
fi

git -C "$repo" archive --format=tar HEAD \
    | docker build -f docker/Dockerfile.standalone --build-arg PDM_GIT_COMMIT="$commit" -t "$image" -

echo "image: $image"
if [ -n "$out" ]; then
    mkdir -p "$out"
    out=$(cd "$out" && pwd)
    file="$out/foundrypdm-server-$tag.tar.gz"
    docker save "$image" | gzip > "$file"
    (cd "$out" && sha256sum "$(basename "$file")" > "$(basename "$file").sha256")
    echo "file:  $file ($(du -h "$file" | cut -f1)), and its .sha256"
fi
echo "Set FOUNDRYPDM_IMAGE=$image in .env."
