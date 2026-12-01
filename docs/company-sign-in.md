# Company sign-in (OpenID Connect)

Staff can sign in with their company account. The server uses an OpenID Connect (OIDC) provider
for the sign-in. Authentik is one example. Any provider that supports the OIDC authorization code
flow with PKCE can work.

Company sign-in is off until `PDM_OIDC_ISSUER` is set. Password sign-in keeps working.

## Set up the server

1. Set `PDM_PUBLIC_URL` to the address that browsers use, for example `https://pdm.example.com`.
2. Set `PDM_OIDC_ISSUER` to the issuer URL of the provider. Keep the path and the trailing slash.
   Example: `https://auth.example.com/application/o/pdm/`.
3. Set `PDM_OIDC_CLIENT_ID` to the client ID that the provider gives.
4. Write the client secret to a file. Set `PDM_OIDC_CLIENT_SECRET_FILE` to the path of that file.
   Make the file readable only by the server user, as for the settings key file.
5. Set `PDM_OIDC_ORG` to the name of the organization that company sign-ins use.
6. Set `PDM_OIDC_BUTTON` if the button needs other text. The default is "Sign in with company account".
7. Restart the server.

The server does not start when a required setting is missing or not valid. The message names the
variable. It never prints the client secret.

The issuer must use `https://`. `PDM_OIDC_ALLOW_HTTP=1` allows an `http://` issuer. Use it on a
test stack only. It is accepted only when `PDM_PUBLIC_URL` is `127.0.0.1`, `::1` or `localhost`. The server logs a warning when it is on.

The server does not contact the provider at start. It finds the provider's settings at the first
sign-in, and it keeps them for one hour.

## Set up the provider

Create an OIDC client with these settings:

- Client type: confidential. The client secret is the value in `PDM_OIDC_CLIENT_SECRET_FILE`.
- Redirect URI: `<PDM_PUBLIC_URL>/auth/oidc/callback`. Enter it exactly. A different address fails the sign-in.
- Grant type: authorization code.
- Scopes: `openid`, `email` and `profile`.
- Email claim: the provider must send the email address and `email_verified` as `true` (see below).

Authentik is one example of such a provider.

### Grant types trap

Some providers allow no grant type on a new client. Authentik 2026.8.6 is one. With no grant type,
the sign-in fails with `invalid_request`. Select the authorization code grant.

### email_verified trap

The server links a first sign-in only when the provider sends `email_verified` as `true`. A value
of `false` or no value refuses the sign-in with `email_unverified`.

The default email mapping of Authentik 2026.8.6 sends `false`. Every first link fails with that
default. Give the provider an email mapping that sends `true`.

Send `true` only when staff cannot change their own email address at the provider. Otherwise a
staff member can claim another account's email address.

## Make accounts and link them

The server does not create accounts from company sign-ins. An admin creates each account first, in
the organization that `PDM_OIDC_ORG` names. The account needs the same email address that the
company account uses.

With company sign-in on, a new staff account has no password. The Add user form has no password
field, and the server refuses a password sent with a staff account. The invite sends a notice that
names the portal address and the sign-in button. The notice holds no link.

An admin moves an existing staff account to company sign-in in the portal. The Users list shows the
button "Use company sign-in" for each password account. Only staff accounts can use it. Outside
accounts always use a password.

## Accounts on the company sign-in have no password

An account on the company sign-in never uses a password. The move clears its password, in one
transaction with these steps:

1. It sets the account to company sign-in and clears the password hash.
2. It marks the account's unused password links as used.
3. It ends the account's web sessions. Agent and API tokens stay.
4. It clears the account's failed sign-ins, and any wait or hold.

The admin answer and the audit row give the number of web sessions that ended.

These routes refuse a company sign-in account with 409 and the reason `sso_account`:

- Change own password (`/me/password`).
- Set a password as an admin (`/users/{id}/password`).
- Make a password link, as an admin.
- Use a password link. A link made before the move is refused, and it is marked as used.

`pdm-cli set-password` refuses the same account. `pdm-cli set-sign-in --method password` moves
the account back. It prints a reminder to set a password when none is stored.

A company sign-in account signs in with a password only after `pdm-cli set-sign-in --method
password`, and then a password must be set.

Sign-in with a password is refused for a company sign-in account, as for a wrong password:

- `POST /auth/login` gives the same 401 answer as a wrong password. The answer gives no hint that
  the account exists or uses the company sign-in.
- The attempt counts in the sign-in throttle, as a wrong password does.
- The server runs the same password-hash work, so the time does not differ.

The sign-in page shows a line under the company sign-in button: "Staff: use the company sign-in.
Outside accounts: use your email and password." The line does not depend on the email that was
typed.

### Last admin with a password

An admin can sign in with a password when the account is active, uses a password sign-in, and has a
password set. An invited admin with no password does not count.

While company sign-in is on, these changes are refused with 409 when they would leave the
organization with no admin who can sign in with a password, or the server with no host admin who
can:

- Moving an admin to the company sign-in.
- Disabling an admin.
- Changing an admin to a non-admin role, or to an outside account.
- Revoking host admin.

The refusal says "Keep at least one admin with a password for emergencies." An admin cannot move
their own account. Each guarded change locks the organization, then the host-admin lock, then the
admin rows, in one transaction. So two changes at once cannot both pass the check. With company
sign-in off, these changes keep their earlier checks only.

### If the provider is down

A password admin signs in with the password while the company sign-in is down. Keep at least one
such admin, as the refusal above requires.

If no admin has a password, run this command on the server. Then set a password for an admin:

```
pdm-cli set-sign-in --org <name> --email <email> --method password
pdm-cli set-password --org <name> --email <email> --password <password>
```

The first company sign-in links the company account to the PDM account:

- The server matches the email address with one staff account in the organization. The match
  ignores upper and lower case.
- A link made for an admin, or for a host admin, waits. Another admin must confirm it in the Users
  list ("Confirm link"). An admin cannot confirm their own link.
- A link made for any other staff account is confirmed at once.
- A second match for the same email address refuses the sign-in with `link_conflict`.

Later sign-ins match the provider's account ID (the issuer and subject), not the email address.
The email address does not matter after the link.

An admin can remove a link in the Users list ("Remove link"). The next company sign-in makes a new
link by email.

Outside accounts never sign in through the company sign-in, and they never link.

To move a user back to a password, run this command on the server:

```
pdm-cli set-sign-in --org <name> --email <email> --method password
```

Only this command moves a user back to a password. The portal cannot do it. The web sessions that
the user already has stay open until they end by the normal limits.

## How the sign-in works

1. The user selects the sign-in button. The browser makes a random browser secret and keeps it in
   `sessionStorage`. The browser sends the SHA-256 hash of the secret to the server.
2. The server makes a sign-in flow with a state value, a nonce and a PKCE verifier. It stores the
   flow for 10 minutes. It returns the provider's sign-in address.
3. The user signs in at the provider. The provider redirects to the callback address.
4. The server exchanges the code for an ID token. It checks the token signature, the issuer, the
   audience, the expiry, the issue time and the nonce.
5. The server links the account (see above) or matches the linked account.
6. The server gives the browser a hand-off code. It works for 60 seconds and once.
7. The browser sends the hand-off code and its browser secret to the server. The server checks the
   secret and makes a web sign-in. The sign-in ends by the same idle and lifetime limits as a
   password sign-in.

The server writes the audit action `user.sign_in_sso` for each company sign-in.

## Refusal messages

The sign-in page shows a message for each refusal reason.

| Reason | Meaning |
|---|---|
| `no_account` | No PDM account has the company email address. |
| `not_staff` | The account is an outside account. Outside accounts use a password. |
| `inactive` | The account is turned off. |
| `password_account` | The account uses a password. |
| `link_pending` | An admin must confirm the link first. |
| `link_conflict` | The account is linked to another company account. |
| `no_email` | The provider sent no email address. |
| `email_unverified` | The provider did not send `email_verified` as `true`. |
| `provider_error` | The provider refused or could not be reached. |

## Limits

- The server allows 5000 sign-ins in progress in total, and 20 from one address. A start over a
  limit gets 429 until some sign-ins end or expire.
- Failed hand-off collects count against the client address. The count has its own key, so
  failed company sign-ins do not block password sign-ins from the same address.
- A company sign-in does not clear any failed-sign-in count.
- If the provider cannot be reached, a failed discovery or key fetch is remembered for 30 seconds.
  Sign-in starts in that time answer 503 at once, with no call to the provider. Concurrent fetches
  wait for one fetch.
- `PDM_PUBLIC_URL` is read and checked only when `PDM_OIDC_ISSUER` is set. With company sign-in off,
  the server starts as before.
- `PDM_OIDC_ALLOW_HTTP=1` is accepted only when `PDM_PUBLIC_URL` is `127.0.0.1`, `::1` or `localhost`.
  The server refuses to start otherwise.

## Reverse proxies

- Behind a reverse proxy, set `PDM_TRUST_PROXY=1`. Without it, every staff member behind the proxy
  shares the proxy's address. Then they share the cap on sign-ins in progress and the collect
  counter, and one user can block the others.
- The proxy must not log query strings on `/auth/oidc/callback`. The callback address carries the
  provider's code and state. The server logs the method and path only, but the proxy has its own log.

## Provider settings that affect safety

- Send `email_verified` as `true` only for an email address that the user cannot change at the
  provider. A provider that lets two accounts hold the same verified email can let one of them take
  over a PDM account that an admin made in advance. The same case can hold an admin's link as
  pending.
- An admin confirms a pending link in the Users list. Check the subject and the email shown there
  before you confirm. They must match the person who asks for the link.

## API tokens after a move

Moving an account to the company sign-in ends its web sessions. Its API tokens stay valid, because
they are separate from the interactive sign-in. Agent tokens are kept the same way.

This version has no portal route and no `pdm-cli` command that ends another user's API tokens. To
stop a token, remove it in the database. Do this before a move when the account's API tokens must
stop at the same time.

## Leaver sync (SCIM)

Leaver sync turns off a company sign-in user when the identity provider disables or deletes it.
The provider pushes its users and groups to `/scim/v2` with SCIM 2.0. The PDM ends the user's web
sign-ins and API tokens, and it voids the user's unused password links.

Leaver sync is on only when `PDM_SCIM_TOKEN_FILE`, `PDM_OIDC_ISSUER` and `PDM_OIDC_ORG` are all set.
Without the issuer or the organization, it stays off, and the start log names the missing setting.
A token file that is too short or cannot be read stops the start. The token must have at least 32
characters. The server never prints it.

### What it does

- A pushed user links to a PDM user in one of two ways. The first way uses the provider's identity
  for the user: the issuer and the external ID must match a confirmed company sign-in identity. The
  second way uses the email. It links only when exactly one staff company sign-in user has that
  email, that user is not linked to another pushed user, and that user has no confirmed identity
  under the configured issuer.
- A pushed user with `active: false` turns the linked user off. A delete does the same. The linked
  user gets `disabled_by` set to `scim`.
- A pushed user with `active: true` turns the linked user on again. It does so only when leaver
  sync turned that user off. An admin's turn-off always stays in force.
- When a link moves off a user, that user stays off. Only an admin can turn it on again. The audit
  log records `scim.user_unlinked`.
- A disable of a user with an admin role goes through. The provider is the source of truth for
  leavers. Leaver sync changes only company sign-in users, and those users cannot be the password
  break-glass admins, so the last-admin check does not apply to it.
- An admin who makes a company sign-in account, or moves an account to the company sign-in, can
  match an inactive provider user by email. The account is then linked and turned off at once,
  because the provider says that person is inactive. Reactivate the person in the provider first.
- Leaver sync never creates an account, renames one, sets a role, or sets a password. Groups never
  change a role.

### Authentik example

Authentik's SCIM provider works with this endpoint. Add a SCIM provider to the application that
signs in to the PDM. Set its URL to the PDM public address with `/scim/v2` at the end. Set its token
to the value in the file that `PDM_SCIM_TOKEN_FILE` names.

These are the request facts that matter for leaver sync:

- A disable is `PUT /Users/{id}` with the full user resource and `active: false`.
- Removing a user from a group sends a `PUT` on the group only. It sends nothing about the user, so
  it does not turn the user off.
- The first sync sends all users. It starts with `GET` requests to ServiceProviderConfig, Users and
  Groups. Then it sends one `POST /Users` for each user.
- In Authentik's default mode, the external ID is the user's OIDC subject. The link rule matches it
  against the confirmed identity under the configured issuer.

### Checks

- `GET /scim/status` (admin) lists the provider users with no PDM user, and the active company
  sign-in users with no provider user. The admin page shows the same lists in the "Leaver sync
  (SCIM)" card. The card is hidden when leaver sync is off.
- At the reverse proxy or the firewall, admit `/scim/v2` only from the provider's address.
- A request with a wrong or missing token gets 401. The failures count against the address
  `scim-ip:<address>`. This counter is separate from password sign-in, so a misconfigured provider
  cannot lock password sign-in for other users at that address.

## Related

- Settings: `docs/docker-server.md`, "Environment variables".
- Security notes: `docs/security.md`.
- Routes: `docs/api-specification.md`.
