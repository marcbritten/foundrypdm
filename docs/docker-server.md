# Foundry PDM — Docker server

For the self-contained default setup (PostgreSQL and local persistent file
storage), start with the [README](../README.md#set-up-a-docker-server). The
sections below describe the separate advanced development stack with MinIO and
the CAD CLI; its build requires a sibling CAD checkout and a GPU device mapping.

## Layout

Build context is the **parent** of this repo and the CAD checkout (sibling dirs):

```
<workspace>/
  solidcraft-pdm/     # this repo
  solidCraft-WPDM/    # required by this advanced image build
```

## Quick start

```sh
cd <workspace>
docker compose -f solidcraft-pdm/docker/pdm-dev.yml up -d --build
curl http://localhost:8080/healthz   # → ok
```

| Service     | Host port        | Role                         |
|-------------|------------------|------------------------------|
| pdm         | 8080             | API + web portal             |
| pdm-worker  | (internal 8081)  | jobs: preview, analyze       |
| postgres    | 15432            | metadata                     |
| minio       | 19000 / 19001    | blobs + console              |

### First org and admin

Open http://localhost:8080/ (or the dev stack's address). A server with no accounts yet shows a
**setup page** instead of sign-in: organization name, your name, email and password, and an
optional first project. **Finish setup** signs you in as the first administrator, and the setup
page closes itself once any account exists.

The server prints a one-time **setup code** in its log while it has no accounts; the setup page
asks for it (`docker compose … logs pdm | grep "setup page"`). It works once, and the log prints
it again at every start until the setup is done. `PDM_SETUP_CODE=off` opens the setup page
without a code.

The command line still works, and stays the way to set up a server you reach only over SSH:

```sh
docker compose -f solidcraft-pdm/docker/pdm-dev.yml exec pdm pdm-cli create-org --name "Acme"
docker compose -f solidcraft-pdm/docker/pdm-dev.yml exec pdm pdm-cli create-user \
  --org Acme --email you@example.com --display-name "You" --role admin \
  --password "<password>"
```

Open http://localhost:8080/ and sign in.

This first admin is also the server's **host admin**: the account that changes what every
organization on the server shares (System › CAD CLI, SolidCraft web editor, ArtCraft editors and
Dutchman release channel, including each product's auto-update switch; Settings › Preview
renderer) and makes other admins host admins (Administration › Users).
Other admins, in this organization or another, manage only their own organization until a host
admin makes them host admins. On an upgraded server, see who holds it with `host-admin list`. To
hand over or recover access:

```sh
docker compose -f solidcraft-pdm/docker/pdm-dev.yml exec pdm pdm-cli host-admin list
docker compose -f solidcraft-pdm/docker/pdm-dev.yml exec pdm pdm-cli host-admin grant \
  --email someone@example.com [--org Acme]
```

`host-admin revoke` takes the same options and refuses to remove the last host admin.

## Environment (DB and storage)

Set these on **pdm** and **pdm-worker**. Compose already sets them for the bundled Postgres/MinIO.

| Variable | Example | Meaning |
|----------|---------|---------|
| `PDM_DATABASE_URL` | `postgresql://pdm:pdm@postgres:5432/pdm` | Postgres connection string. Encode the special characters of the password, for example `%2F` for `/`. The log shows the host and port (or the socket folder) and the database name, not the user or the password |
| `PDM_SETUP_CODE` | unset | The first-run setup page (the browser makes the org and first admin while the server has no accounts) asks for a one-time code printed in the log. `off` opens the page without a code. |
| `PDM_S3_ENDPOINT` | `http://minio:9000` | S3-compatible API |
| `PDM_S3_BUCKET` | `pdm` | Bucket name (create it first) |
| `PDM_S3_ACCESS_KEY` | `pdm` | S3 access key |
| `PDM_S3_SECRET_KEY` | `pdmsecret` | S3 secret |
| `PDM_STORAGE_LOCAL` | `/var/lib/pdm/blobs` | Store the blobs in a folder on the server's disk instead of S3/MinIO. The folder must exist (the server creates it when missing) and passes the [vault folder check](#vault-folder-check) before the server writes to it. Set it on both the API and the worker. |
| `PDM_BUILD_TAG` | `V.01-37` | Shown in the portal / `/version` |
| `PDM_SOLVECRAFT_CLI` | `/usr/local/bin/solidcraft-cli` | CLI for snapshots |
| `PDM_DUTCHMAN_CLI` | `/usr/local/bin/dutchman` | Dutchman binary (native CAD → SolidCraft with feature history) |
| `PDM_DUTCHMAN_UPDATE` | `1` | Pull the referenced Dutchman release (boot + hourly + on first conversion); `0` opts out |
| `PDM_DUTCHMAN_UPDATE_HOURS` | `1` | Hours between Dutchman release checks |
| `PDM_DUTCHMAN_CHANNEL` | — | Host-level channel override for the update loop (`latest`, `nightly`, or a tag); the server's System › Dutchman channel (set by a host admin) otherwise wins |
| `PDM_DUTCHMAN_TIMEOUT_SECS` | `1800` | Wall-clock limit for one Dutchman conversion (the org can override it) |
| `PDM_DRAWING_PDF_TIMEOUT_SECS` | `300` | Wall-clock limit for one SolidCraft CLI run of the `drawing.pdf` job (two runs for each drawing of a release) |
| `PDM_CLI_UPDATE` | `1` | Auto-update the bundled SolidCraft CLI (boot + every 6 h); `0` opts out |
| `PDM_CLI_UPDATE_HOURS` | `6` | Hours between SolidCraft CLI release checks |
| `PDM_WEB_UPDATE` | `1` | Auto-update the bundled SolidCraft web editor (boot + every 6 h); `0` opts out |
| `PDM_GMAIL_SERVICE_ACCOUNT_FILE` | `/run/secrets/pdm-gmail-sa.json` | Key file (JSON) of the Google service account for the Gmail API mail mode. Read at each send. Set it on the service that sends the mail, and mount the file read-only. |
| `PDM_MAIL_OAUTH_TEST` | off | Set to `1` to allow `http://` for mail addresses, including the mail sign-in and session addresses, and to read the two overrides below. Tests only. The server logs a warning at start when it is on, and it refuses to start unless `PDM_PUBLIC_URL` is a loopback address. See [Mail accounts](mail-accounts.md). |
| `PDM_GOOGLE_ISSUER_OVERRIDE` | unset | Replaces the Google issuer address of the signed-in Google mail mode. Read only with `PDM_MAIL_OAUTH_TEST=1`. Tests only. |
| `PDM_GMAIL_API_BASE` | unset | Replaces the Gmail API address. Read only with `PDM_MAIL_OAUTH_TEST=1`. Tests only. |
| `PDM_SETTINGS_KEY_FILE` | unset | File that holds the settings key. It seals the SMTP password and the JMAP token. Read once at start. See "Settings key". |
| `PDM_SETTINGS_KEY_REQUIRED` | `off` | When `1` or `true`, a new SMTP password or JMAP token is refused while no settings key is set (409, `settings_key_not_set`). A save that sends no new secret still works. |
| `PDM_RELEASE_MESSAGES_POLL_SECS` | `5` | How often the worker looks for new outbox rows and due deliveries. Range 1 to 3600. Read once at start. |
| `PDM_RELEASE_MESSAGES_RETRY_SECS` | `60` | The wait before the first retry of a release message. Each next wait doubles, up to 1 hour. Range 1 to 3600. Read once at start. |
| `PDM_RELEASE_MESSAGES_MAX_ATTEMPTS` | `10` | The number of tries before a release message delivery is `failed`. Range 1 to 100. Read once at start. |
| `PDM_RELEASE_MESSAGES_ALLOW_HTTP` | `off` | When `1` or `true` (any case), an endpoint may use an `http:` URL, for tests and a local network. Read once at start. |
| `PDM_WEB_UPDATE_HOURS` | `6` | Hours between SolidCraft web release checks |
| `PDM_CRAFT_UPDATE` | `1` | Auto-update the bundled ArtCraft editors (PdfCraft / CadCraft, boot + every 6 h); `0` opts out |
| `PDM_CRAFT_UPDATE_HOURS` | `6` | Hours between ArtCraft editor release checks |
| `PDM_DUTCHMAN_REPO` | — | Host-level repo override for Dutchman (`owner/repo`); the server's System › Dutchman repository otherwise wins |
| `PDM_IMAGE_EXCLUDED_TOOLS` | — | Comma-separated tool API names (`dutchman`, `solidcraft-web`, `pdfcraft`, `cadcraft`) the image was built without; they start off in Settings › System, once per database. The image's own `/etc/pdm/excluded-tools` file (written by the `WITH_*` build args) works the same. See [Image build](#image-build) |
| `PDM_WORKER` | `0` on API, `1` on worker | Whether this process claims jobs |
| `PDM_WORKER_CONCURRENCY` | `4` | Parallel jobs this worker runs (per worker) |
| `PDM_WORKER_NAME` | `HOSTNAME`, else the machine hostname, else `worker` | The worker's name in the System panel's Workers list |
| `PDM_WORKER_KINDS` | unset — every kind | Comma-separated job kinds this worker claims; a remote worker takes the heavy ones. See [Remote workers](remote-workers.md) |
| `PDM_LOCK_LEASE_HOURS` | `24` | Check-out lease |
| `PDM_FEED_HOLD_BACK_SECS` | `30` | The release feed (`GET /releases`) holds back releases newer than this many seconds, so a release that commits late can never sort before a cursor the consumer already holds (`0` to `3600`; `0` = no hold-back). `GET /releases/{id}` is never held back. See [ERP release feed](api-specification.md) |
| `PDM_HARD_DELETE_ROLE` | `editor` | The role that may hard-delete a project or an item: `editor` or `admin`. Another value keeps `editor` and logs a warning. |
| `PDM_SESSION_IDLE_MINUTES` | `120` | A web sign-in ends after this many minutes without a request (`0` = never); see [Sign-in sessions](#sign-in-sessions) |
| `PDM_SESSION_LIFETIME_MINUTES` | `720` | A web sign-in ends this many minutes after it was made, however busy (`0` = no limit) |
| `PDM_PASSWORD_MIN_LENGTH` | `4` | The least number of characters in a new password, from `4` to `1024`. A value outside that range, or not a whole number, keeps `4` and logs a warning. |
| `PDM_PASSWORD_REFUSE_COMMON` | `off` | When `1` or `true`, a new password is also refused if it is a common password, or the account's email or the part of the email before "@". |
| `PDM_PASSWORD_ENDS_SESSIONS` | `off` | When `1` or `true`, a new password ends the account's other portal sign-ins. API tokens and device tokens stay. |
| `PDM_LOGIN_FREE_ATTEMPTS` | `5` | Failed sign-ins on an account before its next attempt waits |
| `PDM_LOGIN_BASE_WAIT_SECS` | `30` | The first wait after the free attempts. Each further failure doubles it |
| `PDM_LOGIN_MAX_WAIT_SECS` | `3600` | The longest wait on an account |
| `PDM_LOGIN_MAX_FAILURES` | `100` | Failed sign-ins on an account before sign-in is held until an administrator unlocks it or sets a new password |
| `PDM_LOGIN_IP_FAILURES` | `100` | Failed sign-ins from one address within the window before that address waits (`0` = no limit) |
| `PDM_LOGIN_IP_WINDOW_SECS` | `900` | The window for the address limit |
| `PDM_TRUST_PROXY` | off | Set to `1` behind your own proxy. The address is then the last `X-Forwarded-For` entry. Without it, every client behind the proxy shares one address |
| `PDM_INVITE_LINK_HOURS` | `72` | How long an invitation's password link works, in hours (`1` to `720`). The link points to the portal address in Settings > Mail. A value below `1` keeps the default, and a larger one counts as `720` |
| `PDM_RESET_LINK_MINUTES` | `60` | How long a new-password link that an administrator sends works, in minutes (`1` to `1440`). A value below `1` keeps the default, and a larger one counts as `1440` |
| `PDM_PUBLIC_URL` | unset | The address that browsers use, for example `https://pdm.example.com`. The company sign-in redirect address is this address plus `/auth/oidc/callback`. It is needed for company sign-in (`PDM_OIDC_ISSUER`) and for mailbox sign-in, see [Mail accounts](mail-accounts.md). A value that is not valid stops the start when company sign-in is on. Otherwise the server logs a warning, names the variable, and ignores the value. With `PDM_MAIL_OAUTH_TEST=1` the value must be a loopback address, or the start stops. |
| `PDM_OIDC_ISSUER` | unset | The issuer URL of the company sign-in provider, with its path and trailing slash. Empty or unset turns company sign-in off. Must use `https://` unless `PDM_OIDC_ALLOW_HTTP=1`. See [Company sign-in](company-sign-in.md). |
| `PDM_OIDC_CLIENT_ID` | unset | The client ID of the OIDC client at the provider. Required when `PDM_OIDC_ISSUER` is set. |
| `PDM_OIDC_CLIENT_SECRET_FILE` | unset | File that holds the client secret of the OIDC client, trimmed. Required when `PDM_OIDC_ISSUER` is set. The server never prints the secret. |
| `PDM_OIDC_ORG` | unset | The name of the organization that company sign-ins use. Required when `PDM_OIDC_ISSUER` is set. |
| `PDM_OIDC_BUTTON` | `Sign in with company account` | The text of the company sign-in button. Empty or unset keeps the default. |
| `PDM_SCIM_TOKEN_FILE` | unset | File that holds the bearer token that the identity provider sends to `/scim/v2`, trimmed, at least 32 characters. Set it to turn leaver sync on. Leaver sync also needs `PDM_OIDC_ISSUER` and `PDM_OIDC_ORG`. Without them it stays off, and the start log names the missing setting. A token that is too short, or a file that cannot be read, stops the start. The server never prints the token. See [Company sign-in](company-sign-in.md), "Leaver sync (SCIM)". |
| `PDM_OIDC_ALLOW_HTTP` | off | Set to `1` to allow an `http://` issuer. Use it on test stacks only. It is accepted only when `PDM_PUBLIC_URL` is `127.0.0.1`, `::1` or `localhost`, or the server refuses to start. The server logs a warning at start when it is on. |

If a held administrator cannot sign in, and no other administrator can clear the hold, run `pdm-cli set-password` on the server. It sets a new password for the user and clears the hold. This is the recovery route for a held sole administrator.
| `PDM_MAX_UPLOAD_BYTES` | `2147483648` | Upload cap (2 GiB) |
| `SOLIDCRAFT_GPU` | `auto` | `auto` / `hardware` / `software` / `cpu`. Previews do not use it: each preview job passes the server-wide **Preview renderer** choice instead (see [GPU](#gpu-thumbnails)) |
| `PDM_PORTAL_DIR` | `/opt/pdm/portal` | Static web UI (index.html, app.js) |
| `PDM_SIGNIN_ORG` | — | API only. Name of the organization whose branding (name, logo, colors) the sign-in page shows. Unset or blank: a server with exactly one organization shows that one's; a server with several shows the defaults. A name no organization has turns sign-in branding off |

The sign-in page is public: anyone who can reach the server sees the sign-in organization's
display name and logo (`/public/branding*`, see `docs/api-specification.md`). After sign-in,
`GET /settings/branding` returns each user's own organization's branding, whatever
`PDM_SIGNIN_ORG` says.

### Vault folder check

When `PDM_STORAGE_LOCAL` names a folder, the server validates it at start, before any blob is
written: it checks that the folder exists and can be listed, that a file can be written,
fsynced, read back and deleted, that a file can be renamed over another (atomic replacement),
that an exclusive advisory lock (`flock`) is held by one process and refused by the next, which
filesystem backs the folder (a network share warns), and what a cloud-sync client may have left
in it (provider markers in the path, conflict copies, interrupted-write leftovers — warnings).

A check that fails (permissions, writes or atomic replacement) blocks blob writes:
uploads, check-ins and jobs answer with the reason, while reads keep working. The locking check
warns instead of failing when locks are unavailable or kept on the node (an NFS mount with
`local_lock=flock`): the store replaces blobs by atomic rename and never takes advisory locks,
so a missing lock capability must not block uploads over something nothing uses. The start log
names every failed check, and the System panel (host admins) shows the folder, its report and a
**Check vault folder** button that re-runs the check; a report without failures lifts the block.
The probes write and remove their own files, so re-checking is safe at any time. Re-checks run
one at a time and give up after 30 s: a folder that does not answer (a hung mount) leaves the
stored report and any write block in place. Every process
with the folder mounted (each API process and the worker) validates at its own start and gates
its own writes; re-checking lifts the block on the process that received the request, so after
fixing a folder, restart the stack (or re-check each process) to bring them all back.

The same checks run from the command line before a deployment:

```sh
pdm-cli vault-check /var/lib/pdm/blobs        # human-readable report, exit 1 on failures
pdm-cli vault-check /var/lib/pdm/blobs --json # the same report as JSON
```

With no folder argument it checks `PDM_STORAGE_LOCAL`. Cloud-synced folders (OneDrive, Dropbox,
Nextcloud, …) work but are not recommended for the vault: the sync client owns the files, and
online-only placeholders, conflict copies and re-uploads of stale files are exactly what the
check warns about. Prefer a folder outside the sync root, or mark it offline-available.

### Sign-in sessions

Signing in with a password (the portal or the Onshape panel, `POST /auth/login`) makes a web
sign-in. It ends after `PDM_SESSION_IDLE_MINUTES` without a request (default 120) or
`PDM_SESSION_LIFETIME_MINUTES` after it was made (default 720, 12 hours), whichever comes first,
and the portal asks the person to sign in again. Signing out ends it at once. Two things count
as use besides clicking around: the portal's optional auto-refresh, whenever it refreshes (a page
that only receives [live updates](#live-updates) does not count), and an open web editor (SolidCraft or another CAD editor) in a visible tab, so modelling for a long
time doesn't end the sign-in; the lifetime still applies. If a sign-in ends while a web editor is
open, the portal stays on the editor so the model can still be downloaded. A value that is not a
whole number of minutes keeps the default.

CAD connectors, agents and scripts should use an API token, which an administrator creates for
a user in Administration (or with `pdm-cli create-token`): API tokens never expire on their own.

### Live updates

Open portal pages hear about changes as they happen, over `GET /events/stream` (Server-Sent
Events): every change recorded in the activity log (items, versions, projects, approvals, users,
laser nests) and every background job that starts, finishes or fails sends a short hint saying
what changed, not the details. With Auto-refresh on, list views refresh when a change concerns
them (at most once every three seconds); otherwise, and on item and administration pages, a bar
names who changed it and offers Refresh. Pages whose changes are not recorded in the activity log
yet (settings, the tool library, machines, post-processors, sheet-metal standards, system) keep
the six-second Auto-refresh. Jobs run by a separate worker process (`PDM_WORKER=0` on the API)
reach the browsers too, through PostgreSQL `LISTEN`/`NOTIFY`; each API process keeps one database
connection for this. That connection must reach PostgreSQL directly or through a session-mode
pooler: a transaction-mode pooler (PgBouncer's `pool_mode = transaction`) drops notifications.
While the listener is not connected the stream answers 503, and pages fall back to refreshing
every six seconds when Auto-refresh is on.

Behind a reverse proxy the stream must be passed through unbuffered and allowed to stay open. The
server sends `X-Accel-Buffering: no`, which Nginx honors, and a heartbeat every 25 seconds, so any
read timeout of a minute or more is enough. To set it explicitly in Nginx:

```nginx
location /events/stream {
    proxy_pass http://pdm:8080;
    proxy_http_version 1.1;
    proxy_set_header Connection "";
    proxy_buffering off;
    proxy_cache off;
    proxy_read_timeout 1h;
}
```

Keep response compression off for this path: a compressing proxy holds events back. Over plain
HTTP/1.1 a browser opens only six connections per server, so the portal lets the stream of a tab
that stays hidden go after 30 seconds and catches up when the tab is shown again; HTTP/2 (which
most TLS proxies speak to browsers) lifts that limit.

### External Postgres

Point `PDM_DATABASE_URL` at your server, e.g.

```
postgresql://pdm:<password>@db.example.com:5432/pdm
```

The process runs migrations on boot. The DB user needs permission to create tables.

### External S3

Set `PDM_S3_*` to AWS, MinIO, Garage, etc. Create the bucket before starting PDM.

### Settings key

When a settings key is set, the SMTP password and the JMAP token are stored sealed, with AES-256-GCM. The server seals them with a key that it reads from a file outside the database. Set `PDM_SETTINGS_KEY_FILE` to the path of that file. You choose the path. Without a key, the secrets are stored in plain text, as before. With `PDM_SETTINGS_KEY_REQUIRED` on, a new secret is refused in place of that, and the start log says so. A mailbox sign-in is the exception: a connect needs a ready key, and a new OAuth client secret needs one too. The refresh token of a mailbox is a long-lived grant to send mail, so it is never stored in plain text. See [Mail accounts](mail-accounts.md).

The file holds 64 hex characters, which is one 32-byte key. Make it with:

```
openssl rand -hex 32 > /srv/pdm/secrets/settings.key
chmod 600 /srv/pdm/secrets/settings.key
```

- Set the file mode to 0600, so only the account that runs the server can read it. On Unix, a key file that other users can read is logged at start with its mode, and the server still uses it.
- The file holds one key. The server reads at most 1 KiB of it. A larger file is broken, with the reason `key file too large`. A byte order mark at the start of the file is ignored.
- Keep the key out of database and file backups. Keep a copy of the key in a place of your own. A backup of the database holds the sealed secrets, and without the key they cannot be opened.
- In a container, mount the file into the container and set the variable to the path inside it.
- The server reads the key once at start. Restart the server after you change the file.

The state of the key shows in **Settings → Mail server**. The server log names the state at start: `not set`, `ready` or `broken`. It never names the key itself.

What happens in each state:

- **No key set.** The server starts. A new password or token is stored in plain text, as it was before the settings key existed. The mail card shows a warning: "Secrets are stored without encryption." Plain secrets still send. A stored sealed secret that cannot be opened makes the mail not configured.
- **Key file missing, unreadable or not 64 hex characters.** The server starts. A new password or token is refused with `settings_key_broken`. Sends that need a sealed secret fail with `settings_key_broken`. Secrets stored in plain text still send.
- **Key changed.** A sealed secret that does not open with the current key fails its send with `settings_secret_unreadable`. Restore the old key file and restart the server, or enter the password or token again. A new save replaces the sealed value.
- **Ready key at start.** The server seals each secret that is still stored in plain text, in one database transaction. The log counts the organizations it changed. A new password or token is sealed when you save it.

**Secrets saved before the key was set.** A password or token that was stored in plain text before the key existed is still in old database backups and in the row history of the database. Sealing it at start does not remove those copies. After the first start with a key, change the SMTP password and the JMAP token at the mail provider, then enter the new values in Settings.

## GPU (thumbnails)

Preview snapshots use the server-wide GPU policy set under **Settings → Preview renderer** (host admin only; `auto` / `GPU` / `GPU software` / `CPU`; default `auto`). The worker passes it to the CLI as `SOLIDCRAFT_GPU` for every preview job, so a `SOLIDCRAFT_GPU` set on the host does not change previews. The policy matters for **Viewport snapshot** previews (and the coarse viewport fallback for very large models); the default **Transparent product render** style uses the CPU product-image renderer. With `auto`, a viewport snapshot uses Vulkan when `/dev/dri` is visible and falls back to the CPU on hosts without a GPU. Compose passes `/dev/dri`.

If compose fails on a machine with no `/dev/dri`, remove the `devices:` block from `docker/pdm-dev.yml`.

## CAD → SolidCraft conversion (Dutchman)

**Convert to SolidCraft** (item versions tab, "Import to SolidCraft" in the
item right-click / ⋮ menus, and "Edit in SolidCraft web" on a native version)
runs the worker's `cad.solidcraft` job. **Import from Onshape**
(project Settings → "Import from Onshape (Dutchman)", `POST
/projects/{id}/onshape-import`) fetches a Part Studio with the org's Onshape
API keys through `dutchman onshape fetch` (the referenced build must carry the
Onshape reader — pick the *Onshape preview* or *Nightly* channel in System ›
Dutchman), checks the `.onshape-bundle` in as a version, and runs the same
conversion.

To import and convert a Part Studio:

1. Configure the organization's Onshape access key and secret in **Settings → Onshape**.
2. Select and update a Dutchman build with the Onshape reader in **System → Dutchman**.
3. Open the destination project's **Settings → Import from Onshape (Dutchman)**.
4. Paste the Part Studio's workspace or version URL and optionally enter a name / part number.
5. Leave **Check in the converted SolidCraft design** selected and click **Import**.
   PDM saves the source bundle, converts it, then checks in the `.sc` design as
   another version. If unchecked, the source bundle and derived conversion
   remain available without checking in the `.sc` design.

Folder sync does not need to be enabled. Re-importing the same Part Studio
updates its existing item; a link already associated with another project
returns a conflict. Import and conversion jobs are visible in **Tasks**.

### Manual Onshape STEP fallback

If direct import fails, export the desired Part Studio from Onshape as STEP.
In the same project Settings section, choose the `.step` or `.stp` file under
**Manual STEP fallback** and click **Upload STEP**. Keep **Check in the converted
SolidCraft design** selected to also convert and check in the `.sc` result.
This path does not require Onshape credentials or an Onshape-capable Dutchman
build; it uses the ordinary STEP converter and preserves geometry rather than
the original Onshape feature history.

The Part Studio URL is optional for manual uploads. Supply it to reuse the
item linked to that document element, including an empty item created by a
failed direct import. With no link, PDM creates a new item. The STEP remains
available if conversion fails; retry **Convert to SolidCraft** on its version.

If Tasks reports `unrecognized subcommand 'onshape'`, the installed Dutchman
does not have the Onshape reader. In particular, stable **0.2.10** does not
provide this command. Select **onshape-preview-2** in **System → Dutchman**, save
and update, then retry the URL import. A current stable release is not necessarily
an Onshape-capable release. The import page keeps the job ID and failure message
visible alongside the STEP fallback.

Dutchman runs on a **release channel** chosen for the whole server by a host admin in **System ›
Dutchman** (dropdown: latest stable, nightly, the Onshape-preview builds, or a
pinned tag). The PDM keeps the host on that channel: at boot, hourly, and on
the first conversion that references it. Conversion options (preset, part
positions, history verification, timeouts, Onshape call budget) are the same
panel's "Conversion settings" fields.

The `cad.solidcraft` job:

- Native CAD formats — Fusion (`.f3d`/`.f3z`), Inventor (`.ipt`/`.iam`),
  SolidWorks (`.sldprt`/`.sldasm`), FreeCAD (`.FCStd`), CATIA (`.CATPart`),
  Rhino (`.3dm`), Creo View (`.pvz`), ACIS (`.sat`/`.sab`/`.smt`/`.smb`) and
  STEP (`.step`/`.stp`) — convert through [Dutchman
  Convert](https://github.com/dutchman-cad/dutchman), which decodes the native
   file into a SolidCraft design **with editable feature history where it
   maps** (Onshape bundles `.onshape-bundle` the same way, through a build with
   the Onshape reader). The PDM keeps the host on the referenced release: the
   image bakes the newest stable in at build time
   (`docker/install-dutchman.sh`), the server re-checks GitHub on boot and
   hourly, and a conversion job pulls the referenced release on demand when the
   binary is missing or from another channel. `PDM_DUTCHMAN_UPDATE=0` opts out
   (offline hosts); `PDM_DUTCHMAN_TIMEOUT_SECS` (default 1800) bounds one
   conversion (the org's Settings field overrides it).
- Meshes (`.stl`/`.obj`/`.3mf`/`.glb`/`.gltf`) and IGES (`.igs`/`.iges`)
  restate through the SolidCraft CLI (`PDM_SOLVECRAFT_CLI`) as geometry only.
 - System › **Dutchman (feature-tree converter)** shows the channel menu,
   installed build and conversion settings, with a check/update button
   (`GET/PUT /settings/dutchman`, `POST /settings/dutchman/update`).
 - System › **ArtCraft editors (PdfCraft, CadCraft)** shows the bundled
   getartcraft.com web apps, installed vs latest for each, with an update
   button (`GET /settings/artcraft`, `POST /settings/artcraft/update`).
 - Every bundled tool (SolidCraft CLI, SolidCraft web, Dutchman, ArtCraft
   editors) has an **Install** switch, a **Repository** field and a **Version**
   menu in the System panel (host admin; `PUT /settings/tools/{tool}`,
   `GET /settings/tools/{tool}/versions`). Install off means the server never
   downloads or updates the tool and its features stop working; the repository
   is any GitHub `owner/repo` (checked to exist with releases before saving);
   the version is `latest`, `nightly` where the repo publishes one, or a
   pinned tag. A change installs the tool right away, and the env vars above
   stay the deployment-level override (a set variable locks its field).
   **Remove installed files** turns the tool's Install switch off with the
   removal, so the hourly loop does not reinstall it. The older
   **Auto-update** switch (`PUT /settings/auto-update`) still works: off
   turns the covered tools' Install switches off, on turns them back on; the
   repo and the version are never touched.

The source version is never modified: the conversion is stored as a derived
artifact and can be checked in as a new version.

## Image build

```sh
# from <workspace>
bash solidcraft-pdm/docker/build.sh          # arm64 + amd64
PDM_BUILD_TAG=V.01-37 docker compose -f solidcraft-pdm/docker/pdm-dev.yml up -d
```

### Leaving bundled tools out of the image

A server that does not use a bundled tool can leave it out of the image with a
build arg (all default to `1`, every tool in):

| Build arg | Leaves out |
|-----------|------------|
| `WITH_DUTCHMAN=0` | Dutchman (native CAD → SolidCraft conversion, Onshape bundle import) |
| `WITH_WEB_EDITORS=0` | all three web editors below |
| `WITH_PDFCRAFT=0` | PdfCraft |
| `WITH_CADCRAFT=0` | CadCraft |
| `WITH_SOLIDCRAFT_WEB=0` | the SolidCraft web editor |

```sh
WITH_DUTCHMAN=0 WITH_CADCRAFT=0 bash solidcraft-pdm/docker/build.sh
```

A tool left out starts **off** in Settings › System (the image records the
exclusion; the server applies it once per database), so it is never downloaded
or updated. A host admin can turn it on later — the server then downloads it
at runtime like any other tool. `docker buildx build --build-arg WITH_DUTCHMAN=0 …`
works the same without `build.sh`.

`docker/Dockerfile.dev` is the compose build. Runtime image needs `ca-certificates`, `curl`, and (for GPU) `mesa-vulkan-drivers` `libvulkan1`.

## After boot — Settings in the portal

These are **not** env vars; they live in the org (Admin → Settings), except where marked server-wide:

- **Mail server.** Choose a mode: SMTP (the default), Gmail API or JMAP. Set the From address and the fields of that mode. Required for **Invite user** and password links. See the mail modes below.
- **Onshape** — API access key + secret, default PDM project. Required for **Send to manufacturing**.
- **Preview renderer** — server-wide GPU policy for preview snapshots (default Auto); only a host admin changes it.
- **Part-number prefixes** — auto part numbers.

**Mail modes.** The mode decides how invites and password links are sent:
- SMTP sends through any SMTP server.
- Gmail API sends as the From address's Google Workspace user. A service account with domain-wide delegation of `gmail.send` signs the request. The key file stays on the server, at the path in `PDM_GMAIL_SERVICE_ACCOUNT_FILE`. The portal shows only the client email and client ID.
- JMAP sends through a JMAP server, such as Fastmail or Stalwart. Enter its session address and an API token. The portal never shows the token.

The Gmail API and JMAP modes use `https://` addresses only. A JMAP server's `apiUrl` must have the same scheme, host and port as the session address. Otherwise the message is refused before the token is sent.

Do not put SMTP or Onshape secrets in git.

### Onshape extension Action URL

```
https://<your-host>/static/onshape.html?documentId={$documentId}&workspaceId={$workspaceOrVersionId}&elementId={$elementId}&server=https://cad.onshape.com
```

Register an OAuth app in Onshape → Element right panel → that URL. OAuth client secret is stored in org settings after you paste it once.

## Health

```
GET /healthz     → ok
GET /version     → build tag
```
