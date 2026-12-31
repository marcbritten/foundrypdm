# FoundryPDM Linux packages (`.deb` and `.rpm`)

Native Linux packages complement Docker Compose (`deploy/DEPLOY.md`) and the
Debian tarball kit (`deploy/host/INSTALL.md`). All three host layouts share the
same configuration, vault, secret, and backup paths so upgrades and restores stay
compatible.

## Paths

| Item | Path |
|---|---|
| Host config | `/etc/foundrypdm/foundrypdm.env` (mode `0600`) |
| Server config | `/etc/foundrypdm/pdm.env` (mode `0600`) |
| Generated runtime env | `/etc/foundrypdm/server.env` (mode `0600`, rewritten on install/upgrade) |
| Settings key | `/etc/foundrypdm/secrets/settings.key` (owner `pdm:pdm`, mode `0600`) |
| Vault blobs | `/var/lib/pdm/blobs` (owner `pdm:pdm`, mode `0700`) |
| Backups | `/var/backups/foundrypdm` (mode `0700`) |
| Binaries | `/usr/bin/pdm-server`, `/usr/bin/pdm-cli`, `/usr/sbin/foundrypdm-cli` |
| Portal & scripts | `/usr/share/foundrypdm/` |
| Systemd units | `foundrypdm-server.service`, `foundrypdm-backup.service`, `foundrypdm-backup.timer` |

## Build

```sh
cargo build --locked --release -p pdm-server -p pdm-cli
bash packaging/linux/build-deb.sh
# On Fedora/RHEL/AlmaLinux/Rocky:
bash packaging/linux/build-rpm.sh
```

If `sparrow` or `solidcraft-cli` exist in `--bin-dir`, they are bundled too.

## Install, upgrade, backup, restore

See [`docs/installation.md`](../../docs/installation.md) for the full runbook
covering fresh install, browser first-run setup, restart, upgrade preserving
data, backup, restore, and rollback.
