# Installing FoundryPDM

FoundryPDM runs the same `pdm-server`, `pdm-cli`, web portal, and PostgreSQL
database across Docker Compose, Linux packages (`.deb` / `.rpm`), the Debian
host tarball, the macOS `.app` bundle, and the Windows installer.

## Where configuration, secrets, and vault data live

All native packages keep mutable data separate from program files so upgrades
and uninstalls preserve your workspace.

| Item | Docker Compose (`deploy/`) | Linux (`.deb`, `.rpm`, `deploy/host/`) | macOS (`FoundryPDM.app`) | Windows installer |
|---|---|---|---|---|
| Program files | Container image | `/usr/bin/pdm-{server,cli}`, `/usr/share/foundrypdm/` (host tarball: `/usr/local/bin/`, `/opt/foundrypdm/`) | `/Applications/FoundryPDM.app` | `C:\Program Files\FoundryPDM\` |
| Config | `.env`, `pdm.env` | `/etc/foundrypdm/{foundrypdm,pdm}.env` (`0600`) | `~/Library/Application Support/FoundryPDM/config/{foundrypdm,pdm}.env` (`0600`) | `%ProgramData%\FoundryPDM\config\{foundrypdm,pdm}.env` |
| Generated runtime env | Compose `environment:` | `/etc/foundrypdm/server.env` (`0600`) | Exported by launcher | `%ProgramData%\FoundryPDM\config\server.env` |
| Settings key | `./secrets/settings.key` | `/etc/foundrypdm/secrets/settings.key` (`pdm:pdm`, `0600`) | `~/Library/Application Support/FoundryPDM/secrets/settings.key` (`0600`) | `%ProgramData%\FoundryPDM\secrets\settings.key` (SYSTEM + Admins) |
| Vault blobs | `blob-data` volume (`/var/lib/pdm/blobs`) | `/var/lib/pdm/blobs` (`pdm:pdm`, `0700`) | `~/Library/Application Support/FoundryPDM/vault/blobs` (`0700`) | `%ProgramData%\FoundryPDM\vault\blobs` |
| PostgreSQL DB | `pg-data` volume | System PostgreSQL (`pdm` DB) | `~/Library/Application Support/FoundryPDM/postgres` (or external DB) | External / local PostgreSQL (`PDM_DATABASE_URL`) |
| Backups | `PDM_BACKUP_DIR` (`./backups`) | `/var/backups/foundrypdm` (`0700`) | `~/Library/Application Support/FoundryPDM/backups` (`0700`) | `%ProgramData%\FoundryPDM\backups` |
| Logs | `docker compose logs pdm` | `journalctl -u foundrypdm-server` | `~/Library/Logs/FoundryPDM/` | `%ProgramData%\FoundryPDM\logs\server.log` |

> **Keep a separate copy of `settings.key`.** Backups include the PostgreSQL
> dump (`db/pdm-<UTC>.dump`) and SHA-256 verified blobs (`blobs/`), but never
> include `settings.key` or config files.

Every fresh install opens a **browser first-run setup page** at `/` where you
create the organization and first admin account. By default, a one-time setup
code is printed in the server log while no accounts exist.

---

## Docker Compose

- Quick start: [`README.md`](../README.md)
- Production HTTPS + nginx + nightly backups: [`deploy/DEPLOY.md`](../deploy/DEPLOY.md)

---

## Linux (`.deb` and `.rpm`)

Linux packages install `pdm-server`, `pdm-cli`, the web portal, backup/restore
scripts (shared with `deploy/`), and systemd units. They use the same paths as
`deploy/host/`, so switching between the host tarball and `.deb`/`.rpm` keeps
your data.

### Build

```sh
cargo build --locked --release -p pdm-server -p pdm-cli
bash packaging/linux/build-deb.sh --out-dir dist
# On Fedora / RHEL / AlmaLinux / Rocky:
bash packaging/linux/build-rpm.sh --out-dir dist
```

### Fresh install

```sh
# Debian / Ubuntu:
sudo apt install ./dist/foundrypdm_0.1.0_amd64.deb

# Fedora / RHEL / AlmaLinux / Rocky:
sudo dnf install ./dist/foundrypdm-0.1.0-1*.rpm
```

On Fedora and RHEL, PostgreSQL refuses passwords on local network connections by
default. The `.rpm` adds one rule to the top of `pg_hba.conf` that lets the `pdm`
role sign in to the `pdm` database from `127.0.0.1` with its password. The file as
it was is kept beside it as `pg_hba.conf.before-foundrypdm`.

Find the first-run setup code and open `http://127.0.0.1:8080/` (or your HTTPS
reverse proxy):

```sh
sudo journalctl -u foundrypdm-server | grep "setup page"
```

### Restart, status, and logs

```sh
sudo systemctl status foundrypdm-server
sudo systemctl restart foundrypdm-server
sudo journalctl -u foundrypdm-server -f
```

### Upgrade (preserves data)

```sh
sudo /usr/share/foundrypdm/backup.sh
sudo apt install ./dist/foundrypdm_<new-version>_amd64.deb
```

`foundrypdm.env`, `pdm.env`, `secrets/settings.key`, `/var/lib/pdm/blobs`, and
the `pdm` database are never overwritten; the restarted server applies pending
migrations automatically.

### Backup and restore

```sh
sudo /usr/share/foundrypdm/backup.sh
sudo /usr/share/foundrypdm/restore.sh /var/backups/foundrypdm --replace
```

Removing the package stops services and removes program files only; config,
secrets, vault blobs, backups, and the PostgreSQL database are preserved.

For Debian hosts without packages, the tarball kit in
[`deploy/host/INSTALL.md`](../deploy/host/INSTALL.md) remains available.

---

## macOS (`FoundryPDM.app`)

`FoundryPDM.app` bundles `pdm-server`, `pdm-cli`, the web portal, backup/restore
scripts, and a LaunchAgent template. On first launch it initializes
`~/Library/Application Support/FoundryPDM/`, starts a managed local PostgreSQL
cluster (requires PostgreSQL binaries such as `brew install postgresql@17`, or
set `PDM_EXTERNAL_DB=1` and `PDM_DATABASE_URL` in `foundrypdm.env`), launches
`pdm-server` on `127.0.0.1:8080`, and opens your browser to `/`.

### Build (on macOS)

```sh
brew install postgresql@17
cargo build --locked --release -p pdm-server -p pdm-cli
bash packaging/macos/build-app.sh --dmg --out-dir dist
```

> **Note:** Release builds are currently unsigned unless your team signs and
> notarizes the `.app`/`.dmg` with an Apple Developer ID certificate.

### Install, restart, upgrade

1. Drag `FoundryPDM.app` into `/Applications` and launch it.
2. First-run setup code: `grep "setup page" "$HOME/Library/Logs/FoundryPDM/server.log"`.
3. Control from Terminal:
   ```sh
   /Applications/FoundryPDM.app/Contents/MacOS/FoundryPDM status
   /Applications/FoundryPDM.app/Contents/MacOS/FoundryPDM restart --no-browser
   /Applications/FoundryPDM.app/Contents/MacOS/FoundryPDM stop
   ```
4. **Upgrade:** back up, stop the app, replace `/Applications/FoundryPDM.app`
   with the new version, and launch it again. All data lives under
   `~/Library/Application Support/FoundryPDM/`.

### Backup and restore

```sh
bash /Applications/FoundryPDM.app/Contents/Resources/scripts/backup.sh
bash /Applications/FoundryPDM.app/Contents/Resources/scripts/restore.sh \
  "$HOME/Library/Application Support/FoundryPDM/backups" --replace
```

---

## Windows installer

The Inno Setup installer (`packaging/windows/foundrypdm.iss`) installs binaries,
portal files, and PowerShell scripts to `C:\Program Files\FoundryPDM\`, keeps
all mutable state in `%ProgramData%\FoundryPDM\`, and registers a
`FoundryPDM Server` Scheduled Task that starts at boot with automatic restart.

### Prerequisites

- PostgreSQL 16 or 17 reachable via `PDM_DATABASE_URL` in
  `%ProgramData%\FoundryPDM\config\foundrypdm.env`.
- (To build) Rust 1.90+ and Inno Setup 6.

### Build (on Windows)

```powershell
cargo build --locked --release -p pdm-server -p pdm-cli
powershell -ExecutionPolicy Bypass -File packaging\windows\build-installer.ps1
```

### Fresh install, restart, upgrade

1. Run `foundrypdm-setup-<version>-windows-x64.exe` as Administrator.
2. Edit `%ProgramData%\FoundryPDM\config\foundrypdm.env` if your PostgreSQL
   credentials or port differ, then re-run
   `C:\Program Files\FoundryPDM\scripts\setup-foundrypdm.ps1`.
3. Find the setup code in `%ProgramData%\FoundryPDM\logs\server.log` and open
   `http://127.0.0.1:8080/`.
4. Control:
   ```powershell
   Stop-ScheduledTask -TaskName "FoundryPDM Server"
   Start-ScheduledTask -TaskName "FoundryPDM Server"
   ```
5. **Upgrade:** run `backup.ps1`, then run the new installer. Config, secrets,
   vault blobs, backups, and the database are preserved.

### Backup and restore

```powershell
powershell -ExecutionPolicy Bypass -File "C:\Program Files\FoundryPDM\scripts\backup.ps1"
powershell -ExecutionPolicy Bypass -File "C:\Program Files\FoundryPDM\scripts\restore.ps1" `
  -BackupDir "$env:ProgramData\FoundryPDM\backups" -Replace
```

Uninstalling stops and removes the Scheduled Task and program files while
preserving `%ProgramData%\FoundryPDM\`.

---

## Verification status

| Platform / target | Build | Fresh install | Restart | Upgrade (preserves data) | Backup & restore | Notes |
|---|---|---|---|---|---|---|
| Docker Compose | Existing (`deploy/`) | Verified (per `deploy/DEPLOY.md`) | Verified | Verified | Verified | Existing kit |
| Linux host tarball | Existing (`deploy/host/`) | Verified (per `deploy/host/INSTALL.md`) | Verified | Verified | Verified | Existing kit |
| Linux `.deb` (amd64) | Verified in Linux sandbox (`dpkg-deb`) | Verified against disposable Postgres + `debian:trixie-slim` (with `adduser`) | Verified | Verified (`0.1.0` → `0.1.1` + `dpkg -r` preserves config/key/blobs) | Format verified via `packaging/macos/{backup,restore}.sh`; `deploy/{backup,restore}.sh` syntax-checked | Systemd unit execution and host `backup.sh`/`restore.sh` run require a systemd host |
| Linux `.rpm` (x86_64) | Verified in a Fedora 43 container (`rpmbuild`) | Verified in a Fedora 43 container | Server start through the scriptlets verified | Verified (`0.1.0` → `0.1.1`, and `dnf remove` keeps config, key and database) | `backup.sh` and `restore.sh --replace` verified for the database; the vault had no files | The container had no systemd, so a stand-in ran the `systemctl` calls. The unit files need a check on a real host. RHEL, AlmaLinux and Rocky are not tested |
| macOS `.app` / `.dmg` | Bundle layout assembled & scripts syntax-checked | `init-only` tested on Linux; full launch pending macOS | Pending macOS | Pending macOS | `backup.sh`/`restore.sh` verified against Postgres 17 (external DB mode) | No CI job yet |
| Windows installer (`.exe`) | Inno Setup script + PowerShell scripts (no CI job yet) | Pending native Windows runner | Pending | Pending | Pending | Needs Windows + Inno Setup 6 |
