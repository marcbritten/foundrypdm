#!/bin/sh
# Install the newest Dutchman Convert release (the native CAD → SolidCraft
# feature-tree converter) at image build time. Usage:
#   sh docker/install-dutchman.sh [arch] [dest]      arch: x86_64 | aarch64
# The image is only a starting point: at runtime the server keeps pulling the
# newest release on its own (System › Dutchman; PDM_DUTCHMAN_UPDATE=0 opts out),
# and a conversion job installs it on demand when the binary is missing.
#
# WITH_DUTCHMAN=0 leaves Dutchman out of the image: the tool starts off in
# Settings › System (the server records the exclusion from
# /etc/pdm/excluded-tools) and a host admin can turn it on later, downloading
# it at runtime.
set -eu
if [ "${WITH_DUTCHMAN:-1}" = "0" ]; then
  echo "install-dutchman: skipped (WITH_DUTCHMAN=0)"
  # Record the exclusion for the server (best effort: the file may live in an
  # image layer this run cannot write).
  { mkdir -p /etc/pdm && echo dutchman >> /etc/pdm/excluded-tools; } 2>/dev/null || true
  exit 0
fi
arch=${1:-$(uname -m)}
dest=${2:-/usr/local/bin/dutchman}
# The release repo: upstream by default; a pinned fork (e.g. a feature branch
# ahead of upstream) via PDM_DUTCHMAN_REPO, the same variable the server's
# runtime updater reads. (rev 2: honor the repo override + write the marker)
repo=${PDM_DUTCHMAN_REPO:-dutchman-cad/dutchman}
case "$arch" in
  x86_64|amd64) target=x86_64-unknown-linux-gnu ;;
  aarch64|arm64) target=aarch64-unknown-linux-gnu ;;
  *) echo "install-dutchman: unsupported arch '$arch'" >&2; exit 1 ;;
esac
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT HUP INT TERM
tag=$(curl --fail --silent --location \
    "https://api.github.com/repos/$repo/releases/latest" \
  | sed -n 's/.*"tag_name"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' | head -n1)
[ -n "$tag" ] || { echo "install-dutchman: no releases published yet" >&2; exit 1; }
version=${tag#v}
base="https://github.com/$repo/releases/download/$tag"
# The versioned asset carries its .sha256 sidecar; the unversioned README name
# is the fallback.
name="dutchman-$version-$target.tar.gz"
curl --fail --location --retry 3 --output "$work/$name" "$base/$name" \
  || { name="dutchman-$target.tar.gz"; curl --fail --location --retry 3 --output "$work/$name" "$base/$name"; }
curl --fail --location --retry 3 --output "$work/$name.sha256" "$base/$name.sha256"
want=$(head -n1 "$work/$name.sha256" | cut -d' ' -f1 | tr 'A-F' 'a-f')
got=$(sha256sum "$work/$name" | cut -d' ' -f1)
[ "$want" = "$got" ] || { echo "install-dutchman: sha256 mismatch ($want != $got)" >&2; exit 1; }
tar xzf "$work/$name" -C "$work"
bin=$(find "$work" -type f -name dutchman | head -n1)
[ -n "$bin" ] || { echo "install-dutchman: archive holds no dutchman binary" >&2; exit 1; }
mkdir -p "$(dirname "$dest")"
install -m 0755 "$bin" "$dest"
# Record where the binary came from so the runtime treats it as satisfying the
# "latest" channel (marker = tag) instead of re-pulling on every boot.
printf '{"channel":"latest","tag":"%s","marker":"%s","repo":"%s"}' "$tag" "$tag" "$repo" > "$dest.info"
echo "install-dutchman: $tag installed at $dest (from $repo)"
