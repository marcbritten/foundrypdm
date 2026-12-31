# FoundryPDM Windows installer

Packages `pdm-server.exe`, `pdm-cli.exe`, the web portal, and PowerShell
lifecycle/backup/restore scripts as an Inno Setup installer
(`foundrypdm-setup-<version>-windows-x64.exe`).

## Paths

| Item | Default path |
|---|---|
| Program files | `C:\Program Files\FoundryPDM\` |
| Config | `%ProgramData%\FoundryPDM\config\{foundrypdm.env,pdm.env}` |
| Generated runtime env | `%ProgramData%\FoundryPDM\config\server.env` |
| Settings key | `%ProgramData%\FoundryPDM\secrets\settings.key` (SYSTEM + Administrators only) |
| Vault blobs | `%ProgramData%\FoundryPDM\vault\blobs\` |
| Backups | `%ProgramData%\FoundryPDM\backups\` |
| Logs | `%ProgramData%\FoundryPDM\logs\server.log` |

All mutable state lives under `%ProgramData%\FoundryPDM\`, so upgrading or
uninstalling preserves configuration, secrets, vault data, and backups.

## Build (on Windows)

Requires Rust 1.90+ and [Inno Setup 6](https://jrsoftware.org/isinfo.php):

```powershell
cargo build --locked --release -p pdm-server -p pdm-cli
powershell -ExecutionPolicy Bypass -File packaging\windows\build-installer.ps1
```

See [`docs/installation.md`](../../docs/installation.md) for prerequisites
(PostgreSQL), fresh install, browser setup, restart, upgrade, backup, and
restore.
