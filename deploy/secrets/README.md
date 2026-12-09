# secrets

Files that the server reads. The compose file mounts this folder read-only at
`/etc/foundrypdm/secrets` in the server's container.

- `settings.key`: made by init.sh. It seals the mail password and the mail tokens. Keep a copy
  apart from the backups (DEPLOY.md, "Settings key").
- A mail service-account key, if mail goes through the Gmail API (DEPLOY.md, "Mail").

Nothing here is in git or in the nightly backup. Keep the folder readable by its owner only.
