//! Org SMTP settings and outbound mail (user invites).
use lettre::message::{Mailbox, header::ContentType};
use lettre::transport::smtp::authentication::Credentials;
use lettre::{AsyncSmtpTransport, AsyncTransport, Message, Tokio1Executor};
use pdm_core::PdmError;
use serde_json::{Value, json};

#[derive(Debug, Clone)]
pub struct MailSettings {
    pub host: String,
    pub port: u16,
    pub username: String,
    pub password: String,
    pub from: String,
    pub tls: String,
    pub login_url: String,
}

impl MailSettings {
    pub fn from_json(v: &Value) -> Self {
        let port = v.get("port").and_then(Value::as_u64).unwrap_or(587);
        let port = u16::try_from(port).unwrap_or(587);
        Self {
            host: str_field(v, "host"),
            port,
            username: str_field(v, "username"),
            password: str_field(v, "password"),
            from: str_field(v, "from"),
            tls: {
                let t = str_field(v, "tls");
                if t.is_empty() { "starttls".into() } else { t }
            },
            login_url: str_field(v, "login_url"),
        }
    }

    pub fn configured(&self) -> bool {
        !self.host.trim().is_empty() && !self.from.trim().is_empty()
    }

    /// A link to the portal with `fragment` after the `#`. The base is the portal address in the
    /// mail form. `None` when that is empty, so no link is made without one.
    pub fn portal_link(&self, fragment: &str) -> Option<String> {
        let base = self.login_url.split('#').next().unwrap_or("").trim().trim_end_matches('/');
        if base.is_empty() {
            return None;
        }
        Some(format!("{base}/#{fragment}"))
    }

    pub fn public(&self) -> Value {
        json!({
            "host": self.host,
            "port": self.port,
            "username": self.username,
            "from": self.from,
            "tls": self.tls,
            "login_url": self.login_url,
            "password_set": !self.password.is_empty(),
            "configured": self.configured(),
        })
    }
}

fn str_field(v: &Value, key: &str) -> String {
    v.get(key)
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string()
}

pub async fn send_mail(
    settings: &MailSettings,
    to: &str,
    subject: &str,
    body: &str,
) -> Result<(), PdmError> {
    if !settings.configured() {
        return Err(PdmError::BadRequest(
            "mail server is not configured — set it in Settings".into(),
        ));
    }
    let from: Mailbox = settings
        .from
        .parse()
        .map_err(|e| PdmError::BadRequest(format!("mail from address: {e}")))?;
    let to_box: Mailbox = to
        .parse()
        .map_err(|e| PdmError::BadRequest(format!("mail to address: {e}")))?;
    let email = Message::builder()
        .from(from)
        .to(to_box)
        .subject(subject)
        .header(ContentType::TEXT_PLAIN)
        .body(body.to_string())
        .map_err(|e| PdmError::Internal(format!("mail message: {e}")))?;

    let mut builder = match settings.tls.as_str() {
        "tls" => AsyncSmtpTransport::<Tokio1Executor>::relay(&settings.host)
            .map_err(|e| PdmError::BadRequest(format!("smtp tls: {e}")))?,
        "none" => AsyncSmtpTransport::<Tokio1Executor>::builder_dangerous(&settings.host),
        _ => AsyncSmtpTransport::<Tokio1Executor>::starttls_relay(&settings.host)
            .map_err(|e| PdmError::BadRequest(format!("smtp starttls: {e}")))?,
    };
    builder = builder.port(settings.port);
    if !settings.username.is_empty() {
        builder = builder.credentials(Credentials::new(
            settings.username.clone(),
            settings.password.clone(),
        ));
    }
    let transport = builder.build();
    transport
        .send(email)
        .await
        .map_err(|e| PdmError::Internal(format!("smtp send: {e}")))?;
    Ok(())
}

/// The mail that invites a user. It holds a one-time link to choose a password, and the time the
/// link stops working.
pub fn invite_link_body(org_name: &str, email: &str, link: &str, until: &str) -> String {
    format!(
        "You have been invited to {org_name} on Foundry PDM.\n\n\
Your account email is {email}.\n\n\
Choose your password with this link. It works once, until {until}:\n\n\
{link}\n\n\
If the link has expired, ask your administrator for a new one.\n"
    )
}

/// The mail that carries a new password link an administrator made for a user who has a password.
pub fn reset_link_body(org_name: &str, email: &str, link: &str, until: &str) -> String {
    format!(
        "An administrator sent you a new password link for {org_name} on Foundry PDM.\n\n\
Your account email is {email}.\n\n\
Choose a new password with this link. It works once, until {until}:\n\n\
{link}\n\n\
If you did not expect this mail, ignore it. Your password stays the same until you use the link.\n"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings(login_url: &str) -> MailSettings {
        MailSettings::from_json(&json!({ "login_url": login_url }))
    }

    #[test]
    fn a_link_is_the_portal_address_with_the_token_in_the_fragment() {
        assert_eq!(
            settings("https://pdm.example.test").portal_link("pw=abc").as_deref(),
            Some("https://pdm.example.test/#pw=abc")
        );
        assert_eq!(
            settings(" https://pdm.example.test/#/items ").portal_link("pw=abc").as_deref(),
            Some("https://pdm.example.test/#pw=abc"),
            "a trailing slash or an old fragment is dropped"
        );
    }

    #[test]
    fn no_portal_address_means_no_link() {
        assert_eq!(settings("").portal_link("pw=abc"), None);
        assert_eq!(settings("   ").portal_link("pw=abc"), None);
        assert_eq!(settings("#/items").portal_link("pw=abc"), None);
    }

    #[test]
    fn the_invite_mail_carries_the_link_and_its_end_time_and_no_password() {
        let body = invite_link_body("Acme", "jo@example.test", "https://pdm.example.test/#pw=abc", "2026-12-04 10:00 UTC");
        assert!(body.contains("https://pdm.example.test/#pw=abc"));
        assert!(body.contains("until 2026-12-04 10:00 UTC"));
        assert!(body.contains("jo@example.test"));
        assert!(!body.to_lowercase().contains("temporary password"));
    }
}
