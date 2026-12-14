//! The agent's application-neutral core.
//!
//! The agent works with any CAD, CAM or file-based program through **connectors**. Each
//! connector says which file types it handles and which operations it can do right now
//! ([`connector::Operation`]), and the agent uses only those. A program it has no connector for
//! still gets files checked in and out; it just isn't driven.
//!
//! - [`connector`]: the `Connector` trait, operations, open documents, errors.
//! - [`config`]: the agent's TOML configuration: which connectors, for which file types.
//! - [`registry`]: the configured connectors, found by file type.
//! - [`files`]: the plain-files connector (open with the default program, nothing else).
//! - [`export`]: files a program exports with a sidecar file, and their automatic check-in.
//! - [`mcp`]: settings for connectors that talk to a program's MCP server (Fusion's, CamCraft's,
//!   or a plugin written as an MCP server).
//! - [`server`]: what the agent needs from the PDM server, and an in-memory server for tests.
//! - [`store`]: the agent's record of each local copy.
//! - [`workspace`]: check-out, check-in, undo check-out, add, get, status.
//! - [`cam`]: pushing a piece into CAM (a pinned copy of its checked-in version) for any CAM connector.
//! - [`place`]: the placement check of a CAM job's model, against the bodies of the pinned design.
//! - [`paths`]: project paths, and one spelling for every way a file's path arrives.
//! - [`lock`]: open-file lock files, as a convention each connector may supply.
//! - [`watch`]: the folder watcher: finished saves and lock changes.
//! - [`hash`], [`fsutil`]: SHA-256, crash-safe writes and the read-only attribute.

pub mod cam;
pub mod config;
pub mod connector;
pub mod export;
pub mod files;
pub mod fsutil;
pub mod hash;
pub mod links;
pub mod lock;
pub mod mcp;
pub mod paths;
pub mod place;
pub mod props;
pub mod registry;
pub mod server;
pub mod stamp;
pub mod store;
pub mod watch;
pub mod workspace;
