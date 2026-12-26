# FoundryPDM server with Docker

This folder runs the FoundryPDM server with Docker Compose. It starts three containers:

- `pdm`: the server.
- `postgres`: the PostgreSQL 17 database.
- `proxy`: an nginx front end with HTTPS. It is the only part that the network reaches.

The folder also holds a nightly backup, a restore script and the steps to upgrade.

To run the server on a host without Docker, see `host/INSTALL.md`.

Status: tested on one Linux host with a throwaway stack: build-image.sh, make-cert.sh, init.sh,
HTTPS through nginx, a sign-in, an upload, backup.sh, and restore.sh into a fresh database.

## Decisions before you start

1. **The host.** A Linux machine with Docker Engine and the Compose plugin. Plan its disk space
   for the database, the stored files and the backups.
2. **The host name.** The name that clients use, for example `pdm.example.com`. The name must
   resolve to the host on your network.
3. **The certificate.** Either a private certificate authority from `make-cert.sh` (clients must
   trust its `ca.pem`), or a certificate from a public provider.
4. **The backups.** The folder on the host, the days to keep, and where a copy goes off the host.
5. **The organization name** and the first administrator.
6. **Mail.** The route to use: SMTP, the Gmail API, or JMAP. Set the sending address in the portal.
7. **A reverse proxy.** Use the bundled front end, or your own proxy (see "Your own reverse
   proxy").

## Setting it up

### 1. Build the image

1. On a machine with Docker and this repository, run:

   ```
   bash deploy/build-image.sh <tag> <output folder>
   ```

2. Leave out `<tag>` to use the short commit hash.
3. Note the image name that the script prints, for example `foundrypdm-server:<tag>`.

The build uses `docker/Dockerfile.standalone` from the repository. It needs no other checkout.
The build reads the last commit only. Commit your changes first.

This image bundles no tools (no Dutchman, no web editors): the server
downloads them at runtime when a job needs them, and a host admin chooses
install, repository and version for each in Settings › System. See
[docs/docker-server.md](../docs/docker-server.md) for the image that bundles
them and the `WITH_*` build args that leave tools out.

### 2. Copy the files and load the image

1. Make a folder on the server:

   ```
   sudo mkdir -p /opt/foundrypdm
   ```

2. Copy the contents of this `deploy/` folder into `/opt/foundrypdm`.
3. Copy the image file and its `.sha256` file to the server.
4. Check the image file:

   ```
   sha256sum -c foundrypdm-server-<tag>.tar.gz.sha256
   ```

5. Load the image:

   ```
   sudo docker load -i foundrypdm-server-<tag>.tar.gz
   ```

The database and proxy images download on the first start. The server needs internet access
for that start only.

### 3. Make the settings files

1. Go to the folder:

   ```
   cd /opt/foundrypdm
   ```

2. Run the first-run script:

   ```
   sudo bash init.sh
   ```

   The script makes `.env`, `pdm.env` and the settings key. It then stops and lists what is
   missing. This is expected.

3. Open `.env`. Set `FOUNDRYPDM_IMAGE` to the image name from step 1.
4. Set `PDM_HOSTNAME` to your host name.
5. Open `pdm.env`. Each setting has a note. Change the settings that your site needs.

### 4. Make the certificate

- **Option A: a private certificate authority.** Run:

  ```
  sudo bash make-cert.sh <host name>
  ```

  This writes `certs/fullchain.pem` and `certs/privkey.pem` for nginx. It also writes
  `certs/ca.pem`, which each client must trust, and `certs/ca.key`. Keep `ca.key` safe, away
  from the server. Run the script again before the certificate expires (397 days).
- **Option B: a public certificate.** Put the certificate chain in `certs/fullchain.pem`. Put
  its private key in `certs/privkey.pem`.

### 5. Start the server

1. Run the first-run script again:

   ```
   sudo bash init.sh
   ```

2. Wait for the message "up". The script waits up to three minutes.
3. If the server is not up, read its log:

   ```
   sudo docker compose logs pdm
   ```

4. Allow only the networks that need the server to reach ports 80 and 443. The database and the
   server publish no port to the network.

### 6. Check the server

1. Open `https://<PDM_HOSTNAME>/version` in a browser. It shows the build of the server.
2. Open `https://<PDM_HOSTNAME>/` and check that the sign-in page loads.

### 7. Create the organization and the first administrator

Use one way only.

First way: the setup page in the browser.

1. Print the setup code on the server:
   ```
   sudo docker compose logs pdm | grep "first-run setup" | tail -n 1
   ```
   The code is the word before "(it works once".
2. Open `https://<PDM_HOSTNAME>/` in a browser. The setup page opens.
3. Enter the organization name, your name, your email and a password.
4. Enter the setup code in the setup code field.
5. Select Finish setup. The browser signs you in as the first administrator.

The code works once. The setup page closes when an account exists.

Second way: the command line on the server. Run these commands:

```
sudo docker compose exec pdm pdm-cli create-org --name "<organization name>"
sudo docker compose exec pdm pdm-cli create-user --org "<organization name>" --email <you@...> \
    --display-name "<your name>" --role admin --password='<a password>'
```

Use the `--password=` form, because a password can start with `-`. Then sign in at
`https://<PDM_HOSTNAME>/`. Invite the other users from the Administration page.

### 8. Set up mail

1. Sign in as an administrator. Open Settings, then Mail.
2. Set the **portal address** to `https://<PDM_HOSTNAME>/`. Mail links use this address.
3. Choose one way to send mail:
   - **SMTP:** the host, port and login of your mail relay.
   - **Gmail API:** a Google service account with domain-wide delegation for
     `https://www.googleapis.com/auth/gmail.send`. Put its key file in `secrets/`. In
     `pdm.env`, set `PDM_GMAIL_SERVICE_ACCOUNT_FILE` to `/etc/foundrypdm/secrets/<file name>`.
     Then run `sudo docker compose up -d`.
   - **JMAP:** a session address and an API token.
4. Click "Send test".

### 9. Set up the backups

1. Install the nightly timer:

   ```
   sudo cp systemd/foundrypdm-backup.* /etc/systemd/system/
   sudo systemctl daemon-reload
   sudo systemctl enable --now foundrypdm-backup.timer
   ```

2. Run one backup now, to check it:

   ```
   sudo bash backup.sh
   ```

Each run does the following:

- It dumps the whole database. It checks that the dump reads back.
- It copies the stored files that are new since the last run.
- It checks each new file against its name. Each file is named by its SHA-256.
- It checks that every file the database names is in the copy.
- It keeps dumps for `PDM_BACKUP_KEEP_DAYS` days. It always keeps the newest `PDM_BACKUP_KEEP_MIN`.

A good run writes `last-success` in the backup folder. A failed run exits with an error. It
writes `last-failure` and names the step that failed. The timer shows the failure in
`systemctl status foundrypdm-backup.service`.

**Copy the backup folder off the host.** A backup on the same disk does not protect you if that
disk fails. The dumps hold password hashes and the mail settings, so keep the copy private.
Encrypt it if it leaves your site.

**Keep your own copies of these files.** The backup does not include them:

- `.env` and `pdm.env`
- `certs/`, with `ca.key` if you use a private authority
- `secrets/`, with `settings.key`

### 10. Test a restore

Test a restore before you need one, and again from time to time. The restore script first compares
each stored file in the backup with its SHA-256 name. If a file does not match, it changes nothing
and names the file. This step reads every stored file, so it takes longer on a large store.

1. On a second host, or on this host after you remove the volumes, run:

   ```
   sudo bash restore.sh /var/backups/foundrypdm
   ```

2. To restore over a server that has data, add `--replace`:

   ```
   sudo bash restore.sh /var/backups/foundrypdm --replace
   ```

   This saves what is there first, in `db/pre-restore-<time>.dump`.

3. To restore without the files that do not match their names, add `--skip-bad-files`:

   ```
   sudo bash restore.sh /var/backups/foundrypdm --skip-bad-files
   ```

The restore script stops the server, restores the newest dump, copies the stored files back and
starts the server again.

## Your own reverse proxy

Use this section if a reverse proxy already runs on the host or on your network. Otherwise, use
the bundled `proxy` service.

1. Start the database and the server only:

   ```
   sudo docker compose up -d postgres pdm
   ```

2. The server listens on `127.0.0.1`, on the port set by `PDM_SERVER_PORT` (default 8080). Use
   that address as the proxy's upstream. The server must not listen on a public address.
3. Set up the proxy so that it does the following:
   - It forwards every path to the server.
   - It allows request bodies up to `PDM_MAX_UPLOAD_BYTES` (default 2 GiB).
   - It does not buffer the response for `/events/stream`. The server sends the header
     `X-Accel-Buffering: no` on that path.
   - It sets `X-Forwarded-For` to the address of the client only. It drops any value that the
     client sent.
   - It sets `X-Forwarded-Proto` to `https`.
   - It allows long uploads, with read and send timeouts of at least 600 seconds.
4. Keep `PDM_TRUST_PROXY: "1"` in `compose.yaml`. The server then counts failed sign-ins per
   client address.
5. Check the proxy's access log. It must show the real client address, not the proxy's address.

Example for Nginx Proxy Manager, in the advanced settings of the proxy host:

```
set_real_ip_from unix:;
client_max_body_size 2048m;
proxy_request_buffering off;
proxy_read_timeout 600s;
proxy_send_timeout 600s;
send_timeout 600s;
```

The first line stops the proxy from trusting a client address sent in `X-Real-IP`.

## Upgrading

1. On the build machine, build the image from the new commit (step 1).
2. Copy the image file to the server, and load it (step 2).
3. Back up the server:

   ```
   sudo bash backup.sh
   ```

   Write down the dump name that `backup.sh` prints.

4. In `.env`, set `FOUNDRYPDM_IMAGE` to the new image name.
5. Start the new image:

   ```
   sudo docker compose up -d
   ```

6. Open `https://<PDM_HOSTNAME>/version`. Check that it shows the new build.

The server updates the database tables when it starts. The proxy finds the new server container
by itself.

**To roll back, restore the backup from before the upgrade.** The database changes go forward only.
An older server does not check the database version. It starts on a newer database, and it can
fail or write wrong data there.

**Caution.** Set the old image in `.env` before you restore. `restore.sh` starts the server with
the image that `.env` names. A newer image updates the restored database again.

1. In `.env`, set `FOUNDRYPDM_IMAGE` to the old image.
2. Restore the dump from before the upgrade. Name the dump that you wrote down, and add
   `--replace`:

   ```
   sudo bash restore.sh /var/backups/foundrypdm /var/backups/foundrypdm/db/pdm-<time>.dump --replace
   ```

3. Open `https://<PDM_HOSTNAME>/version`. Check that it shows the old build.

## Settings key

The settings key seals the mail password and the mail token in the database. The server reads
the key from the file that `PDM_SETTINGS_KEY_FILE` names. In this kit the file is
`secrets/settings.key` on the host, and the container reads it from `/etc/foundrypdm/secrets`.

- `init.sh` makes the key the first time. It never overwrites the key.
- The key is not in the nightly backup. `backup.sh` reminds you of this after each run.
- Keep one copy of the key apart from the backups. The database and the key together open the
  mail secrets.
- Without the key, the server starts, but mail stops until the key is back.

To use your copy of the key:

1. Copy your key file to `secrets/settings.key` on the host.
2. Set the file mode with `sudo chmod 600 secrets/settings.key`.
3. Restart the server with `sudo docker compose restart pdm`.

To make a new key, because you have no copy:

1. Delete `secrets/settings.key`.
2. Run `sudo bash init.sh`. It makes a new key.
3. Restart the server with `sudo docker compose restart pdm`.
4. Sign in as an administrator. Open Settings, then Mail.
5. Enter the mail password and the mail token again.
6. Click "Send test".

Backups made before the key existed hold the mail secrets in plain text. After you upgrade, change
the mail password and the mail token.

## Locked out

- An administrator can unlock a user, or set the user a new password, from the Administration page.
- If every administrator is held, run this on the server:

  ```
  sudo docker compose exec pdm pdm-cli set-password --org "<org>" --email <admin> --password='<new>'
  ```

  The command also clears the hold.

## Day to day

```
cd /opt/foundrypdm
sudo docker compose ps               # what runs, and its health
sudo docker compose logs -f pdm      # the server log (also proxy and postgres)
sudo docker compose up -d            # apply a changed .env or pdm.env
cat /var/backups/foundrypdm/last-success
```

## Limits of this kit

- The image does not include the SolidCraft CLI or the Dutchman converter. Features that need
  them do not run. To add the CLI, build an image that includes it, and set `PDM_SOLVECRAFT_CLI`
  in `pdm.env`.
- Upstream's update checks are off in `pdm.env`. Upgrades come only from a new image.
