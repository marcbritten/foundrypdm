# Mail through a signed-in account

A mailbox can send through an account that an admin signs in to once, with a browser sign-in. This
replaces a password or a token that an admin pastes into the form. Two modes use it:

- **Google account (signed in)** (`gmail_signed_in`). Mail goes through the Gmail API as the From
  address's Google account.
- **JMAP with OpenID Connect** (`jmap` with the sign-in method OpenID Connect). Mail goes through a
  JMAP server that accepts the access tokens of an OpenID Connect provider.

The other modes (SMTP, the Gmail API with a service account, and JMAP with a token) do not change.

## Before you start

- **Set the settings key.** Set `PDM_SETTINGS_KEY_FILE` and check that the key is ready. A connect is
  refused with `settings_key_not_set` or `settings_key_broken` when the key is not ready. The OAuth
  client secret needs the same key, so a new client secret is refused without it.
- **Why the key is required.** The server keeps a refresh token. A refresh token is a long-lived grant
  to send mail as the company. The server seals the refresh token with the settings key, so a copy of
  the database alone does not give anyone the grant.
- **Set the public address.** Set `PDM_PUBLIC_URL` to the address that browsers use. Company sign-in
  and mailbox sign-in both need it, and mailbox sign-in works without company sign-in. The callback
  address is that address plus `/auth/oauth/mail/callback`. The mail card shows this address. Enter
  it at the provider exactly as shown. A bad value stops the start only when company sign-in is on.
  Otherwise the server warns and ignores it, and a connect is refused with `mail_public_url_missing`.

## Google setup

1. In Google Cloud, create a project for the mail sender.
2. Create an OAuth client of type Web application. Add the callback address as an authorized
   redirect URI.
3. Set the OAuth consent screen to Internal, for a Google Workspace domain.
4. Enable the Gmail API in the project.
5. In Settings, Mail, choose **Google account (signed in)**. Enter the From address, the client ID and
   the client secret. Save the form.
6. Choose **Connect mailbox**. Sign in with the Google account that matches the From address, and
   accept the consent. The Google account must be the From address. A different account is refused
   with `mail_account_mismatch`.

The server asks Google for `openid`, `email` and `https://www.googleapis.com/auth/gmail.send`, with
offline access. The server refuses a Google account whose email is not verified.

## JMAP with OpenID Connect setup

1. At the provider, create a client. Add the callback address as a redirect URI.
2. Give the client the scopes that the JMAP server needs. The default is `openid email offline_access`.
   To verify: the scopes that a given JMAP server needs. No test in this project confirms the scopes
   for any particular JMAP server.
3. In Settings, Mail, choose **JMAP**, then the sign-in method **OpenID Connect**. Enter the session
   address (`https://` only), the issuer, the client ID, the client secret (optional for a public
   client) and the scopes. Save the form.
4. Choose **Connect mailbox** and sign in. The From address must be an identity of the JMAP account.
   If the account has no identity for the From address, the connect is refused with
   `mail_identity_missing`.

## Reconnect needed

Only one answer from the provider marks a connection for reconnect: an HTTP status 400 or 401 whose
OAuth error is `invalid_grant`. The grant is gone. The status becomes **Reconnect needed**, and every
send then fails with `mail_reconnect_needed` until an admin connects the mailbox again.

Other provider refusals keep the status. Another OAuth error (for example `invalid_client` or
`unauthorized_client`), a 403, or an answer that does not parse gives `mail_provider_refused`. The
message asks the admin to check the OAuth client settings. Fix the client settings and send again.

A network failure, a timeout, or an answer with another status gives `mail_provider_unreachable`. The
status does not change, and the next send tries again.

Some providers give a new refresh token on each refresh and end the old one. If such a provider answers
after the server stopped waiting, the new token is lost and the old one no longer works. The next send
then gets `invalid_grant`, and an admin must connect the mailbox again.

A sealed token that does not open with the current settings key gives `settings_secret_unreadable`.
The status does not change either. Restoring the key that sealed the token heals the connection, so
no reconnect is needed.

## Disconnect and revoke

Disconnect removes the stored connection. Before it removes the row, the server asks the provider to
revoke the refresh token (RFC 7009). The provider's discovery document must list a revocation
address, and the request uses the client settings. The attempt has the usual 10 second timeout, and a
failed attempt does not stop the disconnect.

The answer says whether the revoke worked (`revoked`: true or false, or null when no connection was
stored). When it did not, the portal asks the admin to revoke the access in the provider's account
settings. The provider's account page lists the apps that can send as the mailbox.

Changing the mode away from a signed-in mode removes the stored connection in the same save. That
path does not call the provider, so revoke the access in the provider's account settings too.

## Settings changes

A connection stays bound to the settings it was made with. The binding is the mode, the issuer, the
client ID and, for JMAP, the session address. For Google, the binding also includes the From address.
If a setting changes, sends fail with `mail_settings_changed`. No token is sent to a changed address.
An admin connects the mailbox again to fix this.

## Test switches (tests only)

These variables exist for test stacks. Do not set them on a server that sends real mail.

- `PDM_MAIL_OAUTH_TEST=1` allows `http://` for the mail OAuth addresses. The server logs a warning at
  start. The server refuses to start with this switch unless `PDM_PUBLIC_URL` is a valid address on
  `127.0.0.1`, `::1` or `localhost`.
- `PDM_GOOGLE_ISSUER_OVERRIDE` replaces the Google issuer address. It works only with
  `PDM_MAIL_OAUTH_TEST=1`.
- `PDM_GMAIL_API_BASE` replaces the Gmail API address. It works only with `PDM_MAIL_OAUTH_TEST=1`.

Without `PDM_MAIL_OAUTH_TEST=1`, the two overrides are ignored. The server logs that at start when
either override is set.

## What is not proven

No automated test in this project proves that a real Google account or a real JMAP server works. The
unit tests and the portal tests use fake endpoints inside the test code. They do not contact a real
provider, and no test here runs a live fake Google or a live fake JMAP server. Before you rely on a
mailbox, connect it and send a test message to a real address.
