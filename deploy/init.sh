#!/usr/bin/env bash
# First start of the FoundryPDM server. Safe to run again. It makes .env and pdm.env from the
# examples (with a random database password), makes the settings key if it is missing, checks
# the settings and the certificate, starts the containers, and waits until the server answers.
#
# Usage: bash init.sh
set -euo pipefail
cd "$(dirname "$0")"
umask 077
val() { [ -f .env ] && sed -n "s/^$1=//p" .env | tail -n 1; }

if [ ! -f .env ]; then
    cp env.example .env
    pw=$(openssl rand -hex 24 2>/dev/null || od -An -N24 -tx1 /dev/urandom | tr -d ' \n')
    sed -i "s/^PDM_DB_PASSWORD=.*/PDM_DB_PASSWORD=$pw/" .env
    echo "made .env, with a new database password"
fi
if [ ! -f pdm.env ]; then
    cp pdm.env.example pdm.env
    echo "made pdm.env from pdm.env.example"
fi
chmod 600 .env pdm.env

# The settings key (DEPLOY.md, "Settings key"): 64 lower-case hex characters and a newline. Made
# only when it is missing, and never overwritten.
mkdir -p secrets
made_key=0
if [ -e secrets/settings.key ]; then
    echo "kept secrets/settings.key"
else
    (umask 077; od -An -tx1 -N32 /dev/urandom | tr -d ' \n'; echo) > secrets/settings.key
    made_key=1
    echo "made secrets/settings.key (keep a copy apart from the backups)"
fi
chmod 700 secrets
chmod 600 secrets/settings.key

missing=()
[ -n "$(val FOUNDRYPDM_IMAGE)" ] || missing+=("FOUNDRYPDM_IMAGE in .env (the image name that build-image.sh printed)")
host=$(val PDM_HOSTNAME)
if [ -z "$host" ] || [ "$host" = pdm.example.com ]; then
    missing+=("PDM_HOSTNAME in .env (your host name, not the example name)")
fi
[[ "$(val PDM_DB_PASSWORD)" =~ ^[A-Za-z0-9]+$ ]] || missing+=("PDM_DB_PASSWORD in .env (letters and digits)")
{ [ -s certs/fullchain.pem ] && [ -s certs/privkey.pem ]; } \
    || missing+=("certs/fullchain.pem and certs/privkey.pem (bash make-cert.sh <host name>, or your own)")
if [ ${#missing[@]} -gt 0 ]; then
    echo "Not started. Still needed:" >&2
    printf '  - %s\n' "${missing[@]}" >&2
    exit 1
fi
image=$(val FOUNDRYPDM_IMAGE)
if ! docker image inspect "$image" >/dev/null 2>&1; then
    echo "Not started: the image $image is not loaded. Run docker load -i <image file> first." >&2
    exit 1
fi

# PDM_PULL=never makes sure that nothing is downloaded. The database and proxy images must be here.
# Was the server already running? The server reads the key once, at its start.
was_running=$(docker compose ps -q pdm)
docker compose up -d ${PDM_PULL:+--pull "$PDM_PULL"}
if [ "$made_key" = 1 ] && [ -n "$was_running" ]; then
    docker compose restart pdm
fi

echo -n "waiting for the server"
state=starting
for _ in $(seq 1 90); do
    id=$(docker compose ps -q pdm)
    state=$([ -n "$id" ] && docker inspect -f '{{.State.Health.Status}}' "$id" 2>/dev/null || echo starting)
    if [ "$state" = healthy ]; then echo " - up"; break; fi
    echo -n "."
    sleep 2
done
if [ "$state" != healthy ]; then
    echo " - not healthy after 3 minutes; see: docker compose logs pdm" >&2
    exit 1
fi

cat <<MSG

The server is running at https://$host/

First time only, make the organization and its first administrator (DEPLOY.md, step 7).
Setup page: open https://$host/ and enter the code from this command:
  docker compose logs pdm | grep "first-run setup" | tail -n 1
Or, on the server:
  docker compose exec pdm pdm-cli create-org --name "<organization name>"
  docker compose exec pdm pdm-cli create-user --org "<organization name>" --email <you@...> \\
      --display-name "<your name>" --role admin --password='<a password>'
MSG
