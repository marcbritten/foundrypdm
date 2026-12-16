//! The HTTP sender: one try of one delivery.

use std::time::Duration;

use pdm_core::PdmError;
use uuid::Uuid;

use crate::message::{Answer, check_url, sign};

/// What one try sends.
pub struct Outgoing<'a> {
    pub message_id: Uuid,
    pub kind: &'a str,
    pub delivery_id: Uuid,
    pub body: &'a str,
}

/// Sends signed messages. It holds one HTTP client for every endpoint.
pub struct Sender {
    client: reqwest::Client,
    allow_http: bool,
}

impl Sender {
    /// A client with a 10 s timeout, a 5 s connect timeout, no redirects and the User-Agent
    /// "FoundryPDM/<crate version>".
    pub fn new(allow_http: bool) -> Result<Self, PdmError> {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(10))
            .connect_timeout(Duration::from_secs(5))
            .redirect(reqwest::redirect::Policy::none())
            .user_agent(format!("FoundryPDM/{}", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|_| {
                PdmError::Internal("the release message client did not start".to_string())
            })?;
        Ok(Self { client, allow_http })
    }

    /// One try. Never logs or returns the secret or the signature.
    pub async fn send(&self, url: &str, secret: &str, out: &Outgoing<'_>) -> Answer {
        let url = match check_url(url, self.allow_http) {
            Ok(url) => url,
            Err(text) => return Answer::Refused(text),
        };
        let timestamp = chrono::Utc::now().timestamp();
        let message_id = out.message_id.to_string();
        let signature = match sign(secret, &message_id, timestamp, out.body) {
            Ok(signature) => signature,
            Err(_) => return Answer::Refused("the endpoint secret is not valid".to_string()),
        };
        let sent = self
            .client
            .post(&url)
            .header("Content-Type", "application/json")
            .header("webhook-id", &message_id)
            .header("webhook-timestamp", timestamp.to_string())
            .header("webhook-signature", signature)
            .header("Idempotency-Key", &message_id)
            .header("X-FoundryPDM-Kind", out.kind)
            .header("X-FoundryPDM-Delivery", out.delivery_id.to_string())
            .body(out.body.to_string())
            .send()
            .await;
        match sent {
            Ok(resp) => Answer::Status(resp.status().as_u16()),
            Err(e) => {
                let e = e.without_url();
                let class = if e.is_timeout() {
                    "timeout"
                } else if e.is_connect() {
                    "connection failed"
                } else {
                    "request failed"
                };
                Answer::NoAnswer(class.to_string())
            }
        }
    }
}
