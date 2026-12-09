//! Windows toasts for the agent's notices.
//!
//! Each notice shows once as a Windows toast from the app id `PdmAgent`, named "PDM agent". A toast
//! stays in the notification list, also with "Do not disturb" on. A tray balloon is used only when
//! the toast fails.
//!
//! The app id needs a registration under HKCU: `Software\Classes\AppUserModelId\PdmAgent`, with a
//! `DisplayName` value. The agent writes it at each start with the tray. Before each toast, `show`
//! checks the registration. Without it, Windows drops the toast and still reports success, so the
//! agent uses the balloon instead.
//!
//! An uninstall must remove `HKCU\Software\Classes\AppUserModelId\PdmAgent`. Windows also writes
//! `HKCU\Software\Microsoft\Windows\CurrentVersion\Notifications\Settings\PdmAgent` at the first
//! toast. The uninstall must remove that key too.

use crate::reg;

/// The agent's own app id for toasts.
pub const APP_ID: &str = "PdmAgent";
/// The name Windows shows on each toast.
pub const DISPLAY_NAME: &str = "PDM agent";

/// Where Windows reads the display name of an unpackaged app's app id (under HKCU).
pub const APP_ID_BASE: &str = r"Software\Classes\AppUserModelId";

/// The key under HKCU that registers the app id: `Software\Classes\AppUserModelId\PdmAgent`.
pub fn app_id_key() -> String {
    format!(r"{APP_ID_BASE}\{APP_ID}")
}

/// The values that register the app id: (key under HKCU, value name, text).
pub fn registration() -> Vec<(String, &'static str, String)> {
    vec![(app_id_key(), "DisplayName", DISPLAY_NAME.to_string())]
}

/// Writes the registration. Ok gives the text for the log.
pub fn register() -> Result<String, String> {
    for (key, name, text) in registration() {
        reg::set_string(&key, name, &text)?;
    }
    let key = app_id_key();
    Ok(format!(r"HKCU\{key} ({DISPLAY_NAME})"))
}

/// The registration is there. Any error or a missing value is false.
pub fn registered() -> bool {
    matches!(reg::get_string(&app_id_key(), "DisplayName"), Ok(Some(text)) if !text.is_empty())
}

/// Escapes `& < > " '` for XML text.
pub fn escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(c),
        }
    }
    out
}

/// The toast XML: a generic toast with the title, and the text when it is not empty.
pub fn xml(title: &str, text: &str) -> String {
    let title = escape(title);
    let body = if text.is_empty() { String::new() } else { format!("<text>{}</text>", escape(text)) };
    format!(r#"<toast><visual><binding template="ToastGeneric"><text>{title}</text>{body}</binding></visual></toast>"#)
}

/// Windows' answer to "may this app show toasts" (ToastNotifier.Setting).
#[derive(Debug, PartialEq)]
pub enum Setting {
    Enabled,
    Off(String),
    Unusable(String),
}

/// Reads the number that `ToastNotifier.Setting` gives.
pub fn setting_of(n: i32) -> Setting {
    match n {
        0 => Setting::Enabled,
        1 => Setting::Off("notifications for PDM agent are off in Windows settings".to_string()),
        2 => Setting::Off("notifications are off in Windows settings".to_string()),
        3 => Setting::Off("notifications are off by group policy".to_string()),
        4 => Setting::Unusable(format!("Windows does not know the app id {APP_ID} (DisabledByManifest)")),
        other => Setting::Unusable(format!("unknown notification setting {other}")),
    }
}

/// What the toast call gave.
#[derive(Debug, PartialEq)]
pub enum ToastResult {
    Shown,
    Off(String),
    Failed(String),
}

/// How a notification was shown, for the log.
#[derive(Debug, PartialEq)]
pub enum Shown {
    Toast,
    Balloon(String),
    Not(String),
}

/// The route for one notice. A shown toast ends there. A toast that the user or a policy turned
/// off is not replaced by a balloon. Any other toast failure falls back to `balloon`, which runs
/// at most once.
pub fn decide(toast: ToastResult, balloon: impl FnOnce() -> bool) -> Shown {
    match toast {
        ToastResult::Shown => Shown::Toast,
        ToastResult::Off(why) => Shown::Not(why),
        ToastResult::Failed(why) => {
            if balloon() {
                Shown::Balloon(why)
            } else {
                Shown::Not(format!("{why}; Shell_NotifyIconW failed"))
            }
        }
    }
}

/// The agent log line for one notice.
pub fn log_line(title: &str, shown: &Shown) -> String {
    match shown {
        Shown::Toast => format!("notification shown (toast): {title}"),
        Shown::Balloon(why) => format!("notification shown (balloon): {title} (toast failed: {why})"),
        Shown::Not(why) => format!("notification not shown: {title} ({why})"),
    }
}

/// Shows one toast. Off Windows it always fails.
#[cfg(windows)]
pub fn show(title: &str, text: &str) -> ToastResult {
    use windows::Data::Xml::Dom::XmlDocument;
    use windows::UI::Notifications::{ToastNotification, ToastNotificationManager};
    use windows::core::HSTRING;

    // Windows drops a toast from an app id with no registration and still answers ok. So the
    // registration is checked first.
    if !registered() {
        let key = app_id_key();
        return ToastResult::Failed(format!("the app id {APP_ID} is not registered (HKCU\\{key})"));
    }
    let notifier = match ToastNotificationManager::CreateToastNotifierWithId(&HSTRING::from(APP_ID)) {
        Ok(n) => n,
        Err(e) => return ToastResult::Failed(format!("no notifier: {e}")),
    };
    if let Ok(setting) = notifier.Setting() {
        match setting_of(setting.0) {
            Setting::Enabled => {}
            Setting::Off(why) => return ToastResult::Off(why),
            Setting::Unusable(why) => return ToastResult::Failed(why),
        }
    }
    let doc = match XmlDocument::new().and_then(|d| d.LoadXml(&HSTRING::from(xml(title, text))).map(|()| d)) {
        Ok(d) => d,
        Err(e) => return ToastResult::Failed(format!("bad toast text: {e}")),
    };
    let sent = ToastNotification::CreateToastNotification(&doc).and_then(|toast| notifier.Show(&toast));
    match sent {
        Ok(()) => ToastResult::Shown,
        Err(e) => ToastResult::Failed(format!("Show failed: {e}")),
    }
}

/// Shows one toast. Off Windows it always fails.
#[cfg(not(windows))]
pub fn show(_title: &str, _text: &str) -> ToastResult {
    ToastResult::Failed("toasts are Windows only".to_string())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn escape_handles_each_special_character() {
        assert_eq!(escape("&"), "&amp;");
        assert_eq!(escape("<"), "&lt;");
        assert_eq!(escape(">"), "&gt;");
        assert_eq!(escape("\""), "&quot;");
        assert_eq!(escape("'"), "&apos;");
        assert_eq!(escape("plain text, 1-2"), "plain text, 1-2");
        assert_eq!(escape("a&<>\"'b"), "a&amp;&lt;&gt;&quot;&apos;b");
    }

    #[test]
    fn xml_has_the_exact_text() {
        assert_eq!(
            xml("A & B", "x < y"),
            r#"<toast><visual><binding template="ToastGeneric"><text>A &amp; B</text><text>x &lt; y</text></binding></visual></toast>"#
        );
    }

    #[test]
    fn xml_without_text_has_one_text_element() {
        assert_eq!(xml("T", "").matches("<text>").count(), 1);
    }

    #[test]
    fn setting_of_maps_each_known_value() {
        assert_eq!(setting_of(0), Setting::Enabled);
        assert_eq!(setting_of(1), Setting::Off("notifications for PDM agent are off in Windows settings".to_string()));
        assert_eq!(setting_of(2), Setting::Off("notifications are off in Windows settings".to_string()));
        assert_eq!(setting_of(3), Setting::Off("notifications are off by group policy".to_string()));
        assert_eq!(setting_of(4), Setting::Unusable("Windows does not know the app id PdmAgent (DisabledByManifest)".to_string()));
        assert_eq!(setting_of(9), Setting::Unusable("unknown notification setting 9".to_string()));
    }

    #[test]
    fn decide_does_not_call_the_balloon_when_shown_or_off() {
        let calls = Cell::new(0u32);
        let balloon = || {
            calls.set(calls.get() + 1);
            true
        };
        assert_eq!(decide(ToastResult::Shown, balloon), Shown::Toast);
        let balloon = || {
            calls.set(calls.get() + 1);
            true
        };
        assert_eq!(decide(ToastResult::Off("why".to_string()), balloon), Shown::Not("why".to_string()));
        assert_eq!(calls.get(), 0);
    }

    #[test]
    fn decide_calls_the_balloon_once_when_the_toast_fails() {
        let calls = Cell::new(0u32);
        let shown = decide(ToastResult::Failed("gone".to_string()), || {
            calls.set(calls.get() + 1);
            true
        });
        assert_eq!(shown, Shown::Balloon("gone".to_string()));
        assert_eq!(calls.get(), 1);

        let calls = Cell::new(0u32);
        let not = decide(ToastResult::Failed("gone".to_string()), || {
            calls.set(calls.get() + 1);
            false
        });
        assert_eq!(not, Shown::Not("gone; Shell_NotifyIconW failed".to_string()));
        assert_eq!(calls.get(), 1);
    }

    #[test]
    fn log_line_has_the_three_forms() {
        assert_eq!(log_line("Title", &Shown::Toast), "notification shown (toast): Title");
        assert_eq!(
            log_line("Title", &Shown::Balloon("gone".to_string())),
            "notification shown (balloon): Title (toast failed: gone)"
        );
        assert_eq!(log_line("Title", &Shown::Not("off".to_string())), "notification not shown: Title (off)");
    }

    #[test]
    fn registration_is_the_app_id_display_name() {
        assert_eq!(
            registration(),
            vec![(r"Software\Classes\AppUserModelId\PdmAgent".to_string(), "DisplayName", "PDM agent".to_string())]
        );
    }

    #[test]
    fn app_id_is_short_and_has_no_space() {
        assert!(!APP_ID.contains(' '));
        assert!(APP_ID.len() <= 128);
    }
}
