#!/usr/bin/env bash
# Restore the FoundryPDM server from a backup made by backup.sh.
#
# Usage: bash restore.sh <backup folder> [dump file] [--replace] [--skip-bad-files]
#   <backup folder>  PDM_BACKUP_DIR, or a copy of it (db/ and blobs/)
#   [dump file]      a dump in it; the newest when left out
#   --replace        needed when this server already holds users or files. A dump of what is
#                    here now is made first (db/pre-restore-<UTC time>.dump in the backup folder).
#   --skip-bad-files leave out a stored file whose content does not match its SHA-256 name.
#
# The image (or the host install's release) should be the one that made the backup, or newer: the
# server updates an older database when it starts, but doesn't know a newer one (DEPLOY.md,
# "Upgrading").
#
# Like backup.sh, it serves both Docker (a .env beside it) and a host install
# (/etc/foundrypdm/foundrypdm.env, run as root from /opt/foundrypdm).
set -Eeuo pipefail
export MSYS_NO_PATHCONV=1    # Git Bash on Windows: leave container paths alone
here=$PWD
# An absolute path as given (/... on Linux; C:/... in Git Bash on Windows), else from where this ran.
abs() { case "$1" in /* | [A-Za-z]:[/\\]*) echo "$1" ;; *) echo "$here/$1" ;; esac; }
cd "$(dirname "$0")"
umask 077
if [ -f .env ]; then
    runtime=docker
elif [ -f /etc/foundrypdm/foundrypdm.env ]; then
    runtime=host
    [ "$(id -u)" = 0 ] || { echo "run as root" >&2; exit 1; }
else
    echo "no .env here (Docker: run init.sh first) and no /etc/foundrypdm/foundrypdm.env (host install: run deploy/host/install.sh)" >&2
    exit 1
fi

replace=0; skip_bad=0; args=()
for a in "$@"; do
    if [ "$a" = --replace ]; then replace=1
    elif [ "$a" = --skip-bad-files ]; then skip_bad=1
    else args+=("$a"); fi
done
[ ${#args[@]} -ge 1 ] || { echo "usage: bash restore.sh <backup folder> [dump file] [--replace] [--skip-bad-files]" >&2; exit 2; }
B=$(abs "${args[0]}")
if [ ${#args[@]} -ge 2 ]; then dump=$(abs "${args[1]}"); else dump=$( { ls -1t "$B"/db/pdm-*.dump 2>/dev/null || true; } | head -n 1); fi
[ -n "$dump" ] && [ -s "$dump" ] || { echo "no dump found in $B/db" >&2; exit 1; }
[ -d "$B/blobs" ] || { echo "no blobs/ folder in $B" >&2; exit 1; }
dc() { docker compose "$@"; }
# A PostgreSQL program run against the PDM's database server: in its container as the pdm user
# (Docker), or as the postgres user (a host install).
pgc() {
    local prog=$1; shift
    if [ "$runtime" = docker ]; then dc exec -T postgres "$prog" -U pdm "$@"; else runuser -u postgres -- "$prog" "$@"; fi
}
# A count from the database, or "?" when it can't be read; "?" is never taken for "nothing here".
count() {
    local n
    n=$(pgc psql -X -d pdm -tAc "SELECT count(*) FROM $1" 2>/dev/null) && [[ "$n" =~ ^[0-9]+$ ]] \
        && echo "$n" || echo "?"
}
if [ "$runtime" = docker ]; then
    logs_db="docker compose logs postgres"; logs_server="docker compose logs pdm"
    db_start() { dc up -d postgres; }
    server_stop() { dc stop pdm; }
    server_start() { dc up -d pdm proxy; }
    healthy() {
        local id
        id=$(dc ps -q pdm)
        [ -n "$id" ] && [ "$(docker inspect -f '{{.State.Health.Status}}' "$id" 2>/dev/null)" = healthy ]
    }
    # Unpacks a tar stream into the stored files as the server's user, in the server's image.
    blobs_in() { dc run --rm --no-deps -T pdm tar -C /var/lib/pdm/blobs -xf - --skip-old-files; }
else
    logs_db="journalctl -u postgresql"; logs_server="journalctl -u foundrypdm-server"
    db_start() { systemctl start postgresql; }
    server_stop() { systemctl stop foundrypdm-server; }
    server_start() { systemctl start foundrypdm-server; }
    listen=$(sed -n 's/^PDM_LISTEN=//p' /etc/foundrypdm/foundrypdm.env | tail -n 1); listen=${listen:-0.0.0.0:8080}
    host=${listen%:*}; port=${listen##*:}
    [ "$host" = 0.0.0.0 ] && host=127.0.0.1
    healthy() {
        timeout 5 bash -c "exec 3<>/dev/tcp/$host/$port && printf 'GET /healthz HTTP/1.0\r\n\r\n' >&3 && grep -q ok <&3" 2> /dev/null
    }
    blobs_in() { runuser -u pdm -- tar -C /var/lib/pdm/blobs -xf - --skip-old-files; }
fi

db_start
for _ in $(seq 1 60); do pgc pg_isready -d pdm >/dev/null 2>&1 && break; sleep 1; done
pgc pg_isready -d pdm >/dev/null 2>&1 \
    || { echo "the database didn't start: see $logs_db" >&2; exit 1; }
echo "checking the dump: $dump"
pgc pg_restore --list < "$dump" > /dev/null

# A stored file named by its SHA-256 must still match that name. backup.sh checks a file only when it
# copies the file in. This step finds a file that changed later in the backup folder.
names=$(cd "$B/blobs" && find . -maxdepth 1 -type f -printf '%f\n')
hashed=$(printf '%s\n' "$names" | LC_ALL=C grep -E '^[0-9a-f]{64}$' | LC_ALL=C sort || true)
n=$(printf '%s\n' "$hashed" | grep -c . || true)
echo "checking $n stored files against their names"
bad=""
if [ "$n" != 0 ]; then
    bad=$(cd "$B/blobs" && printf '%s\n' "$hashed" | xargs -r sha256sum \
        | awk '{ f = $2; sub(/^\*/, "", f); if ($1 != f) print f }') \
        || { echo "could not read the stored files in $B/blobs" >&2; exit 1; }
fi
nbad=0
if [ -n "$bad" ]; then nbad=$(printf '%s\n' "$bad" | grep -c . || true); fi
skipped=0
if [ "$nbad" != 0 ]; then
    echo "$nbad stored files do not match their names:" >&2
    printf '%s\n' "$bad" | sed -n '1,20s/^/  /p' >&2
    if [ "$nbad" -gt 20 ]; then echo "  and $((nbad - 20)) more" >&2; fi
    if [ "$skip_bad" != 1 ]; then
        echo "Nothing was changed. Take these files from another copy of the backup, or add --skip-bad-files to restore without them." >&2
        exit 1
    fi
    echo "These files will not be restored." >&2
    skipped=$nbad
fi

users=$(count users); files=$(count file_blobs)
if [ "$users" != 0 ] || [ "$files" != 0 ]; then
    if [ "$replace" != 1 ]; then
        if [ "$users" = "?" ] || [ "$files" = "?" ]; then
            echo "Can't tell whether this server holds data (its tables can't be read). Add --replace to restore over it; what is there is saved first." >&2
        else
            echo "This server holds $users users and $files stored files. Add --replace to overwrite them." >&2
        fi
        exit 1
    fi
    safety="$B/db/pre-restore-$(date -u +%Y%m%dT%H%M%SZ).dump"
    pgc pg_dump -d pdm -Fc > "$safety"
    echo "what was here is saved in $safety"
fi

echo "stopping the server"
server_stop
echo "restoring the database"
# Made again with the encoding and sorting it had (UTF-8, en_US), not the cluster's default: in a
# host install that default may be SQL_ASCII (deploy/host/install.sh).
enc=""; coll=""; ctype=""
read -r enc coll ctype < <(pgc psql -X -d postgres -tA -F ' ' \
    -c "SELECT pg_encoding_to_char(encoding), datcollate, datctype FROM pg_database WHERE datname = 'pdm'" || true) || true
if [[ "${enc:-}" =~ ^[A-Za-z0-9_]+$ && "${coll:-}" =~ ^[A-Za-z0-9_.@-]+$ && "${ctype:-}" =~ ^[A-Za-z0-9_.@-]+$ ]]; then
    create="CREATE DATABASE pdm OWNER pdm TEMPLATE template0 ENCODING '$enc' LC_COLLATE '$coll' LC_CTYPE '$ctype'"
else
    create="CREATE DATABASE pdm OWNER pdm TEMPLATE template0 ENCODING 'UTF8'"
fi
pgc psql -X -q -d postgres -c "DROP DATABASE IF EXISTS pdm WITH (FORCE)" -c "$create"
# --role: the tables belong to pdm also when the postgres user restores them (the host install).
pgc pg_restore -d pdm --no-owner --role=pdm --exit-on-error --single-transaction < "$dump"
echo "restoring the stored files"
if [ "$skipped" = 0 ]; then
    tar -C "$B/blobs" -cf - . | blobs_in
else
    tmp=$(mktemp -d)
    trap 'rm -rf "$tmp"' EXIT
    printf '%s\n' "$bad" > "$tmp/bad"
    (cd "$B/blobs" && find . -type f -printf '%P\n') > "$tmp/all"
    LC_ALL=C grep -v -x -F -f "$tmp/bad" "$tmp/all" > "$tmp/keep" || [ $? = 1 ]
    if [ -s "$tmp/keep" ]; then tar -C "$B/blobs" -cf - -T "$tmp/keep" | blobs_in; fi
fi

# Mail secrets sealed with the settings key need that key file to open (DEPLOY.md, "Settings key").
if [ "$runtime" = host ]; then keydef=/etc/foundrypdm/secrets/settings.key; else keydef=$PWD/secrets/settings.key; fi
keyfile=$keydef
if [ "$runtime" = host ]; then
    keyfile=$(sed -n 's/^PDM_SETTINGS_KEY_FILE=//p' /etc/foundrypdm/foundrypdm.env | tail -n 1)
    keyfile=${keyfile:-$keydef}
fi
sealed=$(pgc psql -X -d pdm -tAc "SELECT count(*) FROM organizations WHERE settings->'mail' ? 'password_sealed' OR settings->'mail' ? 'jmap_token_sealed'" 2>/dev/null) && [[ "$sealed" =~ ^[0-9]+$ ]] || sealed="?"
if [ "$sealed" = "?" ]; then
    echo "could not check for sealed mail secrets, so check the settings key file by hand before you start the server" >&2
elif [ "$sealed" != 0 ] && [ ! -e "$keyfile" ]; then
    echo "The restored database holds sealed mail secrets, but the settings key file is missing. The server starts, but mail stops. Restore the key file and restart the server, or enter the mail secrets again." >&2
elif [ "$sealed" != 0 ]; then
    echo "The restored database holds sealed mail secrets. They open only with the key that sealed them. If the server log says that saved mail secrets do not open, restore that key file and restart the server." >&2
fi

echo "starting the server"
server_start
for _ in $(seq 1 90); do healthy && break; sleep 2; done
if ! healthy; then
    echo "the database and files are restored, but the server isn't healthy after 3 minutes: see $logs_server" >&2
    exit 1
fi
echo "restored: $(count users) users, $(count file_blobs) stored files named by the database"
if [ "$skipped" != 0 ]; then
    echo "Restored without $skipped stored files that did not match their names. Downloads of those files will fail." >&2
fi
