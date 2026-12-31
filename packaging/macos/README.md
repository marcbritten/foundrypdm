# FoundryPDM macOS app (`FoundryPDM.app`)

Bundles `pdm-server`, `pdm-cli`, the web portal, backup/restore scripts, and a
LaunchAgent template inside a standard macOS `.app` bundle. All mutable data
lives outside the bundle so replacing `/Applications/FoundryPDM.app` upgrades
cleanly without losing data.

## Paths

| Item | Default path |
|---|---|
| App bundle | `/Applications/FoundryPDM.app` |
| Config | `~/Library/Application Support/FoundryPDM/config/{foundrypdm.env,pdm.env}` |
| Settings key | `~/Library/Application Support/FoundryPDM/secrets/settings.key` (`0600`) |
| Vault blobs | `~/Library/Application Support/FoundryPDM/vault/blobs/` |
| Managed PostgreSQL | `~/Library/Application Support/FoundryPDM/postgres/` |
| Backups | `~/Library/Application Support/FoundryPDM/backups/` |
| Logs | `~/Library/Logs/FoundryPDM/` |

Set `PDM_EXTERNAL_DB=1` and `PDM_DATABASE_URL=...` in `foundrypdm.env` to use an
existing PostgreSQL server instead of a managed local cluster.

## Build (on macOS)

```sh
brew install postgresql@17
cargo build --locked --release -p pdm-server -p pdm-cli
bash packaging/macos/build-app.sh --dmg
```

See [`docs/installation.md`](../../docs/installation.md) for install, restart,
upgrade, backup, restore, and signing/Gatekeeper notes.
