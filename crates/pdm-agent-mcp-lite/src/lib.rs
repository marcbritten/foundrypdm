//! A small, synchronous Model Context Protocol implementation: what the agent needs and nothing
//! more.
//!
//! - [`client`]: connect to an MCP server, run the `initialize` handshake, list tools (all pages),
//!   call a tool. Transports:
//!   - **stdio:** a program the client starts, one JSON-RPC message per line. This is how
//!     `camcraft-cli mcp` and `solidcraft-cli mcp --headless` serve.
//!   - **tcp:** the same newline-delimited JSON-RPC over a loopback socket. This is CamCraft's
//!     window `--mcp-port` (CamCraft `crates/app/src/mcp/listen.rs`).
//!   - **http:** Streamable HTTP. JSON or server-sent-event replies, and the `Mcp-Session-Id`
//!     header. This is Fusion's desktop server.
//! - [`server`]: serve tools over newline-delimited JSON-RPC (stdio): `initialize`, `ping`,
//!   `tools/list`, `tools/call`.
//!
//! Protocol revision: [`PROTOCOL_VERSION`]. Requests a server sends to the client (sampling,
//! elicitation, roots) are answered "method not found"; the agent offers none of them.

pub mod client;
pub mod server;

/// The MCP revision this crate speaks.
pub const PROTOCOL_VERSION: &str = "2025-06-18";
