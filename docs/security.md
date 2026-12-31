# Security

## Authentication
- **Bearer API tokens** (Phase 1). `POST /auth/login` exchanges `username` + `password` for a token;
  tokens are stored SHA-256-hashed in `api_tokens`. On a 401 the portal asks the person to sign in again.
- **Web sign-ins expire; API tokens do not.** A token from `POST /auth/login` is a web sign-in
  (`api_tokens.kind = 'web'`): it ends after `PDM_SESSION_IDLE_MINUTES` without a request (default
  120) or `PDM_SESSION_LIFETIME_MINUTES` after sign-in (default 720). The first request with an
  ended sign-in gets 401 `session_expired` and deletes it, so it stays refused even if the limits
  are raised later; one never presented again stays in the table and follows whatever limits are
  set. `POST /auth/logout` deletes it at once. Tokens an
  administrator or `pdm-cli create-token` issues (`kind = 'api'`) are for CAD connectors, agents
  and scripts and never expire on their own.
- **One-time password links.** An invitation or a new-password link works once and until it
  expires. Setting a password, by a link or otherwise, voids the user's unused links. An invitation lasts 72 hours by default (`PDM_INVITE_LINK_HOURS`), and a new-password
  link lasts 60 minutes by default (`PDM_RESET_LINK_MINUTES`). Only its SHA-256 is stored. Using
  it ends the user's web sign-ins.
- **Passwords:** Argon2id (`m=19MiB, t=2, p=1`). Optional (users can be token-only, e.g. via
  `service_accounts` / `pdm-cli create-token`).
- **OIDC** is a later hardening item (provider TBD; keep Argon2id as fallback).

## Authorization
- **RBAC** via `users.role` in Phase 1. Roles rank `viewer` < `operator` < `editor` < `admin`;
  each can also do everything the roles before it can:

  | Role | Adds |
  |---|---|
  | `viewer` | Reads the organization's projects, items, files and records; comments; opens versions through design links; frees a lock they hold; decides an approval request that names them. |
  | `operator` | Records what happens on the shop floor: production job status (`POST /production-jobs/{id}/status`), print job status (`POST /print-jobs/{id}/status`) and inspections (`POST /inspections`). |
  | `editor` | Changes the vault (projects, items, check-out and check-in, uploads, properties, release, lifecycle, archive, delete; Onshape imports, CAD conversions, previews), tools, machines, post-processors and manufacturing records (setups, CAM projects, NC programs and their release, production and print jobs, sheet metal, nests); raises approval requests and decides any of them. |
  | `admin` | Manages users, API tokens and the organization's settings. |

  Set a role with `pdm-cli create-user --role <role>` or in **Administration → Users**. The full
  `roles`/`permissions`/`groups`/`memberships` model is in the schema for the later phase.
- **Org isolation** is enforced in **every** query (`org_id` in the WHERE clause), not by convention —
  a user of one org cannot read another org's items/blobs/versions.
- Service accounts (`service_accounts`) for headless/non-user credentials.
- **Host admins.** Some things are shared by every organization on a server: the CAD CLI and
  SolidCraft web editor builds on the host, the Dutchman release channel (one binary converts for
  everyone) and the GPU policy of the shared preview renderer. Only a host admin
  (`users.is_host_admin`, an active admin) changes them; org admins see them read-only and get
  `403` from the API. Org admins keep everything scoped to their own organization.
  - The first admin made on a server with no host admin becomes one — whether by the browser
    first-run setup or by `pdm-cli create-user --role admin`. On upgrade (migration 0029), the
    earliest-created active admin of the
    organization created first does (any organization's, if that one has none), and the channel
    and GPU policy start from that organization. After upgrading, check with
    `pdm-cli host-admin list` and grant or revoke as needed.
  - Host admins grant and revoke it for admins of any organization (`PUT /users/{id}/host-admin`,
    or the Users table in Administration). The last host admin cannot be revoked, and a host admin
    cannot be disabled or demoted until it is revoked. Grants and revocations are audited.
  - From the grant on, only a host admin can reset a host admin's password, give them an API token
    or edit their account. Passwords and API tokens set before the grant are left as they are: if
    another admin ever set that account's password or issued it a token, change the password and
    replace the tokens (after an upgrade too).
  - Recovery when no host admin can sign in: `pdm-cli host-admin grant --email … [--org …]`;
    `pdm-cli host-admin list` shows who holds it.
  - What describes the whole server is shown to host admins only: on the System page and
    `GET /system-info`, the infrastructure (PostgreSQL, object storage), uptime, server-wide
    organization and user counts, binary and build paths on the host, and the GPU survey
    (which runs the CAD CLI on the host). Everyone else sees the PDM build, the CAD CLI
    version, the GPU policy and their own organization's counts.

- **Outside accounts.** An outside account has `users.kind = 'outside'` and always the viewer role.
  The database enforces the role (`users_outside_are_viewers`). The API gate
  (`crates/pdm-api/src/outside.rs`) runs before the role check and before every handler. It
  refuses every route that is not in its allowlist with `403`. For the listed routes, it checks
  that the account is a member of the project that holds the id in the path. A project, item or
  version that the account may not see answers `404`, the same as a missing id. Each file download
  is recorded in the audit log as `outside.download`. The record is written before the file is
  sent. Staff accounts are not affected by the gate. The kind is read from the database on every
  request, so a change applies at once.

Outside systems, such as a CRM or an ERP, authenticate with a service account (below) or with an API token of a user account made for them. The token takes the place of a password. To create projects and set external IDs, that user needs the editor role. The editor role also allows other edits, so an integration that only reads releases is better off with a service account. Disabling the user stops its tokens. API tokens do not expire on their own; a service-account token can be given an expiry.

**Service accounts** are accounts for outside systems, not people. An org admin creates one (`POST /service-accounts`) and issues it tokens (`POST /service-accounts/{id}/tokens`). A service token has no user behind it and carries only the integration scopes (`releases.read`, `files.read`, `erp.write`): it reads the release feed (`GET /releases`), downloads the released files, and writes the fields that an ERP owns (`erp.*` item properties, the external IDs of items and the sync status of releases). It cannot check out, check in, release or write anything else. A token issued before `erp.write` existed keeps its two read scopes. The scope gate (`crates/pdm-api/src/scopes.rs`) runs after routing and before every handler: a token whose scopes are not `full` reaches only the routes listed in `SCOPED_ROUTES`, and every other route answers `403`, so a route added later is closed to scoped tokens until it is listed. A released-file download answers `404` unless the version is one a release of the organization released. The token value is shown once, at creation; the server stores only its SHA-256 hash. User tokens carry the `full` scope and their behaviour is unchanged.

**Release messages.** Only an org admin manages release message endpoints. The signing secret is shown once. With a settings key ready, the server stores the secret sealed with AES-256-GCM, and it reads the key from the file that `PDM_SETTINGS_KEY_FILE` names. With no key, the server stores the secret in plain text, as it stores the SMTP password. When `PDM_SETTINGS_KEY_REQUIRED` is on, the server refuses a new endpoint instead. The portal shows whether a secret is sealed. A secret made before the key was set stays plain until an admin makes a new secret. The server refuses an `http:` URL unless `PDM_RELEASE_MESSAGES_ALLOW_HTTP` is on, and it refuses a URL that holds a user name or a password. It follows no redirect. An admin can name any host, also one on the local network, because an ERP often runs there. The server logs no secret and no signature, and it stores no answer body. Audit rows keep the URL without its query and fragment, because a query can hold a credential. Messages carry released data only: the feed entries.

## Data & storage
- **Content-addressed, immutable blobs** (SHA-256). Integrity is verified on check-in
  (`verify_by_sha`) and exposed on download (`Content-Digest`).
- Object-store keys are **org-namespaced** (`blobs/{org}/{sha256}`) so a bucket can hold many tenants.
- **Credential exposure:** MinIO/S3 credentials stay server-side (`PDM_S3_*`); the browser/portal never
  sees them — files move through PDM's blob endpoints, not direct S3 (the roadmap item "do not expose
  object-storage credentials to the browser" is met by the current design).

- **Company sign-in checks the provider's token.** The server accepts only RS256 and ES256 ID tokens from the configured issuer, and it checks the audience, expiry, issue time and nonce. The callback address carries the provider's code and state, so the request log records the method and path only. A company sign-in never links an outside account, and a linked account must belong to the organization that `PDM_OIDC_ORG` names. See `docs/company-sign-in.md`.
- **A mailbox sign-in stores a long-lived grant.** The refresh token of a connected mailbox lets the server send mail as the company. The server seals it with the settings key, and it refuses a connect when the key is not ready. A connection is bound to its settings, so a changed address gets no token. A failed callback or collect counts only against its own address throttle. Disconnecting the mailbox asks the provider to revoke the grant, and says whether that worked. See `docs/mail-accounts.md`.
- **Leaver sync has its own token.** The identity provider calls `/scim/v2` with a bearer token from `PDM_SCIM_TOKEN_FILE`. A wrong token counts only against its own address throttle, so it cannot lock password sign-in. A disabled user loses its web sign-ins, API tokens and unused password links at once. Leaver sync never creates an account, sets a role or sets a password. See `docs/company-sign-in.md`.
- **Mail secrets can be sealed.** With a settings key set, the SMTP password and the JMAP token are stored with AES-256-GCM. The key is read from a file outside the database (`PDM_SETTINGS_KEY_FILE`), and it stays out of database backups. Without a key, they are stored in plain text, and the portal warns about it. Secrets stored before the key was set remain in old backups, so change them at the provider. See `docs/docker-server.md`, "Settings key".

## Transport
- CAD client (desktop) uses **ureq with platform TLS + certificate validation** (https only for
  https:// URLs; http:// allowed for trusted LAN servers). The PDM worker/CLI honor the same.
- **Do not disable TLS validation.**

## Threats / open items
- API token expiry/rotation policy (API tokens are long-lived until deleted; web sign-ins expire,
  see above).
- Upload size limit (`PDM_MAX_UPLOAD_BYTES`, default 256 MiB).
- Rate limiting and request logging for production.
- WebSocket event channel must carry only what the token allows (org-scoped events).
- Secrets at rest: tokens hashed; passwords Argon2id; S3 creds env-injected.
- Audit trail is **append-only** (no update/delete) for forensics.

## Check-list for the roadmap
- [ ] OIDC (or SAML) provider + keep Argon2id fallback.
- [ ] Wire the full RBAC model (roles/permissions/groups/memberships) into route guards.
- [ ] Token TTL + refresh + revocation.
- [ ] Production TLS termination guidance (reverse proxy / Let's Encrypt).
- [ ] Signed downloads (Content-Digest is there; add optional signature for supply-chain trust).
