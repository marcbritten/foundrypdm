#!/usr/bin/env bash
# Restore a FoundryPDM.app installation on macOS from a backup made by backup.sh.
# Usage: bash restore.sh <backup folder> [dump file] [--replace] [--skip-bad-files]
set -Eeuo pipefail
export LC_ALL=C
umask 077

SCRIPT_DIR=$(cd "$(dirname "$0")" && pwd)
APP_MACOS=""
if [ -d "$SCRIPT_DIR/../../MacOS" ]; then
    APP_MACOS=$(cd "$SCRIPT_DIR/../../MacOS" && pwd)
fi
DATA_DIR=${PDM_DATA_DIR:-"$HOME/Library/Application Support/FoundryPDM"}
CONFIG_DIR="$DATA_DIR/config"
VAULT_DIR="$DATA_DIR/vault/blobs"
SETTINGS="$CONFIG_DIR/foundrypdm.env"
[ -f "$SETTINGS" ] || { echo "restore.sh: missing $SETTINGS" >&2; exit 1; }
val() { sed -n "s/^$1=//p" "$SETTINGS" | tail -n 1; }

replace=0
skip_bad=0
args=()
for a in "$@"; do
    case "$a" in
        --replace) replace=1 ;;
        --skip-bad-files) skip_bad=1 ;;
        *) args+=("$a") ;;
    esac
done
[ ${#args[@]} -ge 1 ] || { echo "usage: bash restore.sh <backup folder> [dump file] [--replace] [--skip-bad-files]" >&2; exit 2; }
B=${args[0]}
if [ ${#args[@]} -ge 2 ]; then
    dump=${args[1]}
else
    dump=$( { ls -1t "$B"/db/pdm-*.dump 2>/dev/null || true; } | head -n 1 )
fi
[ -n "$dump" ] && [ -s "$dump" ] || { echo "restore.sh: no dump found in $B/db" >&2; exit 1; }
[ -d "$B/blobs" ] || { echo "restore.sh: no blobs/ folder in $B" >&2; exit 1; }

EXT=$(val PDM_EXTERNAL_DB); EXT=${EXT:-0}
PG_PORT=$(val PDM_PG_PORT); PG_PORT=${PG_PORT:-55432}
PW=$(val PDM_DB_PASSWORD)
if [ "$EXT" = "1" ]; then
    DB_URL=$(val PDM_DATABASE_URL)
    ADMIN_URL=${PDM_PG_ADMIN_URL:-"$DB_URL"}
else
    DB_URL="postgresql://pdm:$PW@127.0.0.1:$PG_PORT/pdm"
    ADMIN_URL="postgresql://postgres@127.0.0.1:$PG_PORT/postgres"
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

PG_BIN=$(find_pg_bin) || { echo "restore.sh: pg_dump/pg_restore/psql not found" >&2; exit 1; }

echo "checking dump: $dump"
"$PG_BIN/pg_restore" --list < "$dump" >/dev/null

bad_file=$(mktemp)
trap 'rm -f "$bad_file"' EXIT
checked=0
bad_count=0
while IFS= read -r name; do
    [ -n "$name" ] || continue
    checked=$((checked + 1))
    actual=$(hash_file "$B/blobs/$name")
    if [ "$actual" != "$name" ]; then
        echo "$name" >> "$bad_file"
        bad_count=$((bad_count + 1))
    fi
done < <(cd "$B/blobs" && find . -maxdepth 1 -type f | sed 's|^\./||' | grep -E '^[0-9a-f]{64}$' | sort || true)
echo "checked $checked stored files against their names"

if [ "$bad_count" -ne 0 ]; then
    echo "$bad_count stored file(s) failed SHA-256 verification:" >&2
    sed -n '1,20s/^/  /p' "$bad_file" >&2
    if [ "$skip_bad" != "1" ]; then
        echo "Nothing was changed. Add --skip-bad-files to restore without them." >&2
        exit 1
    fi
fi

count_table() {
    local n
    n=$("$PG_BIN/psql" "$DB_URL" -X -tAc "SELECT count(*) FROM $1" 2>/dev/null | tr -d ' ') && [[ "$n" =~ ^[0-9]+$ ]] && echo "$n" || echo "?"
}

users=$(count_table users)
files=$(count_table file_blobs)
if [ "$users" != "0" ] || [ "$files" != "0" ]; then
    if [ "$replace" != "1" ]; then
        echo "This server holds $users users and $files stored files. Add --replace to overwrite them." >&2
        exit 1
    fi
    safety="$B/db/pre-restore-$(date -u +%Y%m%dT%H%M%SZ).dump"
    "$PG_BIN/pg_dump" "$DB_URL" -Fc > "$safety"
    echo "saved existing database to $safety"
fi

if [ -n "$APP_MACOS" ] && [ -x "$APP_MACOS/FoundryPDM" ] && [ "${PDM_SKIP_SERVICE_CONTROL:-0}" != "1" ]; then
    "$APP_MACOS/FoundryPDM" stop >/dev/null 2>&1 || true
fi

if [ "$EXT" != "1" ] && [ -f "$DATA_DIR/postgres/PG_VERSION" ]; then
    LOG_DIR=${PDM_LOG_DIR:-"$HOME/Library/Logs/FoundryPDM"}
    PG_SOCK="/tmp/foundrypdm-pg-$(id -u)-$PG_PORT"
    mkdir -p "$LOG_DIR" "$PG_SOCK"
    chmod 700 "$PG_SOCK"
    "$PG_BIN/pg_ctl" -D "$DATA_DIR/postgres" -l "$LOG_DIR/postgres.log" \
        -o "-h 127.0.0.1 -p $PG_PORT -k $PG_SOCK" start >/dev/null 2>&1 || true
    for _ in $(seq 1 30); do
        "$PG_BIN/pg_isready" -h 127.0.0.1 -p "$PG_PORT" >/dev/null 2>&1 && break
        sleep 1
    done
    "$PG_BIN/psql" -h "$PG_SOCK" -p "$PG_PORT" -U postgres -d postgres -X -q -v ON_ERROR_STOP=1 \
        -c "DROP DATABASE IF EXISTS pdm WITH (FORCE)" \
        -c "CREATE DATABASE pdm OWNER pdm TEMPLATE template0 ENCODING 'UTF8'"
else
    "$PG_BIN/psql" "$ADMIN_URL" -X -q -v ON_ERROR_STOP=1 \
        -c "DROP DATABASE IF EXISTS pdm WITH (FORCE)" \
        -c "CREATE DATABASE pdm OWNER pdm TEMPLATE template0 ENCODING 'UTF8'"
fi
"$PG_BIN/pg_restore" -d "$DB_URL" --no-owner --exit-on-error --single-transaction < "$dump"

mkdir -p "$VAULT_DIR"
while IFS= read -r f; do
    [ -n "$f" ] || continue
    if [ "$bad_count" -ne 0 ] && grep -qxF "$f" "$bad_file"; then
        continue
    fi
    if [ ! -e "$VAULT_DIR/$f" ]; then
        mkdir -p "$VAULT_DIR/$(dirname "$f")"
        cp "$B/blobs/$f" "$VAULT_DIR/$f"
    fi
done < <(cd "$B/blobs" && find . -type f | sed 's|^\./||' | sort)

if [ -n "$APP_MACOS" ] && [ -x "$APP_MACOS/FoundryPDM" ] && [ "${PDM_SKIP_SERVICE_CONTROL:-0}" != "1" ]; then
    "$APP_MACOS/FoundryPDM" start --no-browser
fi

echo "restored: $(count_table users) users, $(count_table file_blobs) stored files named by the database"
