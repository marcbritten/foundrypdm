//! Release messages for ERP systems (issue #156 part 2), and later the Odoo adapter (toDo §17).
//!
//! The release routes write rows to `integration_outbox`. This crate reads that outbox as one more
//! consumer. For each release row it makes one signed message and records one delivery for each
//! endpoint that wants the message kind. The outbox row id is the message id and the idempotency
//! key, so a receiver can drop a repeat. The feed (`GET /releases`) stays the record: a receiver that
//! misses a message reads the feed again. The Odoo mapping is still to come.
#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::unimplemented,
    clippy::todo,
    clippy::unreachable
)]

mod message;
mod send;
mod worker;

pub use message::{
    Answer, MESSAGE_KINDS, Outcome, SignError, TEST_MESSAGE_TYPE, backoff, check_url, error_text,
    message_body, message_kind, outcome, sign, status_code, url_for_audit,
};
pub use send::{Outgoing, Sender};
pub use worker::{SecretOpener, Settings, Worker, process_outbox};
