#!/usr/bin/env bash
# Back up a FoundryPDM.app installation on macOS.
# Produces the same layout as deploy/backup.sh (db/pdm-<UTC>.dump, blobs/, last-success).
set -Eeuo pipefail
export LC_ALL=C
umask 077

DATA_DIR=${PDM_DATA_DIR:-"$HOME/Library/Application Support/FoundryPDM"}
CONFIG_DIR="$DATA_DIR/config"
VAULT_DIR="$DATA_DIR/vault/blobs"
SETTINGS="$CONFIG_DIR/foundrypdm.env"
[ -f "$SETTINGS" ] || { echo "backup.sh: missing $SETTINGS" >&2; exit 1; }
val() { sed -n "s/^$1=//p" "$SETTINGS" | tail -n 1; }

B=$(val PDM_BACKUP_DIR); B=${B:-"$DATA_DIR/backups"}
KEEP_DAYS=$(val PDM_BACKUP_KEEP_DAYS); KEEP_DAYS=${KEEP_DAYS:-14}
KEEP_MIN=$(val PDM_BACKUP_KEEP_MIN); KEEP_MIN=${KEEP_MIN:-3}
EXT=$(val PDM_EXTERNAL_DB); EXT=${EXT:-0}
PG_PORT=$(val PDM_PG_PORT); PG_PORT=${PG_PORT:-55432}
PW=$(val PDM_DB_PASSWORD)

if [ "$EXT" = "1" ]; then
    DB_URL=$(val PDM_DATABASE_URL)
else
    DB_URL="postgresql://pdm:$PW@127.0.0.1:$PG_PORT/pdm"
fi

hash_file() {
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum "$1" | awk '{print $1}'
    else
        shasum -a 256 "$1" | awk '{print $1}'
    fi
}

find_pg_bin() {
    for d in \
        "${PDM_PG_BIN:-}" \
        /opt/homebrew/opt/postgresql@17/bin \
        /opt/homebrew/opt/postgresql@16/bin \
        /opt/homebrew/bin \
        /usr/local/opt/postgresql@17/bin \
        /usr/local/opt/postgresql@16/bin \
        /usr/local/bin \
        /usr/lib/postgresql/*/bin; do
        if [ -n "$d" ] && [ -x "$d/pg_dump" ] && [ -x "$d/pg_restore" ] && [ -x "$d/psql" ]; then
            echo "$d"
            return 0
        fi
    done
    if command -v pg_dump >/dev/null 2>&1 && command -v pg_restore >/dev/null 2>&1 && command -v psql >/dev/null 2>&1; then
        dirname "$(command -v pg_dump)"
        return 0
    fi
    return 1
}

PG_BIN=$(find_pg_bin) || { echo "backup.sh: pg_dump/pg_restore/psql not found" >&2; exit 1; }

mkdir -p "$B/db" "$B/blobs"
chmod 700 "$B" "$B/db" "$B/blobs"

stamp=$(date -u +%Y%m%dT%H%M%SZ)
step="start"
part=""
refs=""; vol=""; have=""; new=""
cleanup() {
    [ -n "$part" ] && rm -f -- "$part" || true
    [ -n "$refs" ] && rm -f -- "$refs" || true
    [ -n "$vol" ] && rm -f -- "$vol" || true
    [ -n "$have" ] && rm -f -- "$have" || true
    [ -n "$new" ] && rm -f -- "$new" || true
}
fail() {
    echo "$(date -u +%FT%TZ) backup failed at: $step" > "$B/last-failure" 2>/dev/null || true
    echo "BACKUP FAILED at: $step" >&2
}
trap fail ERR
trap cleanup EXIT

step="database dump"
part="$B/db/.pdm-$stamp.dump.part"
"$PG_BIN/pg_dump" "$DB_URL" -Fc > "$part"
step="checking dump"
"$PG_BIN/pg_restore" --list < "$part" >/dev/null
dump="$B/db/pdm-$stamp.dump"
mv "$part" "$dump"
part=""

step="listing database blobs"
refs=$(mktemp); vol=$(mktemp); have=$(mktemp); new=$(mktemp)
"$PG_BIN/psql" "$DB_URL" -X -tAc "SELECT DISTINCT sha256 FROM file_blobs" | sort > "$refs"

step="listing vault blobs"
(cd "$VAULT_DIR" && find . -type f ! -name '*#*' | sed 's|^\./||') | sort > "$vol"
(cd "$B/blobs" && find . -type f | sed 's|^\./||') | sort > "$have"
comm -23 "$vol" "$have" > "$new"

step="copying and verifying new blobs"
while IFS= read -r f; do
    [ -n "$f" ] || continue
    mkdir -p "$B/blobs/$(dirname "$f")"
    cp "$VAULT_DIR/$f" "$B/blobs/$f"
    if [[ "$f" =~ ^[0-9a-f]{64}$ ]]; then
        actual=$(hash_file "$B/blobs/$f")
        if [ "$actual" != "$f" ]; then
            mkdir -p "$B/quarantine"
            mv "$B/blobs/$f" "$B/quarantine/$f.$stamp"
            echo "backup.sh: blob $f failed SHA-256 check (got $actual)" >&2
            false
        fi
    fi
done < "$new"

step="checking backup completeness"
(cd "$B/blobs" && find . -type f | sed 's|^\./||') | sort > "$have"
missing_vol=$(comm -23 "$vol" "$have" | wc -l | tr -d ' ')
missing_refs=$(comm -23 "$refs" "$have" | wc -l | tr -d ' ')
if [ "$missing_vol" -ne 0 ] || [ "$missing_refs" -ne 0 ]; then
    echo "backup.sh: incomplete copy ($missing_vol vault blobs and $missing_refs DB blobs missing)" >&2
    false
fi

step="pruning old dumps"
i=0
while IFS= read -r d; do
    [ -n "$d" ] || continue
    i=$((i + 1))
    if [ "$i" -gt "$KEEP_MIN" ] && [ -n "$(find "$d" -mmin +$((KEEP_DAYS * 1440)))" ]; then
        rm -f -- "$d"
    fi
done < <(ls -1t "$B"/db/pdm-*.dump 2>/dev/null || true)

step="recording success"
{
    echo "time: $(date -u +%FT%TZ)"
    echo "dump: $(basename "$dump") ($(wc -c < "$dump" | tr -d ' ') bytes)"
    echo "stored files: $(wc -l < "$vol" | tr -d ' ') ($(wc -l < "$new" | tr -d ' ') new), named by the database: $(wc -l < "$refs" | tr -d ' ')"
    echo "dumps kept: $(ls -1 "$B"/db/pdm-*.dump | wc -l | tr -d ' ')"
} > "$B/last-success"
cat "$B/last-success"
echo "The settings key is not in this backup. Keep a separate copy of $(val PDM_SETTINGS_KEY_FILE)."
