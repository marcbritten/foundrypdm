//! Pure functions for release messages: kinds, signing, the retry rule, the URL check and the body.
//! No I/O happens here.

use std::fmt;
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use hmac::{Hmac, Mac};
use serde_json::{Value, json};
use sha2::Sha256;

/// The message kinds an endpoint can select, in the order used everywhere.
pub const MESSAGE_KINDS: [&str; 7] = [
    "release.published",
    "release.superseded",
    "release.drawings",
    "item.obsoleted",
    "item.checked_in",
    "checkout.handoff_requested",
    "approval.requested",
];

/// The chat presets an endpoint can pick, besides the signed JSON envelope (""). A preset sends
/// the chat service's own incoming-webhook message instead: Slack and Teams take `text`, Discord
/// takes `content`. The signature covers those bytes.
pub const PRESETS: [&str; 4] = ["", "slack", "discord", "teams"];

/// The type of the test message. An endpoint cannot select it.
pub const TEST_MESSAGE_TYPE: &str = "endpoint.test";

/// The longest URL the endpoint accepts, in characters.
const MAX_URL_CHARS: usize = 2048;

/// The longest error text kept in `last_error`, in characters.
const MAX_ERROR_CHARS: usize = 300;

/// The longest wait between two tries, in seconds.
const MAX_BACKOFF_SECS: u64 = 3600;

/// The message kind an outbox row gives, or None when the worker sends nothing for it.
pub fn message_kind(outbox_kind: &str, payload: &Value) -> Option<&'static str> {
    match outbox_kind {
        "item.released" => Some("release.published"),
        "release.superseded" => Some("release.superseded"),
        "release.drawings" => Some("release.drawings"),
        "item.lifecycle_transitioned"
            if payload.get("to").and_then(Value::as_str) == Some("obsolete") =>
        {
            Some("item.obsoleted")
        }
        "item.checked_in" => Some("item.checked_in"),
        "checkout.handoff_requested" => Some("checkout.handoff_requested"),
        "approval.requested" => Some("approval.requested"),
        _ => None,
    }
}

/// The preset of an endpoint, from what the API received: `None`, an empty string or `"none"` give
/// `""` (the signed JSON envelope). An unknown preset is an error naming the accepted ones.
pub fn check_preset(raw: Option<&str>) -> Result<String, String> {
    let trimmed = raw.unwrap_or("").trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("none") {
        return Ok(String::new());
    }
    let lowered = trimmed.to_ascii_lowercase();
    match PRESETS.contains(&lowered.as_str()) {
        true => Ok(lowered),
        false => Err(format!(
            "the preset must be empty, slack, discord or teams, not {trimmed:?}"
        )),
    }
}

/// The secret does not open to a signing key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SignError;

impl fmt::Display for SignError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("the endpoint secret is not valid")
    }
}

impl std::error::Error for SignError {}

/// Standard Webhooks signature: "v1," + base64(HMAC-SHA256(key, "<msg_id>.<timestamp>.<body>")).
/// The key is the standard base64 decoding of the secret after "whsec_". A secret without the
/// "whsec_" prefix is refused. An empty key is refused.
pub fn sign(secret: &str, msg_id: &str, timestamp: i64, body: &str) -> Result<String, SignError> {
    let encoded = secret.strip_prefix("whsec_").ok_or(SignError)?;
    let key = STANDARD.decode(encoded).map_err(|_| SignError)?;
    if key.is_empty() {
        return Err(SignError);
    }
    let mut mac = Hmac::<Sha256>::new_from_slice(&key).map_err(|_| SignError)?;
    mac.update(format!("{msg_id}.{timestamp}.{body}").as_bytes());
    let signature = mac.finalize().into_bytes();
    Ok(format!("v1,{}", STANDARD.encode(signature)))
}

/// The answer of one try.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Answer {
    /// The endpoint answered with this HTTP status.
    Status(u16),
    /// No answer: a network error or a timeout. The text is a short class, never a URL or a body.
    NoAnswer(String),
    /// The worker refused to send (the URL check or the secret). The text says why.
    Refused(String),
}

/// What the worker does after one try.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Delivered,
    Retry,
    Failed,
}

/// The retry rule. `attempts` counts the try that just ended.
pub fn outcome(answer: &Answer, attempts: i32, max_attempts: i32) -> Outcome {
    let retry_or_fail = || {
        if attempts >= max_attempts {
            Outcome::Failed
        } else {
            Outcome::Retry
        }
    };
    match answer {
        Answer::Status(code) if (200..300).contains(code) => Outcome::Delivered,
        Answer::Status(408 | 429) => retry_or_fail(),
        Answer::Status(code) if (500..600).contains(code) => retry_or_fail(),
        Answer::NoAnswer(_) => retry_or_fail(),
        Answer::Status(_) | Answer::Refused(_) => Outcome::Failed,
    }
}

/// The wait after the `attempts`-th failed try: min(retry_secs * 2^(attempts-1), 3600) seconds.
/// `attempts` at or below 1 gives `retry_secs`. No overflow for any `attempts`.
pub fn backoff(attempts: i32, retry_secs: u64) -> Duration {
    let exponent = u32::try_from(attempts.max(1) - 1).unwrap_or(u32::MAX);
    let factor = 1u64.checked_shl(exponent).unwrap_or(u64::MAX);
    let secs = retry_secs.saturating_mul(factor).min(MAX_BACKOFF_SECS);
    Duration::from_secs(secs)
}

/// The text stored in `last_error`: empty for 2xx, "HTTP <code>" for another status, and the
/// text of the other answers. Cut to 300 characters.
pub fn error_text(answer: &Answer) -> String {
    let text = match answer {
        Answer::Status(code) if (200..300).contains(code) => String::new(),
        Answer::Status(code) => format!("HTTP {code}"),
        Answer::NoAnswer(text) | Answer::Refused(text) => text.clone(),
    };
    text.chars().take(MAX_ERROR_CHARS).collect()
}

/// The HTTP status stored in `last_status`, or None when there was no answer.
pub fn status_code(answer: &Answer) -> Option<i32> {
    match answer {
        Answer::Status(code) => Some(i32::from(*code)),
        Answer::NoAnswer(_) | Answer::Refused(_) => None,
    }
}

/// Checks an endpoint URL. Returns the trimmed URL.
pub fn check_url(url: &str, allow_http: bool) -> Result<String, String> {
    let trimmed = url.trim();
    if trimmed.chars().count() > MAX_URL_CHARS {
        return Err("the URL is longer than 2048 characters".to_string());
    }
    let parsed = reqwest::Url::parse(trimmed).map_err(|_| "the URL is not valid".to_string())?;
    match parsed.scheme() {
        "https" => {}
        "http" if allow_http => {}
        "http" => {
            return Err(
                "http:// is refused: set PDM_RELEASE_MESSAGES_ALLOW_HTTP to allow it".to_string(),
            );
        }
        _ => return Err("the URL must start with https://".to_string()),
    }
    match parsed.host_str() {
        Some(host) if !host.is_empty() => {}
        _ => return Err("the URL has no host".to_string()),
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("the URL may not hold a user name or a password".to_string());
    }
    Ok(trimmed.to_string())
}

/// The URL as an audit row keeps it: scheme, host, port and path. A query or a fragment can hold a
/// credential, so it is replaced with "?…". A URL that does not parse gives "(not a valid URL)".
pub fn url_for_audit(url: &str) -> String {
    let Ok(parsed) = reqwest::Url::parse(url) else {
        return "(not a valid URL)".to_string();
    };
    let host = parsed.host_str().unwrap_or_default();
    let port = parsed
        .port()
        .map(|port| format!(":{port}"))
        .unwrap_or_default();
    let query = if parsed.query().is_some() || parsed.fragment().is_some() {
        "?…"
    } else {
        ""
    };
    format!("{}://{host}{port}{}{query}", parsed.scheme(), parsed.path())
}

/// The message body: {"id", "type", "timestamp", "data"}, as a string. The timestamp is RFC 3339
/// UTC with microseconds.
pub fn message_body(
    id: uuid::Uuid,
    kind: &str,
    timestamp: chrono::DateTime<chrono::Utc>,
    data: Value,
) -> String {
    json!({
        "id": id.to_string(),
        "type": kind,
        "timestamp": timestamp.to_rfc3339_opts(chrono::SecondsFormat::Micros, true),
        "data": data,
    })
    .to_string()
}

/// One line of human-readable text for a chat preset, per message kind. A field the data does not
/// hold gives empty text, so a message never fails over a missing field.
pub fn chat_text(kind: &str, data: &Value) -> String {
    let text = |key: &str| data.get(key).and_then(Value::as_str).unwrap_or("").to_string();
    let part = text("part_number");
    let what = if part.is_empty() { "an item" } else { part.as_str() };
    let label = |release: &Value| {
        release
            .get("label")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string()
    };
    match kind {
        TEST_MESSAGE_TYPE => "✅ Test message from Foundry PDM. Your endpoint works.".to_string(),
        "release.published" => {
            let rev = label(data.get("release").unwrap_or(data));
            format!("✅ Released: {what} {rev}").trim_end().to_string()
        }
        "release.superseded" => {
            let rev = label(data.get("release").unwrap_or(data));
            format!("♻️ Superseded: {what} {rev}").trim_end().to_string()
        }
        "release.drawings" => {
            let rev = label(data.get("release").unwrap_or(data));
            match text("state").as_str() {
                "failed" => format!("⚠️ Drawing PDFs failed: {what} {rev}").trim_end().to_string(),
                "none" => format!("📄 Drawing PDFs ready: {what} {rev} (no drawings)")
                    .trim_end()
                    .to_string(),
                _ => format!("📄 Drawing PDFs ready: {what} {rev}").trim_end().to_string(),
            }
        }
        "item.obsoleted" => format!("🚫 Obsolete: {what}"),
        "item.checked_in" => {
            let mut out = format!("📥 Checked in: {what}");
            let version = data
                .get("version")
                .and_then(Value::as_i64)
                .map(|v| format!("V{v}"));
            let revision = data
                .get("revision")
                .and_then(Value::as_i64)
                .map(|r| format!("R{r}"));
            let versions: Vec<String> = [version, revision].into_iter().flatten().collect();
            if !versions.is_empty() {
                out.push_str(&format!(" ({})", versions.join(" - ")));
            }
            let who = text("user_name");
            if !who.is_empty() {
                out.push_str(&format!(" by {who}"));
            }
            let msg = text("commit_message");
            if !msg.is_empty() {
                out.push_str(&format!(" — {msg}"));
            }
            out
        }
        "checkout.handoff_requested" => {
            let mut out = format!("🤝 Handoff requested for {what}");
            let who = text("requested_by_name");
            if !who.is_empty() {
                out.push_str(&format!(" by {who}"));
            }
            let msg = text("message");
            if !msg.is_empty() {
                out.push_str(&format!(": {msg}"));
            }
            out
        }
        "approval.requested" => format!("🔐 Approval needed: {what}"),
        _ => format!("Foundry PDM: {kind}"),
    }
}

/// The body of a delivery for a chat preset: the chat service's own incoming-webhook message
/// (Slack and Teams take `text`, Discord takes `content`). `None` for "" — the signed JSON
/// envelope. The signature covers these bytes.
pub fn chat_body(preset: &str, kind: &str, data: &Value) -> Option<String> {
    let text = chat_text(kind, data);
    match preset {
        "slack" | "teams" => Some(json!({ "text": text }).to_string()),
        "discord" => Some(json!({ "content": text }).to_string()),
        _ => None,
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    // The signing test vector of the Standard Webhooks reference library (`test_sign_function`
    // in its Python tests). Python `hmac` gives the same signature.
    const SECRET: &str = "whsec_MfKQ9r8GKYqrTwjUPD8ILPZIo2LaLaSw";
    const MSG_ID: &str = "msg_p5jXN8AQM9LWM0D4loKWxJek";
    const TIMESTAMP: i64 = 1_614_265_330;
    const BODY: &str = r#"{"test": 2432232314}"#;
    const VECTOR: &str = "v1,g0hM9SsE+OTPJTGt/tmIKtSyZlE3uFJELVlNIOLJ1OE=";

    #[test]
    fn sign_matches_the_standard_webhooks_vector() {
        assert_eq!(sign(SECRET, MSG_ID, TIMESTAMP, BODY).unwrap(), VECTOR);
    }

    #[test]
    fn sign_refuses_a_secret_without_the_prefix() {
        let bare = "MfKQ9r8GKYqrTwjUPD8ILPZIo2LaLaSw";
        assert_eq!(sign(bare, MSG_ID, TIMESTAMP, BODY), Err(SignError));
    }

    #[test]
    fn url_for_audit_keeps_scheme_host_port_and_path() {
        assert_eq!(
            url_for_audit("https://erp.example.com/hook"),
            "https://erp.example.com/hook"
        );
        assert_eq!(
            url_for_audit("https://erp.example.com:8443/a/b?token=x#f"),
            "https://erp.example.com:8443/a/b?…"
        );
        assert_eq!(
            url_for_audit("https://user:pw@erp.example.com/a"),
            "https://erp.example.com/a"
        );
        assert_eq!(url_for_audit("not a url"), "(not a valid URL)");
    }

    #[test]
    fn sign_changes_with_id_timestamp_and_body() {
        let base = sign(SECRET, MSG_ID, TIMESTAMP, BODY).unwrap();
        assert_ne!(base, sign(SECRET, "msg_other", TIMESTAMP, BODY).unwrap());
        assert_ne!(base, sign(SECRET, MSG_ID, TIMESTAMP + 1, BODY).unwrap());
        assert_ne!(base, sign(SECRET, MSG_ID, TIMESTAMP, "{}").unwrap());
    }

    #[test]
    fn sign_refuses_a_secret_that_is_not_base64() {
        assert_eq!(
            sign("whsec_!!notbase64", MSG_ID, TIMESTAMP, BODY),
            Err(SignError)
        );
        assert_eq!(sign("whsec_", MSG_ID, TIMESTAMP, BODY), Err(SignError));
    }

    #[test]
    fn backoff_doubles_and_caps_at_one_hour() {
        let secs: Vec<u64> = (1..=8).map(|n| backoff(n, 60).as_secs()).collect();
        assert_eq!(secs, vec![60, 120, 240, 480, 960, 1920, 3600, 3600]);
        assert_eq!(backoff(0, 60).as_secs(), 60);
        assert_eq!(backoff(-5, 60).as_secs(), 60);
        assert_eq!(backoff(1_000, 60).as_secs(), 3600);
        assert_eq!(backoff(i32::MAX, 60).as_secs(), 3600);
        let small: Vec<u64> = (1..=3).map(|n| backoff(n, 1).as_secs()).collect();
        assert_eq!(small, vec![1, 2, 4]);
    }

    #[test]
    fn outcome_follows_the_retry_rule() {
        for code in [200, 201, 204] {
            assert_eq!(outcome(&Answer::Status(code), 1, 3), Outcome::Delivered);
        }
        for code in [500, 502, 503, 408, 429] {
            assert_eq!(outcome(&Answer::Status(code), 1, 3), Outcome::Retry);
            assert_eq!(outcome(&Answer::Status(code), 3, 3), Outcome::Failed);
        }
        let no_answer = Answer::NoAnswer("timeout".to_string());
        assert_eq!(outcome(&no_answer, 1, 3), Outcome::Retry);
        assert_eq!(outcome(&no_answer, 3, 3), Outcome::Failed);
        for code in [400, 401, 403, 404, 410, 422, 301, 302, 304, 100] {
            assert_eq!(
                outcome(&Answer::Status(code), 1, 3),
                Outcome::Failed,
                "{code}"
            );
        }
        assert_eq!(
            outcome(&Answer::Refused("x".to_string()), 1, 3),
            Outcome::Failed
        );
    }

    #[test]
    fn message_kind_maps_the_seven_rows() {
        let empty = json!({});
        assert_eq!(
            message_kind("item.released", &empty),
            Some("release.published")
        );
        assert_eq!(
            message_kind("release.superseded", &empty),
            Some("release.superseded")
        );
        let obsolete = json!({ "to": "obsolete" });
        assert_eq!(
            message_kind("item.lifecycle_transitioned", &obsolete),
            Some("item.obsoleted")
        );
        let released = json!({ "to": "released" });
        assert_eq!(message_kind("item.lifecycle_transitioned", &released), None);
        assert_eq!(message_kind("item.lifecycle_transitioned", &empty), None);
        assert_eq!(
            message_kind("release.drawings", &empty),
            Some("release.drawings")
        );
        assert_eq!(
            message_kind("item.checked_in", &empty),
            Some("item.checked_in")
        );
        assert_eq!(
            message_kind("checkout.handoff_requested", &empty),
            Some("checkout.handoff_requested")
        );
        assert_eq!(
            message_kind("approval.requested", &empty),
            Some("approval.requested")
        );
        assert_eq!(message_kind("approval.decided", &empty), None);
        assert_eq!(message_kind("unknown.kind", &empty), None);
    }

    #[test]
    fn check_preset_normalizes_and_refuses() {
        assert_eq!(check_preset(None).unwrap(), "");
        assert_eq!(check_preset(Some("")).unwrap(), "");
        assert_eq!(check_preset(Some("none")).unwrap(), "");
        assert_eq!(check_preset(Some("NONE")).unwrap(), "");
        assert_eq!(check_preset(Some(" slack ")).unwrap(), "slack");
        assert_eq!(check_preset(Some("Discord")).unwrap(), "discord");
        assert_eq!(check_preset(Some("teams")).unwrap(), "teams");
        let e = check_preset(Some("matrix")).expect_err("refused");
        assert!(e.contains("slack, discord or teams"), "{e}");
    }

    #[test]
    fn chat_text_names_the_item_and_the_event() {
        let data = json!({
            "part_number": "BRK-01",
            "release": { "label": "A" },
            "requested_by_name": "Ana",
            "message": "I need it today",
            "version": 2,
            "revision": 3,
            "user_name": "Bo",
            "commit_message": "fixed the flange",
        });
        assert_eq!(chat_text("release.published", &data), "✅ Released: BRK-01 A");
        assert_eq!(chat_text("release.superseded", &data), "♻️ Superseded: BRK-01 A");
        assert_eq!(chat_text("item.obsoleted", &data), "🚫 Obsolete: BRK-01");
        let ready = json!({ "part_number": "BRK-01", "release": { "label": "A" }, "state": "ready" });
        assert_eq!(chat_text("release.drawings", &ready), "📄 Drawing PDFs ready: BRK-01 A");
        let none = json!({ "part_number": "BRK-01", "release": { "label": "A" }, "state": "none" });
        assert_eq!(
            chat_text("release.drawings", &none),
            "📄 Drawing PDFs ready: BRK-01 A (no drawings)"
        );
        let failed = json!({ "part_number": "BRK-01", "release": { "label": "A" }, "state": "failed" });
        assert_eq!(chat_text("release.drawings", &failed), "⚠️ Drawing PDFs failed: BRK-01 A");
        assert_eq!(
            chat_text("item.checked_in", &data),
            "📥 Checked in: BRK-01 (V2 - R3) by Bo — fixed the flange"
        );
        assert_eq!(
            chat_text("checkout.handoff_requested", &data),
            "🤝 Handoff requested for BRK-01 by Ana: I need it today"
        );
        assert_eq!(chat_text("approval.requested", &data), "🔐 Approval needed: BRK-01");
        // No part number: the text still reads.
        let bare = json!({});
        assert_eq!(chat_text("item.obsoleted", &bare), "🚫 Obsolete: an item");
        assert_eq!(chat_text("unknown.kind", &bare), "Foundry PDM: unknown.kind");
    }

    #[test]
    fn chat_body_follows_the_preset() {
        let data = json!({ "part_number": "BRK-01" });
        assert_eq!(chat_body("", "item.obsoleted", &data), None);
        assert_eq!(
            chat_body("slack", "item.obsoleted", &data).unwrap(),
            r#"{"text":"🚫 Obsolete: BRK-01"}"#
        );
        assert_eq!(
            chat_body("teams", "item.obsoleted", &data).unwrap(),
            r#"{"text":"🚫 Obsolete: BRK-01"}"#
        );
        assert_eq!(
            chat_body("discord", "item.obsoleted", &data).unwrap(),
            r#"{"content":"🚫 Obsolete: BRK-01"}"#
        );
    }

    #[test]
    fn check_url_accepts_https_and_trims() {
        assert_eq!(
            check_url("https://erp.example.test/hook", false).unwrap(),
            "https://erp.example.test/hook"
        );
        assert_eq!(
            check_url("  https://x.test/h  ", false).unwrap(),
            "https://x.test/h"
        );
    }

    #[test]
    fn check_url_gates_http() {
        let url = "http://erp.example.test/hook";
        assert_eq!(
            check_url(url, false).unwrap_err(),
            "http:// is refused: set PDM_RELEASE_MESSAGES_ALLOW_HTTP to allow it"
        );
        assert_eq!(check_url(url, true).unwrap(), url);
    }

    #[test]
    fn check_url_refuses_other_problems() {
        assert_eq!(
            check_url("ftp://x.test/a", false).unwrap_err(),
            "the URL must start with https://"
        );
        let user = "the URL may not hold a user name or a password";
        assert_eq!(
            check_url("https://user:pw@x.test/", false).unwrap_err(),
            user
        );
        assert_eq!(check_url("https://user@x.test/", false).unwrap_err(), user);
        assert_eq!(
            check_url("not a url", false).unwrap_err(),
            "the URL is not valid"
        );
        let long = format!(
            "https://x.test/{}",
            "a".repeat(2049 - "https://x.test/".len())
        );
        assert_eq!(long.chars().count(), 2049);
        assert_eq!(
            check_url(&long, false).unwrap_err(),
            "the URL is longer than 2048 characters"
        );
    }

    #[test]
    fn error_text_and_status_code_for_each_answer() {
        assert_eq!(error_text(&Answer::Status(204)), "");
        assert_eq!(error_text(&Answer::Status(503)), "HTTP 503");
        assert_eq!(
            error_text(&Answer::NoAnswer("timeout".to_string())),
            "timeout"
        );
        assert_eq!(error_text(&Answer::Refused("bad".to_string())), "bad");
        assert_eq!(status_code(&Answer::Status(503)), Some(503));
        assert_eq!(status_code(&Answer::NoAnswer("timeout".to_string())), None);
        assert_eq!(status_code(&Answer::Refused("bad".to_string())), None);
        let long = "x".repeat(400);
        assert_eq!(error_text(&Answer::NoAnswer(long)).chars().count(), 300);
    }

    #[test]
    fn message_body_has_the_four_fields() {
        let id = uuid::Uuid::new_v4();
        let at = chrono::Utc
            .with_ymd_and_hms(2026, 12, 15, 10, 0, 0)
            .unwrap();
        let body = message_body(id, "release.published", at, json!({ "release_id": 1 }));
        let parsed: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(parsed["id"], json!(id.to_string()));
        assert_eq!(parsed["type"], "release.published");
        assert_eq!(parsed["timestamp"], "2026-12-15T10:00:00.000000Z");
        assert_eq!(parsed["data"]["release_id"], 1);
        assert_eq!(parsed.as_object().unwrap().len(), 4);
    }
}
