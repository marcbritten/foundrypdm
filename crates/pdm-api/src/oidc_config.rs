//! Company sign-in settings (OpenID Connect) from the host environment.
//!
//! Every refusal names the variable at fault. No
//! refusal and no log line prints the client secret or the secret file's content.

use std::fmt;

use reqwest::Url;

use crate::public_url::parse_public_url;

/// The button text when `PDM_OIDC_BUTTON` is empty or unset.
pub const DEFAULT_BUTTON: &str = "Sign in with company account";

/// The path the provider redirects to, added to `PDM_PUBLIC_URL`.
pub const CALLBACK_PATH: &str = "/auth/oidc/callback";

/// Company sign-in settings. Only `from_env` or `parse` make one, and only when SSO is on.
#[derive(Clone)]
pub struct OidcConfig {
    /// The issuer exactly as given (trimmed). The `iss` check compares this string.
    pub issuer: String,
    pub client_id: String,
    /// The client secret, read from `PDM_OIDC_CLIENT_SECRET_FILE` and trimmed. Never print it.
    pub client_secret: String,
    /// The organization that sign-ins land in (`PDM_OIDC_ORG`).
    pub org_name: String,
    /// The button text (`PDM_OIDC_BUTTON`, or the default).
    pub button: String,
    /// True when `PDM_OIDC_ALLOW_HTTP=1` allows an `http://` issuer and endpoints.
    pub allow_http: bool,
    /// `PDM_PUBLIC_URL` without a trailing slash.
    pub public_url: String,
    /// `public_url` plus `/auth/oidc/callback`.
    pub redirect_uri: String,
}

impl fmt::Debug for OidcConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OidcConfig")
            .field("issuer", &self.issuer)
            .field("client_id", &self.client_id)
            .field("client_secret", &"<hidden>")
            .field("org_name", &self.org_name)
            .field("button", &self.button)
            .field("allow_http", &self.allow_http)
            .field("public_url", &self.public_url)
            .field("redirect_uri", &self.redirect_uri)
            .finish()
    }
}

/// Reads the settings from the process environment and the secret file.
///
/// Returns `Ok(None)` when `PDM_OIDC_ISSUER` is empty or unset (SSO is off). Returns `Err` with a
/// message that names the variable when a setting is missing or not valid. A server that gets
/// `Err` must refuse to start.
pub fn from_env() -> Result<Option<OidcConfig>, String> {
    let config = parse(
        |name| std::env::var(name).ok(),
        |path| std::fs::read_to_string(path),
    )?;
    if config.as_ref().is_some_and(|config| config.allow_http) {
        tracing::warn!(
            "PDM_OIDC_ALLOW_HTTP=1: company sign-in accepts an http:// issuer. Test stacks only."
        );
    }
    Ok(config)
}

/// Parses the settings from a lookup of variable values and a reader for the secret file.
///
/// `lookup` returns the value of a variable, or `None` when it is unset. `read_secret` reads a
/// file by path and returns its text. Both are passed in so that tests need no process
/// environment and no disk.
pub fn parse<L, R>(lookup: L, read_secret: R) -> Result<Option<OidcConfig>, String>
where
    L: Fn(&str) -> Option<String>,
    R: Fn(&str) -> std::io::Result<String>,
{
    let Some(issuer) = value(&lookup, "PDM_OIDC_ISSUER") else {
        return Ok(None);
    };
    let allow_http = match value(&lookup, "PDM_OIDC_ALLOW_HTTP").as_deref() {
        None => false,
        Some("1") => true,
        Some(_) => return Err("PDM_OIDC_ALLOW_HTTP must be 1, or empty to turn it off.".to_owned()),
    };
    check_issuer(&issuer, allow_http)?;

    let raw_public_url = value(&lookup, "PDM_PUBLIC_URL").ok_or_else(|| {
        "PDM_PUBLIC_URL is required when PDM_OIDC_ISSUER is set.".to_owned()
    })?;
    let public_url = parse_public_url(&raw_public_url)
        .map_err(|reason| format!("PDM_PUBLIC_URL is not valid: {reason}."))?;
    // An http:// issuer is a test-stack setting. It is accepted only when the browser's address is
    // on this machine too, so a production address can never run without https.
    if allow_http && !is_loopback_url(&public_url) {
        return Err(
            "PDM_OIDC_ALLOW_HTTP=1 is accepted only when PDM_PUBLIC_URL is 127.0.0.1, ::1 or localhost."
                .to_owned(),
        );
    }

    let client_id = value(&lookup, "PDM_OIDC_CLIENT_ID")
        .ok_or_else(|| "PDM_OIDC_CLIENT_ID is required when PDM_OIDC_ISSUER is set.".to_owned())?;

    let secret_path = value(&lookup, "PDM_OIDC_CLIENT_SECRET_FILE").ok_or_else(|| {
        "PDM_OIDC_CLIENT_SECRET_FILE is required when PDM_OIDC_ISSUER is set.".to_owned()
    })?;
    let client_secret = match read_secret(&secret_path) {
        Ok(text) => text.trim().to_owned(),
        Err(err) => {
            return Err(format!(
                "PDM_OIDC_CLIENT_SECRET_FILE cannot be read ({:?}).",
                err.kind()
            ));
        }
    };
    if client_secret.is_empty() {
        return Err("PDM_OIDC_CLIENT_SECRET_FILE holds no secret.".to_owned());
    }

    let org_name = value(&lookup, "PDM_OIDC_ORG")
        .ok_or_else(|| "PDM_OIDC_ORG is required when PDM_OIDC_ISSUER is set.".to_owned())?;

    let button = value(&lookup, "PDM_OIDC_BUTTON").unwrap_or_else(|| DEFAULT_BUTTON.to_owned());

    let redirect_uri = format!("{public_url}{CALLBACK_PATH}");
    Ok(Some(OidcConfig {
        issuer,
        client_id,
        client_secret,
        org_name,
        button,
        allow_http,
        public_url,
        redirect_uri,
    }))
}

/// True when the URL's host is this machine: `localhost`, `127.0.0.1` or `[::1]`. A URL that does
/// not parse is not loopback.
pub(crate) fn is_loopback_url(url: &str) -> bool {
    Url::parse(url)
        .ok()
        .and_then(|u| u.host_str().map(|h| matches!(h, "localhost" | "127.0.0.1" | "[::1]")))
        .unwrap_or(false)
}

/// The variable's value, trimmed. An empty or blank value counts as unset.
fn value<L: Fn(&str) -> Option<String>>(lookup: &L, name: &str) -> Option<String> {
    lookup(name)
        .map(|raw| raw.trim().to_owned())
        .filter(|text| !text.is_empty())
}

/// The issuer must be an absolute `https://` URL. `http://` is allowed only with `allow_http`.
/// The check reads the scheme and the host only. The stored issuer keeps its exact text.
fn check_issuer(issuer: &str, allow_http: bool) -> Result<(), String> {
    let url = Url::parse(issuer)
        .map_err(|_| "PDM_OIDC_ISSUER is not an absolute URL.".to_owned())?;
    if url.host_str().is_none() {
        return Err("PDM_OIDC_ISSUER has no host name.".to_owned());
    }
    match url.scheme() {
        "https" => Ok(()),
        "http" if allow_http => Ok(()),
        "http" => Err(
            "PDM_OIDC_ISSUER must start with https://. PDM_OIDC_ALLOW_HTTP=1 allows http:// on a test stack only."
                .to_owned(),
        ),
        _ => Err("PDM_OIDC_ISSUER must start with https://.".to_owned()),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::io;

    const SECRET: &str = "test-secret-value-7f3a";
    const SECRET_PATH: &str = "/run/secrets/oidc-client-secret";

    fn read_ok(_path: &str) -> io::Result<String> {
        Ok(format!("  {SECRET}\r\n"))
    }

    fn read_missing(_path: &str) -> io::Result<String> {
        Err(io::Error::from(io::ErrorKind::NotFound))
    }

    fn read_empty(_path: &str) -> io::Result<String> {
        Ok(" \r\n\t".to_owned())
    }

    /// The good settings as a map. A test changes one key, or removes it with `None`.
    fn base() -> HashMap<String, String> {
        [
            ("PDM_OIDC_ISSUER", "https://auth.example.com/application/o/pdm/"),
            ("PDM_PUBLIC_URL", "https://pdm.example.com"),
            ("PDM_OIDC_CLIENT_ID", "pdm-client"),
            ("PDM_OIDC_CLIENT_SECRET_FILE", SECRET_PATH),
            ("PDM_OIDC_ORG", "Acme Design"),
        ]
        .iter()
        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
        .collect()
    }

    fn with(changes: &[(&str, Option<&str>)]) -> HashMap<String, String> {
        let mut map = base();
        for (key, value) in changes {
            match value {
                Some(v) => {
                    map.insert((*key).to_owned(), (*v).to_owned());
                }
                None => {
                    map.remove(*key);
                }
            }
        }
        map
    }

    fn run(map: &HashMap<String, String>, read: fn(&str) -> io::Result<String>) -> Result<Option<OidcConfig>, String> {
        parse(|name| map.get(name).cloned(), read)
    }

    fn err_of(map: &HashMap<String, String>, read: fn(&str) -> io::Result<String>) -> String {
        run(map, read).unwrap_err()
    }

    #[test]
    fn unset_issuer_means_sso_off() {
        let map = with(&[("PDM_OIDC_ISSUER", None)]);
        assert!(run(&map, read_ok).unwrap().is_none());
    }

    #[test]
    fn blank_issuer_means_sso_off_even_with_other_settings_wrong() {
        let map = with(&[
            ("PDM_OIDC_ISSUER", Some("   ")),
            ("PDM_PUBLIC_URL", Some("not a url")),
            ("PDM_OIDC_CLIENT_ID", None),
        ]);
        assert!(run(&map, read_missing).unwrap().is_none());
    }

    #[test]
    fn good_settings_are_read() {
        let config = run(&base(), read_ok).unwrap().unwrap();
        assert_eq!(config.client_id, "pdm-client");
        assert_eq!(config.client_secret, SECRET);
        assert_eq!(config.org_name, "Acme Design");
        assert_eq!(config.button, DEFAULT_BUTTON);
        assert!(!config.allow_http);
        assert_eq!(config.public_url, "https://pdm.example.com");
    }

    #[test]
    fn issuer_is_kept_exactly_with_path_and_trailing_slash() {
        let config = run(&base(), read_ok).unwrap().unwrap();
        assert_eq!(
            config.issuer,
            "https://auth.example.com/application/o/pdm/"
        );
    }

    #[test]
    fn bare_host_issuer_gets_no_added_slash() {
        let map = with(&[("PDM_OIDC_ISSUER", Some("https://auth.example.com"))]);
        let config = run(&map, read_ok).unwrap().unwrap();
        assert_eq!(config.issuer, "https://auth.example.com");
    }

    #[test]
    fn redirect_uri_is_public_url_plus_callback() {
        let map = with(&[("PDM_PUBLIC_URL", Some("https://pdm.example.com/"))]);
        let config = run(&map, read_ok).unwrap().unwrap();
        assert_eq!(config.redirect_uri, "https://pdm.example.com/auth/oidc/callback");
    }

    #[test]
    fn redirect_uri_keeps_a_path_on_the_public_url() {
        let map = with(&[("PDM_PUBLIC_URL", Some("https://tools.example.com/pdm"))]);
        let config = run(&map, read_ok).unwrap().unwrap();
        assert_eq!(
            config.redirect_uri,
            "https://tools.example.com/pdm/auth/oidc/callback"
        );
    }

    #[test]
    fn http_issuer_is_refused_without_allow_http() {
        let map = with(&[("PDM_OIDC_ISSUER", Some("http://auth.example.com/o/pdm/"))]);
        let reason = err_of(&map, read_ok);
        assert!(reason.contains("PDM_OIDC_ISSUER"), "{reason}");
        assert!(reason.contains("https://"), "{reason}");
    }

    #[test]
    fn http_issuer_is_allowed_with_allow_http_one() {
        let map = with(&[
            ("PDM_OIDC_ISSUER", Some("http://host.docker.internal:18092/application/o/pdm/")),
            ("PDM_OIDC_ALLOW_HTTP", Some("1")),
            ("PDM_PUBLIC_URL", Some("http://localhost:18091")),
        ]);
        let config = run(&map, read_ok).unwrap().unwrap();
        assert!(config.allow_http);
        assert_eq!(
            config.issuer,
            "http://host.docker.internal:18092/application/o/pdm/"
        );
    }

    #[test]
    fn allow_http_needs_a_loopback_public_url() {
        // A production address (https, not on this machine) refuses the http issuer setting.
        let map = with(&[
            ("PDM_OIDC_ISSUER", Some("http://auth.example.com/application/o/pdm/")),
            ("PDM_OIDC_ALLOW_HTTP", Some("1")),
        ]);
        let message = run(&map, read_ok).unwrap_err();
        assert!(message.contains("PDM_OIDC_ALLOW_HTTP"), "{message}");
        assert!(message.contains("PDM_PUBLIC_URL"), "{message}");
        for loopback in ["http://127.0.0.1:18091", "http://[::1]:18091", "http://localhost"] {
            let map = with(&[
                ("PDM_OIDC_ISSUER", Some("http://auth.example.com/application/o/pdm/")),
                ("PDM_OIDC_ALLOW_HTTP", Some("1")),
                ("PDM_PUBLIC_URL", Some(loopback)),
            ]);
            assert!(run(&map, read_ok).is_ok(), "{loopback}");
        }
        // Without the setting, an https public address is the normal case.
        assert!(run(&base(), read_ok).is_ok());
    }

    #[test]
    fn loopback_check_names_only_the_three_local_hosts() {
        assert!(is_loopback_url("http://localhost:8080"));
        assert!(is_loopback_url("https://127.0.0.1"));
        assert!(is_loopback_url("http://[::1]:18091/path"));
        assert!(!is_loopback_url("https://pdm.example.com"));
        assert!(!is_loopback_url("http://localhost.example.com"));
        assert!(!is_loopback_url("http://127.0.0.2"));
    }

    #[test]
    fn allow_http_other_values_are_refused() {
        let map = with(&[("PDM_OIDC_ALLOW_HTTP", Some("yes"))]);
        let reason = err_of(&map, read_ok);
        assert!(reason.contains("PDM_OIDC_ALLOW_HTTP"), "{reason}");
    }

    #[test]
    fn allow_http_blank_is_off() {
        let map = with(&[("PDM_OIDC_ALLOW_HTTP", Some(""))]);
        assert!(!run(&map, read_ok).unwrap().unwrap().allow_http);
    }

    #[test]
    fn issuer_with_other_scheme_is_refused() {
        let map = with(&[("PDM_OIDC_ISSUER", Some("ftp://auth.example.com/"))]);
        let reason = err_of(&map, read_ok);
        assert!(reason.contains("PDM_OIDC_ISSUER"), "{reason}");
    }

    #[test]
    fn issuer_that_is_not_a_url_is_refused() {
        let map = with(&[("PDM_OIDC_ISSUER", Some("auth.example.com/o/pdm/"))]);
        let reason = err_of(&map, read_ok);
        assert!(reason.contains("PDM_OIDC_ISSUER"), "{reason}");
        assert!(reason.contains("absolute"), "{reason}");
    }

    #[test]
    fn missing_public_url_is_refused_by_name() {
        let map = with(&[("PDM_PUBLIC_URL", None)]);
        let reason = err_of(&map, read_ok);
        assert!(reason.contains("PDM_PUBLIC_URL"), "{reason}");
    }

    #[test]
    fn invalid_public_url_is_refused_by_name() {
        let map = with(&[("PDM_PUBLIC_URL", Some("http://pdm.example.com"))]);
        let reason = err_of(&map, read_ok);
        assert!(reason.contains("PDM_PUBLIC_URL"), "{reason}");
    }

    #[test]
    fn missing_client_id_is_refused_by_name() {
        let map = with(&[("PDM_OIDC_CLIENT_ID", None)]);
        assert!(err_of(&map, read_ok).contains("PDM_OIDC_CLIENT_ID"));
    }

    #[test]
    fn blank_client_id_is_refused_by_name() {
        let map = with(&[("PDM_OIDC_CLIENT_ID", Some("  "))]);
        assert!(err_of(&map, read_ok).contains("PDM_OIDC_CLIENT_ID"));
    }

    #[test]
    fn missing_secret_file_variable_is_refused_by_name() {
        let map = with(&[("PDM_OIDC_CLIENT_SECRET_FILE", None)]);
        assert!(err_of(&map, read_ok).contains("PDM_OIDC_CLIENT_SECRET_FILE"));
    }

    #[test]
    fn unreadable_secret_file_is_refused_by_name_without_the_path() {
        let reason = err_of(&base(), read_missing);
        assert!(reason.contains("PDM_OIDC_CLIENT_SECRET_FILE"), "{reason}");
        assert!(!reason.contains(SECRET_PATH), "{reason}");
    }

    #[test]
    fn empty_secret_file_is_refused_by_name_without_content() {
        let reason = err_of(&base(), read_empty);
        assert!(reason.contains("PDM_OIDC_CLIENT_SECRET_FILE"), "{reason}");
    }

    #[test]
    fn secret_is_trimmed() {
        let config = run(&base(), read_ok).unwrap().unwrap();
        assert_eq!(config.client_secret, SECRET);
    }

    #[test]
    fn missing_org_is_refused_by_name() {
        let map = with(&[("PDM_OIDC_ORG", Some(" "))]);
        assert!(err_of(&map, read_ok).contains("PDM_OIDC_ORG"));
    }

    #[test]
    fn blank_button_takes_the_default() {
        let map = with(&[("PDM_OIDC_BUTTON", Some("   "))]);
        assert_eq!(run(&map, read_ok).unwrap().unwrap().button, DEFAULT_BUTTON);
    }

    #[test]
    fn button_text_is_kept() {
        let map = with(&[("PDM_OIDC_BUTTON", Some("Sign in with Authentik"))]);
        assert_eq!(
            run(&map, read_ok).unwrap().unwrap().button,
            "Sign in with Authentik"
        );
    }

    #[test]
    fn refusals_never_print_the_secret() {
        let map = with(&[("PDM_OIDC_ORG", None)]);
        let reason = err_of(&map, read_ok);
        assert!(!reason.contains(SECRET), "{reason}");
        let map = with(&[("PDM_OIDC_ISSUER", Some("ftp://x/"))]);
        assert!(!err_of(&map, read_ok).contains(SECRET));
    }

    #[test]
    fn debug_output_hides_the_secret() {
        let config = run(&base(), read_ok).unwrap().unwrap();
        let shown = format!("{config:?}");
        assert!(!shown.contains(SECRET), "{shown}");
        assert!(shown.contains("<hidden>"), "{shown}");
    }
}
