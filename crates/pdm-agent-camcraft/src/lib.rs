//! The CamCraft connector.
//!
//! CamCraft has no plugin system. Its outside surfaces are job scripts, the CLI and MCP, and the
//! connector uses all three, with no window unless PE opens one:
//! - [`cli`]: find `camcraft-cli` and `camcraft-ui`, read the build's version, and run a script with
//!   a time limit.
//! - [`script`]: the job scripts: build a job from a template and a pinned model, read a saved job's
//!   posts and status, and post a job when its verify is clean.
//! - [`window`]: windows the agent started with `--mcp-port`, read over newline JSON-RPC (`get_job`).
//! - [`connector`]: [`connector::CamCraftConnector`], the `pdm_agent_core` connector: `cam_build_job`,
//!   `cam_job_status`, `cam_job_files`, `cam_post`, `open`, `open_documents`, `cam_sheet_features`,
//!   `cam_build_sheet_job`.
//! - [`sheet`]: sheet jobs from a nested sheet DXF: holes, pockets and cut-outs, depths from the
//!   model's layers.

pub mod cli;
pub mod connector;
pub mod script;
pub mod sheet;
pub mod window;
