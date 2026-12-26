#!/usr/bin/env bash
# Install or upgrade the FoundryPDM server on one Debian 13 (or newer) host, with PostgreSQL and
# systemd. Docker is not needed on this host. Safe to run again: an upgrade, or a changed
# /etc/foundrypdm/foundrypdm.env, is the same command. INSTALL.md says how the host is set up.
#
# Usage: sudo bash /opt/foundrypdm/install.sh <foundrypdm-host-<release>.tar.gz>
#
# It:
#   - checks the release file against the .sha256 beside it, its image architecture, and that it
#     holds only the server's own paths;
#   - installs PostgreSQL and dbus from Debian (first time only; later updates come with apt upgrade);
#   - makes the pdm system user, the database and its user;
#   - puts the programs and files at the image's own paths, and the settings in /etc/foundrypdm;
#   - installs the server and backup units, starts the server and waits until it answers.
# A release that is older than the database is not refused here. The server does not check the
# database version either, so a roll back must restore the backup from before the upgrade
# (INSTALL.md, "Upgrading").
set -Eeuo pipefail
umask 022
E=/etc/foundrypdm
say() { echo "== $*"; }
die() { echo "install.sh: $*" >&2; exit 1; }
trap 'echo "install.sh: failed at line $LINENO" >&2' ERR

[ $# -eq 1 ] || die "usage: sudo bash install.sh <foundrypdm-host-<release>.tar.gz>"
rel=$(cd "$(dirname "$1")" && pwd)/$(basename "$1")
[ "$(id -u)" = 0 ] || die "run as root"
[ -s "$rel" ] || die "no release file $rel"
case "$(uname -m)" in
    x86_64) machine=amd64 ;;
    aarch64) machine=arm64 ;;
    *) die "this CPU ($(uname -m)) has no release build" ;;
esac
major=$(cut -d. -f1 /etc/debian_version 2>/dev/null || true)
{ [[ "$major" =~ ^[0-9]+$ ]] && [ "$major" -ge 13 ]; } \
    || die "needs Debian 13 or newer; /etc/debian_version: $(cat /etc/debian_version 2>/dev/null || echo none)"
[ -d /run/systemd/system ] || die "systemd is not running here"

say "the release file"
if [ -f "$rel.sha256" ]; then
    (cd "$(dirname "$rel")" && sha256sum -c --quiet "$(basename "$rel").sha256") || die "$rel does not match its .sha256"
    echo "matches its .sha256"
else
    echo "no $(basename "$rel").sha256 beside it, so it is not checked against one"
fi
odd=$(tar -tzf "$rel" | grep -vE '^(usr/local/bin/(pdm-server|pdm-cli|sparrow|solidcraft-cli)|opt/pdm/portal(/[^/].*|/)?|opt/foundrypdm(/[^/].*|/)?)$' || true)
[ -z "$odd" ] || die "the release file holds paths it should not: $(echo "$odd" | head -n 5 | tr '\n' ' ')"
[ -z "$(tar -tzf "$rel" | grep -E '(^|/)\.\.(/|$)' || true)" ] || die "the release file holds .. in a path"
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
tar -xzf "$rel" -C "$tmp" opt/foundrypdm
image_arch=$(sed -n 's/^image arch: //p' "$tmp/opt/foundrypdm/RELEASE")
[ "$image_arch" = "$machine" ] || die "the release was built for $image_arch, and this host is $machine"
sed -n '1,3p' "$tmp/opt/foundrypdm/RELEASE"

say "settings in $E"
install -d -m 755 "$E"
val() { sed -n "s/^$1=//p" "$E/foundrypdm.env" | tail -n 1; }
if [ ! -f "$E/foundrypdm.env" ]; then
    pw=$(od -An -tx1 -N24 /dev/urandom | tr -d " \n")
    sed "s/^PDM_DB_PASSWORD=.*/PDM_DB_PASSWORD=$pw/" "$tmp/opt/foundrypdm/foundrypdm.env.example" > "$E/foundrypdm.env"
    echo "made $E/foundrypdm.env, with a new database password"
fi
if [ ! -f "$E/pdm.env" ]; then
    cp "$tmp/opt/foundrypdm/pdm.env.example" "$E/pdm.env"
    echo "made $E/pdm.env from pdm.env.example"
fi
chmod 600 "$E/foundrypdm.env" "$E/pdm.env"
pw=$(val PDM_DB_PASSWORD)
listen=$(val PDM_LISTEN); listen=${listen:-127.0.0.1:8080}
upload=$(val PDM_MAX_UPLOAD_BYTES); upload=${upload:-2147483648}
backups=$(val PDM_BACKUP_DIR); backups=${backups:-/var/backups/foundrypdm}
keyfile=$(val PDM_SETTINGS_KEY_FILE); keyfile=${keyfile:-$E/secrets/settings.key}
public=$(val PDM_PUBLIC_URL)
if [ -n "$public" ]; then
    case "$public" in
        https://* | http://localhost | http://localhost[:/]* | http://127.0.0.1 | http://127.0.0.1[:/]* | 'http://[::1]' | 'http://[::1]'[:/]*) ;;
        *) die "PDM_PUBLIC_URL in $E/foundrypdm.env must start with https://, or with http:// and localhost, 127.0.0.1 or [::1]" ;;
    esac
    case "${public#*://}" in
        "" | /*) die "PDM_PUBLIC_URL in $E/foundrypdm.env must name a host after ://" ;;
    esac
    case "$public" in
        *[?#@]*) die "PDM_PUBLIC_URL in $E/foundrypdm.env must not hold ?, # or @" ;;
    esac
fi
[[ "$pw" =~ ^[A-Za-z0-9]+$ ]] || die "PDM_DB_PASSWORD in $E/foundrypdm.env must be letters and digits"
[[ "$listen" =~ ^[0-9.]+:[0-9]+$ ]] || die "PDM_LISTEN in $E/foundrypdm.env must be <IPv4 address>:<port>, e.g. 127.0.0.1:8080"
[[ "$upload" =~ ^[0-9]+$ ]] || die "PDM_MAX_UPLOAD_BYTES in $E/foundrypdm.env must be a number of bytes"
[[ "$keyfile" = /* ]] || die "PDM_SETTINGS_KEY_FILE in $E/foundrypdm.env must be an absolute path"

say "the pdm user"
if ! id pdm > /dev/null 2>&1; then
    useradd --system --home-dir /var/lib/pdm --no-create-home --shell /usr/sbin/nologin pdm
    echo "made user pdm"
fi
install -d -m 750 "$(dirname "$keyfile")"
chgrp pdm "$(dirname "$keyfile")"
# The settings key (DEPLOY.md, "Settings key"): 64 lower-case hex characters and a newline. Never
# overwritten. The server user (pdm) must own it and read it.
if [ -e "$keyfile" ]; then
    chown pdm:pdm "$keyfile"
    chmod 600 "$keyfile"
    echo "kept the settings key $keyfile (owner pdm, mode 600)"
else
    (umask 077; { od -An -tx1 -N32 /dev/urandom | tr -d ' \n'; echo; } > "$keyfile")
    chown pdm:pdm "$keyfile"
    chmod 600 "$keyfile"
    echo "made the settings key $keyfile"
fi

say "packages"
need=()
# dbus: foundrypdm-cli runs pdm-cli through systemd-run, which needs the system bus.
for p in postgresql ca-certificates locales dbus; do dpkg -s "$p" > /dev/null 2>&1 || need+=("$p"); done
if [ ${#need[@]} -gt 0 ]; then
    apt-get update -q
    DEBIAN_FRONTEND=noninteractive apt-get install -y -q --no-install-recommends "${need[@]}"
fi
# The database is UTF-8 with en_US.UTF-8 sorting, as in the Docker kit.
if ! locale -a | grep -qix 'en_US.utf8'; then
    sed -i 's/^# *\(en_US.UTF-8 UTF-8\)/\1/' /etc/locale.gen
    grep -q '^en_US.UTF-8 UTF-8' /etc/locale.gen || echo 'en_US.UTF-8 UTF-8' >> /etc/locale.gen
    locale-gen > /dev/null
fi
locale -a | grep -qix 'en_US.utf8' || die "could not make the en_US.UTF-8 locale (locale-gen)"
echo "$(runuser -u postgres -- psql --version)"

say "the database"
systemctl enable --quiet --now postgresql
# foundrypdm-cli needs the system bus. A package install does not start it on every host.
systemctl enable --quiet --now dbus.socket dbus.service
for _ in $(seq 1 60); do runuser -u postgres -- pg_isready -q && break; sleep 1; done
runuser -u postgres -- pg_isready -q || die "PostgreSQL did not start: journalctl -u postgresql"
# The password goes in on stdin, not on a command line. It holds letters and digits only.
runuser -u postgres -- psql -X -q -v ON_ERROR_STOP=1 -d postgres <<SQL
DO \$\$ BEGIN
    IF NOT EXISTS (SELECT FROM pg_roles WHERE rolname = 'pdm') THEN CREATE ROLE pdm LOGIN; END IF;
END \$\$;
ALTER ROLE pdm WITH LOGIN NOSUPERUSER NOCREATEDB NOCREATEROLE PASSWORD '$pw';
SQL
if [ "$(runuser -u postgres -- psql -X -tAc "SELECT 1 FROM pg_database WHERE datname = 'pdm'")" != 1 ]; then
    runuser -u postgres -- createdb --owner pdm --encoding UTF8 --locale en_US.UTF-8 --template template0 pdm
    echo "made database pdm (UTF-8, en_US.UTF-8)"
fi
enc=$(runuser -u postgres -- psql -X -tAc "SELECT pg_encoding_to_char(encoding) FROM pg_database WHERE datname = 'pdm'")
[ "$enc" = UTF8 ] || die "database pdm is $enc, not UTF8. If it holds nothing yet: runuser -u postgres -- dropdb pdm, then run this again"

say "the programs and files"
if systemctl is-active --quiet foundrypdm-server; then
    systemctl stop foundrypdm-server
    echo "stopped the server for the upgrade"
fi
rm -rf /opt/pdm/portal
tar -xzf "$rel" -C / --no-same-owner
install -m 755 /opt/foundrypdm/foundrypdm-cli /usr/local/sbin/foundrypdm-cli
install -d -m 750 -o pdm -g pdm /var/lib/pdm
mkdir -p /var/lib/pdm/blobs
chown pdm:pdm /var/lib/pdm/blobs
chmod 700 /var/lib/pdm/blobs
install -d -m 700 "$backups"

# What the server reads from the image and this host, from foundrypdm.env. Rewritten every time.
cat > "$E/server.env.new" <<ENV
# Written by install.sh from foundrypdm.env and the image's own settings. It is rewritten at every
# install, so change foundrypdm.env (or pdm.env) instead.
PDM_LISTEN=$listen
PDM_DATABASE_URL=postgresql://pdm:$pw@127.0.0.1:5432/pdm
PDM_STORAGE_LOCAL=/var/lib/pdm/blobs
PDM_MAX_UPLOAD_BYTES=$upload
PDM_TRUST_PROXY=1
PDM_PORTAL_DIR=/opt/pdm/portal
PDM_SPARROW_CLI=/usr/local/bin/sparrow
PDM_SETTINGS_KEY_FILE=$keyfile
ENV
# Only when the release holds the SolidCraft CLI.
[ ! -x /usr/local/bin/solidcraft-cli ] || echo "PDM_SOLVECRAFT_CLI=/usr/local/bin/solidcraft-cli" >> "$E/server.env.new"
# The public address is optional: written only when foundrypdm.env sets it.
[ -z "$public" ] || echo "PDM_PUBLIC_URL=$public" >> "$E/server.env.new"
chmod 600 "$E/server.env.new"
mv "$E/server.env.new" "$E/server.env"

say "the services"
install -m 644 /opt/foundrypdm/systemd/foundrypdm-server.service /opt/foundrypdm/systemd/foundrypdm-backup.service \
    /opt/foundrypdm/systemd/foundrypdm-backup.timer /etc/systemd/system/
systemctl daemon-reload
systemctl enable --quiet foundrypdm-server foundrypdm-backup.timer
systemctl restart foundrypdm-server
systemctl start foundrypdm-backup.timer

host=${listen%:*}; port=${listen##*:}
[ "$host" = 0.0.0.0 ] && host=127.0.0.1
answers() { timeout 5 bash -c "exec 3<>/dev/tcp/$host/$port && printf 'GET /healthz HTTP/1.0\r\n\r\n' >&3 && grep -q ok <&3" 2> /dev/null; }
echo -n "waiting for the server"
for _ in $(seq 1 90); do
    if answers; then echo " - up"; break; fi
    echo -n "."
    sleep 2
done
if ! answers; then
    echo " - not answering after 3 minutes. Its log:" >&2
    journalctl -u foundrypdm-server -n 30 --no-pager >&2 || true
    exit 1
fi
version=$(timeout 5 bash -c "exec 3<>/dev/tcp/$host/$port && printf 'GET /version HTTP/1.0\r\n\r\n' >&3 && sed -n '/^\r\?$/,\$p' <&3" | tail -n 1)
echo "version: $version"

name=$(sed -n 's/^PDM_HOSTNAME=//p' "$E/foundrypdm.env" | tail -n 1)
cat <<MSG

The server is running on $listen.
Through your reverse proxy, it is at https://${name:-<PDM_HOSTNAME>}/

First time only, make the organization and its first administrator (INSTALL.md, section 5).
Use one way only.
Setup page: open https://${name:-<PDM_HOSTNAME>}/ and enter the code from this command:
  sudo journalctl -u foundrypdm-server --no-pager | grep "first-run setup" | tail -n 1
Or, on the host:
  foundrypdm-cli create-org --name "<organization name>"
  foundrypdm-cli create-user --org "<organization name>" --email <you@...> \\
      --display-name "<your name>" --role admin --password='<a password>'
MSG
