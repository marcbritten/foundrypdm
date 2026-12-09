# certs

The HTTPS certificate for the server. The front end (nginx) reads these files:

- `fullchain.pem`: the server's certificate, followed by the certificates that signed it.
- `privkey.pem`: the server's private key.

`bash make-cert.sh <host name>` makes both, signed by a private certificate authority (`ca.pem`
and `ca.key`). You can also use a certificate from a public provider.

Nothing here is in git. Keep a copy of `ca.key` somewhere safe, away from the server.
