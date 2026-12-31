# FoundryPDM server on one Debian host

This runbook installs the FoundryPDM server on one Debian 13 (or newer) host. The host runs
PostgreSQL and the server as systemd services. Docker is not needed on the host. The build machine
needs Docker, because the release files come out of the server image.

The result matches the Docker kit in `deploy/DEPLOY.md`. The settings, the backup and the restore
scripts are the same. Read DEPLOY.md for the details that both kits share: the settings key, the
reverse proxy, mail and upgrades. For native `.deb`/`.rpm` Linux packages, the macOS app, and the
Windows installer, see [`docs/installation.md`](../../docs/installation.md).

Status: tested in a throwaway Debian 13 container with systemd: make-release.sh, install.sh,
foundrypdm-cli, a sign-in, the backup unit, install.sh again, and restore.sh --replace.

## Decisions before you start

1. **The host.** Debian 13 or newer, on x86_64 or arm64. Plan its disk space for the database, the
   stored files and the backups.
2. **The host name.** The name that clients use, for example `pdm.example.com`.
3. **The reverse proxy.** A proxy on this host or on another host, with HTTPS. See "The reverse
   proxy" below.
4. **The backups.** The folder, the days to keep, and where a copy goes off the host.
5. **The organization name** and the first administrator.
6. **Mail.** The route to use, as in DEPLOY.md, step 8.

## Example host: a Proxmox container

Any Debian 13 host works. One example is a Proxmox container. Create it with the Debian 13
template, give it a fixed address, and make a mount point for the backups. Install the release
file inside the container, as in the steps below. Keep the firewall on the container so that only
the reverse proxy reaches the server port.

## 1. On the build machine: the release file

1. Build the server image from the commit (DEPLOY.md, step 1):

   ```
   bash deploy/build-image.sh <tag>
   ```

2. Make the release file from that image:

   ```
   bash deploy/host/make-release.sh foundrypdm-server:<tag> <release name> <output folder>
   ```

   The release name is a short name, such as `0.1.0`. The script writes
   `foundrypdm-host-<release name>.tar.gz` and its `.sha256`.

## 2. On the host: copy and check the release file

1. Copy the release file and its `.sha256` to the host.
2. Check the file:

   ```
   sha256sum -c foundrypdm-host-<release name>.tar.gz.sha256
   ```

## 3. On the host: install

1. Unpack the installer from the release file. It goes to `/opt/foundrypdm`:

   ```
   sudo tar -xzf foundrypdm-host-<release name>.tar.gz -C / opt/foundrypdm
   ```

2. Run the installer. It needs root:

   ```
   sudo bash /opt/foundrypdm/install.sh foundrypdm-host-<release name>.tar.gz
   ```

3. The installer checks the file. It then installs PostgreSQL and dbus, makes the `pdm` user and the
   database, and starts the server. It waits until the server answers.
4. Run the installer again after any change to `/etc/foundrypdm/foundrypdm.env`. It is safe to run
   again.

The installer keeps the settings files that already exist. It makes them only the first time.

## 4. Settings

The settings are in `/etc/foundrypdm`, readable by root only:

| File | What it holds | After a change |
|---|---|---|
| `foundrypdm.env` | The host name, the listen address, the database password, the upload limit, the backups, the key file and the public address | Run `install.sh` again |
| `pdm.env` | The server's own settings, as in DEPLOY.md, step 3 | Run `systemctl restart foundrypdm-server` |
| `server.env` | Written by `install.sh`. Do not edit it | Not needed |
| `secrets/` | The settings key, and a mail service-account key if you use one | Restart the server |

1. Open `/etc/foundrypdm/foundrypdm.env`. Set `PDM_HOSTNAME` to your host name.
2. Run `sudo bash /opt/foundrypdm/install.sh <release file>`.

## 5. The organization and the first administrator

Use one way only.

First way: the setup page in the browser. Set up the reverse proxy in section 6 first.

1. Print the setup code on the host:
   ```
   sudo journalctl -u foundrypdm-server --no-pager | grep "first-run setup" | tail -n 1
   ```
   The code is the word before "(it works once".
2. Open `https://<PDM_HOSTNAME>/` in a browser. The setup page opens.
3. Enter the organization name, your name, your email and a password.
4. Enter the setup code in the setup code field.
5. Select Finish setup. The browser signs you in as the first administrator.

The code works once. The setup page closes when an account exists.

Second way: the command line on the host. Run these commands:

```
sudo foundrypdm-cli create-org --name "<organization name>"
sudo foundrypdm-cli create-user --org "<organization name>" --email <you@...> \
    --display-name "<your name>" --role admin --password='<a password>'
```

Then sign in at `https://<PDM_HOSTNAME>/` through the reverse proxy.

## 6. The reverse proxy

The server listens on `PDM_LISTEN` (default `127.0.0.1:8080`). It has no HTTPS of its own. Put a
reverse proxy in front of it. DEPLOY.md, section "Your own reverse proxy", lists what the proxy
must do: forward every path, allow the upload size, turn off buffering for `/events/stream`, set
`X-Forwarded-For` to the client address, and allow long uploads.

- With the proxy on this host, keep `PDM_LISTEN` on `127.0.0.1`.
- With the proxy on another host, the server must listen on an address that the proxy can reach.
  Then the firewall must let only that proxy reach the port. Any other client could send its own
  `X-Forwarded-For` header.

## 7. Mail

Set mail as in DEPLOY.md, step 8. In the portal, set the portal address to `https://<PDM_HOSTNAME>/`.
Then click "Send test".

## 8. Backups

The timer runs `backup.sh` every night at 02:30, with a random delay of up to ten minutes. The
backups go to `PDM_BACKUP_DIR`, which is `/var/backups/foundrypdm` by default.

- `systemctl list-timers foundrypdm-backup.timer` shows the next run.
- `systemctl status foundrypdm-backup.service` shows the last run.
- `sudo bash /opt/foundrypdm/backup.sh` runs one backup now.
- `last-success` in the backup folder shows the last good backup.

Copy the backup folder off the host. A backup on the same disk does not protect you from a disk
failure. Keep your own copies of `foundrypdm.env`, `pdm.env` and the settings key. The backup does
not include them.

## 9. A restore test

Test a restore before you need one. On a new host, put your copies of the settings files and the key in place first (see "The settings key"). Then run:

```
sudo bash /opt/foundrypdm/restore.sh /var/backups/foundrypdm                  # onto an empty server
sudo bash /opt/foundrypdm/restore.sh /var/backups/foundrypdm --replace        # over a server that has data
sudo bash /opt/foundrypdm/restore.sh /var/backups/foundrypdm --skip-bad-files # without files that do not match their names
```

With `--replace`, the script saves what is there first, in `db/pre-restore-<time>.dump`.

The script first compares each stored file in the backup with its SHA-256 name. If a file does not
match, it changes nothing and names the file. This step reads every stored file, so it takes longer
on a large store.

## The settings key

The settings key seals the mail password and the mail token. Its file is named by
`PDM_SETTINGS_KEY_FILE` in `foundrypdm.env`. The installer makes it once and never overwrites it.
Keep a copy of the key apart from the backups. DEPLOY.md, "Settings key", says what to do when the
key is missing.

To use your copy of the key, for example on a new host before a restore:

1. Copy `foundrypdm.env` and `pdm.env` to `/etc/foundrypdm`. Set their mode to 600.
2. Copy the key file to the path that `PDM_SETTINGS_KEY_FILE` names in `foundrypdm.env`.
3. Run `install.sh`. It keeps both files and sets the key file owner to `pdm`, mode 600.
4. Run the restore test in section 9.

## Upgrading

1. On the build machine, build the image from the new commit, and make a new release file with a
   new release name.
2. On the host, run:

   ```
   sudo bash /opt/foundrypdm/backup.sh
   sudo tar -xzf foundrypdm-host-<new release name>.tar.gz -C / opt/foundrypdm
   sudo bash /opt/foundrypdm/install.sh foundrypdm-host-<new release name>.tar.gz
   ```

   Write down the dump name that `backup.sh` prints, for example `pdm-<UTC time>.dump`. Keep the
   old release file.

3. Open `https://<PDM_HOSTNAME>/version`. Check that it shows the new build.

### To roll back

**Caution.** Do not restore before you install the old release. `restore.sh` starts the installed
server, and a newer server updates the restored database again. Name the dump when you run
`restore.sh`. With no dump named, `restore.sh` takes the newest dump, which can be from after the
upgrade.

1. Install the old release. Unpack it, then run `install.sh` with its release file:

   ```
   sudo tar -xzf foundrypdm-host-<old release name>.tar.gz -C / opt/foundrypdm
   sudo bash /opt/foundrypdm/install.sh foundrypdm-host-<old release name>.tar.gz
   ```

   The old server starts on the newer database. It does not check the database version.

2. At once, restore the dump from before the upgrade. Name the dump that you wrote down, and add
   `--replace`:

   ```
   sudo bash /opt/foundrypdm/restore.sh /var/backups/foundrypdm /var/backups/foundrypdm/db/pdm-<time>.dump --replace
   ```

3. Open `https://<PDM_HOSTNAME>/version`. Check that it shows the old build.

Changes made after the upgrade are lost. The `pre-restore-<time>.dump` in `db/` holds them, with
the newer schema. `backup.sh` does not prune `pre-restore` dumps, so delete one when you do not
need it.

## Day to day

```
systemctl status foundrypdm-server        # running or not
journalctl -u foundrypdm-server -f        # the server log
sudo systemctl restart foundrypdm-server  # after a change to pdm.env
cat /var/backups/foundrypdm/last-success  # the last good backup
```

**Locked out.** If every administrator is held, run this on the host:

```
sudo foundrypdm-cli set-password --org "<org>" --email <admin> --password='<new>'
```

## Limits

- The release holds the server, `pdm-cli`, Sparrow and the web portal. The SolidCraft CLI is added
  only when the image holds it.
- The installer uses Debian's PostgreSQL package and Debian's locale support.
