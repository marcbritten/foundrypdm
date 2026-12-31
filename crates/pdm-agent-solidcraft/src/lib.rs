//! The SolidCraft connector.
//!
//! - [`channel`]: SolidCraft's control channel ("Let AI agents connect"), a JSON-lines connection
//!   on `127.0.0.1` with one token per app launch. Off by default; users usually turn it on.
//! - [`lockfile`]: the `.~<file>.lock` files the desktop app keeps beside each open design, as
//!   an `pdm_agent_core` lock convention.
//! - [`connector`]: [`connector::SolidCraftConnector`], the `pdm_agent_core::connector::Connector`
//!   for SolidCraft: the channel when it is on, launching `solidcraft <file>` when it is off.
//! - [`split`]: the pure steps of the model split (flats, the up face, same parts, layers, names).
//! - [`measure`]: the box of each body of a design, from `solidcraft-cli eval` ([`pdm_agent_core::place`]).
//!
//! Everything here talks only to the local machine.

pub mod channel;
pub mod connector;
pub mod links;
pub mod lockfile;
pub mod measure;
pub mod panel;
pub mod rebuilt;
pub mod reopen;
pub mod split;
pub mod props;
pub mod stamp;
