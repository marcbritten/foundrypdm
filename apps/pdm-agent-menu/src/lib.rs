//! The Explorer handler for the PDM submenu (pdm_menu.dll).
//!
//! Explorer loads this DLL for each item of the PDM submenu. The handler hides the items that do
//! not fit the selected files, using the rule of the pdm-agent-menu-rule crate and the agent's state file.
//! When a click runs, the handler starts the agent's command for each selected file. The agent
//! writes the menu keys and checks each action again when it runs.
//!
//! The decisions are in `plan`, which has no Windows code. The COM layer is in `com`, on Windows.

#![deny(clippy::indexing_slicing)]

pub mod plan;

#[cfg(windows)]
mod com;

#[cfg(windows)]
pub use com::{DllCanUnloadNow, DllGetClassObject};
