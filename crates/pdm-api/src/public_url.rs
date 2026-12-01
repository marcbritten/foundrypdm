//! The public address of the host, from `PDM_PUBLIC_URL`. The company sign-in builds its redirect
//! address from it. The server checks it at start.

use reqwest::Url;

/// What the server does with `PDM_PUBLIC_URL` at start.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PublicUrlDecision {
    /// Unset or blank: no address.
    Unset,
    /// A valid address, without a trailing `/`.
    Use(String),
    /// Not valid, and company sign-in is on: the start stops. The reason never holds the value.
    Refuse(String),
    /// Not valid, and company sign-in is off: the server starts without an address and warns. The
    /// reason never holds the value.
    Ignore(String),
}

/// Decides what to do with the raw `PDM_PUBLIC_URL`. Company sign-in and mailbox sign-in both need
/// the address, but only company sign-in refuses a bad value at start.
pub fn decide_public_url(raw: Option<&str>, company_sign_in_on: bool) -> PublicUrlDecision {
    match raw {
        None => PublicUrlDecision::Unset,
        Some(value) if value.trim().is_empty() => PublicUrlDecision::Unset,
        Some(value) => match parse_public_url(value) {
            Ok(url) => PublicUrlDecision::Use(url),
            Err(reason) if company_sign_in_on => PublicUrlDecision::Refuse(reason),
            Err(reason) => PublicUrlDecision::Ignore(reason),
        },
    }
}

/// Checks a `PDM_PUBLIC_URL` value. Returns the address without one trailing `/`.
///
/// A valid value is an absolute `https://` URL. `http://` is allowed only for `localhost`,
/// `127.0.0.1` and `[::1]`. The value holds no user name, query or fragment. On error, the
/// reason says what is wrong, and the caller adds the value to its message.
pub fn parse_public_url(value: &str) -> Result<String, String> {
    let value = value.trim();
    if value.is_empty() {
        return Err("the value is empty".to_owned());
    }
    let url = Url::parse(value).map_err(|_| "it is not an absolute URL".to_owned())?;
    let host = url
        .host_str()
        .ok_or_else(|| "it has no host name".to_owned())?;
    match url.scheme() {
        "https" => {}
        "http" => {
            if !matches!(host, "localhost" | "127.0.0.1" | "[::1]") {
                return Err("http is allowed only for localhost, 127.0.0.1 or [::1]".to_owned());
            }
        }
        _ => return Err("it must start with https://".to_owned()),
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err("it must not hold a user name or password".to_owned());
    }
    if url.query().is_some() {
        return Err("it must not hold a query".to_owned());
    }
    if url.fragment().is_some() {
        return Err("it must not hold a fragment".to_owned());
    }
    let text = url.as_str();
    Ok(text.strip_suffix('/').unwrap_or(text).to_owned())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;

    #[test]
    fn an_unset_or_blank_public_url_is_unset_either_way() {
        for sso in [false, true] {
            assert_eq!(decide_public_url(None, sso), PublicUrlDecision::Unset);
            assert_eq!(decide_public_url(Some("  "), sso), PublicUrlDecision::Unset);
        }
    }

    #[test]
    fn a_good_public_url_is_used_with_or_without_company_sign_in() {
        for sso in [false, true] {
            assert_eq!(
                decide_public_url(Some("https://pdm.example.com/"), sso),
                PublicUrlDecision::Use("https://pdm.example.com".into())
            );
        }
    }

    #[test]
    fn a_bad_public_url_stops_the_start_only_with_company_sign_in() {
        assert!(matches!(decide_public_url(Some("ftp://pdm.example.com"), true), PublicUrlDecision::Refuse(_)));
        assert!(matches!(decide_public_url(Some("ftp://pdm.example.com"), false), PublicUrlDecision::Ignore(_)));
    }

    #[test]
    fn an_ignored_reason_never_holds_the_value() {
        let secret = "https://user:hunter2@pdm.example.com/?token=abc";
        match decide_public_url(Some(secret), false) {
            PublicUrlDecision::Ignore(reason) => {
                assert!(!reason.contains("hunter2") && !reason.contains("token=abc"), "{reason}");
            }
            other => panic!("expected Ignore, got {other:?}"),
        }
    }

    #[test]
    fn public_url_accepts_https() {
        assert_eq!(
            parse_public_url("https://pdm.example.com").unwrap(),
            "https://pdm.example.com"
        );
    }

    #[test]
    fn public_url_accepts_loopback_http() {
        assert_eq!(
            parse_public_url("http://localhost:8080").unwrap(),
            "http://localhost:8080"
        );
        assert_eq!(
            parse_public_url("http://127.0.0.1:18090").unwrap(),
            "http://127.0.0.1:18090"
        );
        assert_eq!(
            parse_public_url("http://[::1]:8080").unwrap(),
            "http://[::1]:8080"
        );
    }

    #[test]
    fn public_url_removes_one_trailing_slash() {
        assert_eq!(
            parse_public_url("https://pdm.example.com/").unwrap(),
            "https://pdm.example.com"
        );
        assert_eq!(
            parse_public_url("https://pdm.example.com/pdm/").unwrap(),
            "https://pdm.example.com/pdm"
        );
    }

    #[test]
    fn public_url_trims_white_space() {
        assert_eq!(
            parse_public_url("  https://pdm.example.com/  ").unwrap(),
            "https://pdm.example.com"
        );
    }

    #[test]
    fn public_url_refuses_http_on_public_host() {
        let reason = parse_public_url("http://pdm.example.com").unwrap_err();
        assert!(reason.contains("localhost"), "{reason}");
    }

    #[test]
    fn public_url_refuses_query() {
        let reason = parse_public_url("https://pdm.example.com/?tenant=1").unwrap_err();
        assert!(reason.contains("query"), "{reason}");
    }

    #[test]
    fn public_url_refuses_fragment() {
        let reason = parse_public_url("https://pdm.example.com/#top").unwrap_err();
        assert!(reason.contains("fragment"), "{reason}");
    }

    #[test]
    fn public_url_refuses_relative() {
        assert!(parse_public_url("/pdm").unwrap_err().contains("absolute"));
        assert!(parse_public_url("pdm.example.com").unwrap_err().contains("absolute"));
    }

    #[test]
    fn public_url_refuses_user_info() {
        let reason = parse_public_url("https://user:secret@pdm.example.com").unwrap_err();
        assert!(reason.contains("user name"), "{reason}");
    }

    #[test]
    fn public_url_refuses_other_schemes_and_empty_values() {
        assert!(parse_public_url("ftp://pdm.example.com").unwrap_err().contains("https://"));
        assert!(parse_public_url("").unwrap_err().contains("empty"));
        assert!(parse_public_url("   ").unwrap_err().contains("empty"));
    }
}
