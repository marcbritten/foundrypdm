#!/usr/bin/env bash
# Back up the FoundryPDM server. Run it nightly from the systemd timer in systemd/ (Docker) or
# host/systemd/ (a host install), or run it by hand. It needs the database running. The server
# may be running or not.
#
# Usage: bash backup.sh
#
# The same script serves both ways of running the server:
#   Docker        a .env beside this script (init.sh made it). The database and the stored
#                 files are reached through docker compose.
#   Host install  /etc/foundrypdm/foundrypdm.env (made by deploy/host/install.sh), run as root
#                 from /opt/foundrypdm. PostgreSQL and /var/lib/pdm/blobs are on the host.
#
# Into PDM_BACKUP_DIR (.env, or foundrypdm.env on the host):
#   db/pdm-<UTC time>.dump  the whole database (pg_dump custom format), checked to read back.
#                           Kept PDM_BACKUP_KEEP_DAYS days, and always the newest
#                           PDM_BACKUP_KEEP_MIN of them.
#   blobs/                  a copy of every stored file. Stored files are named by their SHA-256
#                           and never change, so only new ones are copied, and each new one is
#                           checked against its name. Never pruned.
#   last-success            when the last backup worked, and what it holds.
#   last-failure            when one last failed, and at which step.
# Every database dump's files are in blobs/: the dump is taken first, and each file is stored
# before the database names it.
#
# Not in it (keep copies yourself): the settings (.env and pdm.env, or /etc/foundrypdm), certs/ (with
# the authority's key) and secrets/. The dump holds password hashes and the mail settings (with
# their secrets), so the folder is readable by its owner only. A failed backup exits non-zero
# (systemd shows it failed).
set -Eeuo pipefail
export LC_ALL=C              # one sort order for comm
export MSYS_NO_PATHCONV=1    # Git Bash on Windows: leave container paths alone
cd "$(dirname "$0")"
umask 077
if [ -f .env ]; then
    runtime=docker; settings=.env
elif [ -f /etc/foundrypdm/foundrypdm.env ]; then
    runtime=host; settings=/etc/foundrypdm/foundrypdm.env
    [ "$(id -u)" = 0 ] || { echo "run as root" >&2; exit 1; }
else
    echo "no .env here (Docker: run init.sh first) and no /etc/foundrypdm/foundrypdm.env (host install: run deploy/host/install.sh)" >&2
    exit 1
fi
val() { sed -n "s/^$1=//p" "$settings" | tail -n 1; }

B=$(val PDM_BACKUP_DIR); B=${B:-./backups}
KEEP_DAYS=$(val PDM_BACKUP_KEEP_DAYS); KEEP_DAYS=${KEEP_DAYS:-14}
KEEP_MIN=$(val PDM_BACKUP_KEEP_MIN); KEEP_MIN=${KEEP_MIN:-3}
stamp=$(date -u +%Y%m%dT%H%M%SZ)
step="start"
part=""
fail() {
    [ -n "$part" ] && rm -f -- "$part"
    echo "$(date -u +%FT%TZ) backup failed at: $step" > "$B/last-failure" 2>/dev/null || true
    echo "BACKUP FAILED at: $step" >&2
}
trap fail ERR

mkdir -p "$B/db" "$B/blobs"
chmod 700 "$B" "$B/db" "$B/blobs"

dc() { docker compose "$@"; }
# A PostgreSQL program run against the PDM's database server: in its container as the pdm user
# (Docker), or as the postgres user (a host install).
pgc() {
    local prog=$1; shift
    if [ "$runtime" = docker ]; then dc exec -T postgres "$prog" -U pdm "$@"; else runuser -u postgres -- "$prog" "$@"; fi
}
# A command that sees the stored files at /var/lib/pdm/blobs: in the server's image (Docker: the
# running server, or a one-off container when it is stopped), or here (a host install).
inpdm() {
    if [ "$runtime" = host ]; then "$@"
    elif [ -n "$(dc ps --status running -q pdm)" ]; then dc exec -T pdm "$@"
    else dc run --rm --no-deps -T pdm "$@"; fi
}

step="database dump"
part="$B/db/.pdm-$stamp.dump.part"
pgc pg_dump -d pdm -Fc > "$part"
step="checking the dump reads back"
pgc pg_restore --list < "$part" > /dev/null
dump="$B/db/pdm-$stamp.dump"
mv "$part" "$dump"

step="listing the files the database names"
refs=$(mktemp); vol=$(mktemp); have=$(mktemp); new=$(mktemp)
trap 'rm -f "$refs" "$vol" "$have" "$new"' EXIT
pgc psql -X -d pdm -tAc "SELECT DISTINCT sha256 FROM file_blobs" | sort > "$refs"

step="listing the stored files"
# Files mid-write are named <sha>#<n>; they are skipped until finished.
inpdm find /var/lib/pdm/blobs -type f ! -name '*#*' -printf '%P\n' | sort > "$vol"
(cd "$B/blobs" && find . -type f -printf '%P\n') | sort > "$have"
comm -23 "$vol" "$have" > "$new"

step="copying new stored files"
if [ -s "$new" ]; then
    inpdm tar -C /var/lib/pdm/blobs -cf - -T - < "$new" | tar -C "$B/blobs" -xf -
    step="checking the new files against their names"
    # sha256sum prints "<hash>  <name>"; some builds (Git Bash) put "*" before the name.
    bad=$({ grep -E '^[0-9a-f]{64}$' "$new" || true; } | (cd "$B/blobs" && xargs -r sha256sum) \
        | awk '{ n = $2; sub(/^\*/, "", n); if ($1 != n) print n }')
    if [ -n "$bad" ]; then
        mkdir -p "$B/quarantine"
        for f in $bad; do mv "$B/blobs/$f" "$B/quarantine/$f.$stamp"; done
        echo "files whose content doesn't match their name (moved to $B/quarantine): $bad" >&2
        false
    fi
fi

step="checking the copy is complete"
(cd "$B/blobs" && find . -type f -printf '%P\n') | sort > "$have"
missing_vol=$(comm -23 "$vol" "$have" | wc -l)
missing_refs=$(comm -23 "$refs" "$have" | wc -l)
if [ "$missing_vol" -ne 0 ] || [ "$missing_refs" -ne 0 ]; then
    echo "copy incomplete: $missing_vol stored files and $missing_refs files the database names are missing" >&2
    false
fi

step="pruning old dumps"
mapfile -t dumps < <(ls -1t "$B"/db/pdm-*.dump)
for d in "${dumps[@]:$KEEP_MIN}"; do
    if [ -n "$(find "$d" -mmin +$((KEEP_DAYS * 1440)))" ]; then rm -f -- "$d"; fi
done
find "$B/db" -maxdepth 1 -name '.pdm-*.part' -mmin +1440 -delete

step="recording success"
{
    echo "time: $(date -u +%FT%TZ)"
    echo "dump: $(basename "$dump") ($(wc -c < "$dump") bytes)"
    echo "stored files: $(wc -l < "$vol") ($(wc -l < "$new") new), named by the database: $(wc -l < "$refs")"
    echo "dumps kept: $(ls -1 "$B"/db/pdm-*.dump | wc -l)"
} > "$B/last-success"
cat "$B/last-success"
# The key is outside the backup on purpose (DEPLOY.md, "Settings key").
if [ "$runtime" = host ]; then keydef=/etc/foundrypdm/secrets/settings.key; else keydef=$PWD/secrets/settings.key; fi
key=$(val PDM_SETTINGS_KEY_FILE); key=${key:-$keydef}
echo "The settings key is not in this backup. Keep a copy of $key in a safe place apart from the backups."
