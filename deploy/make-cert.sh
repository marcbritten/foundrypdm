#!/usr/bin/env bash
# A private certificate authority for this site (made once) and a certificate for the server,
# signed by it. Use it for a server that only your own network reaches. With a certificate from a
# public provider, put it in certs/ as fullchain.pem and privkey.pem instead, and skip this.
#
# Usage: bash make-cert.sh <host name> [more host names or IP addresses ...]
#
# In ./certs:
#   ca.pem         the authority's certificate: install it on every PC that uses the PDM (DEPLOY.md)
#   ca.key         the authority's key: keep it safe, off this machine if you can; it signs the
#                  next server certificate
#   fullchain.pem  the server's certificate and the authority's (nginx reads it)
#   privkey.pem    the server's key (nginx reads it)
# Run it again before the server certificate runs out (397 days); the authority (10 years) is
# kept, so the PCs need nothing new.
set -euo pipefail
cd "$(dirname "$0")"
[ $# -ge 1 ] || { echo "usage: bash make-cert.sh <host name> [more names or IPs ...]" >&2; exit 2; }
command -v openssl >/dev/null || { echo "openssl is needed" >&2; exit 1; }
umask 077
mkdir -p certs
# Work files inside certs/, named relative to it. Names go to openssl in a config file, not as
# "/CN=..." arguments, which Git Bash on Windows would rewrite as paths.
work=certs/.work.$$
mkdir -p "$work"
trap 'rm -rf "$work"' EXIT
subject() { printf '[req]\nprompt=no\ndistinguished_name=dn\n[dn]\nCN=%s\n' "$1" > "$work/subject.cnf"; }

if [ ! -s certs/ca.key ]; then
    subject "FoundryPDM private CA"
    openssl req -x509 -new -newkey rsa:4096 -nodes -sha256 -days 3650 -config "$work/subject.cnf" \
        -keyout certs/ca.key -out certs/ca.pem \
        -addext "basicConstraints=critical,CA:TRUE,pathlen:0" \
        -addext "keyUsage=critical,keyCertSign,cRLSign" 2>/dev/null
    echo "made the certificate authority: certs/ca.pem (install on the PCs), certs/ca.key (keep safe)"
else
    echo "using the existing certificate authority in certs/"
fi

san=""
for name in "$@"; do
    if [[ "$name" =~ ^[0-9.]+$ || "$name" == *:* ]]; then san+="IP:$name,"; else san+="DNS:$name,"; fi
done
san="${san%,}"

subject "$1"
openssl req -new -newkey rsa:2048 -nodes -sha256 -config "$work/subject.cnf" \
    -keyout "$work/key.pem" -out "$work/req.pem" 2>/dev/null
printf 'basicConstraints=critical,CA:FALSE\nkeyUsage=critical,digitalSignature,keyEncipherment\nextendedKeyUsage=serverAuth\nsubjectAltName=%s\n' \
    "$san" > "$work/ext.cnf"
openssl x509 -req -in "$work/req.pem" -CA certs/ca.pem -CAkey certs/ca.key -CAcreateserial \
    -CAserial certs/ca.srl -out "$work/cert.pem" -days 397 -sha256 -extfile "$work/ext.cnf" 2>/dev/null
cat "$work/cert.pem" certs/ca.pem > certs/fullchain.pem
cp "$work/key.pem" certs/privkey.pem
chmod 644 certs/ca.pem certs/fullchain.pem
chmod 600 certs/ca.key certs/privkey.pem
echo "made the server certificate for $san (397 days): certs/fullchain.pem, certs/privkey.pem"
openssl x509 -in "$work/cert.pem" -noout -enddate
