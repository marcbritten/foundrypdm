//! The parts of a multi-body SolidCraft design: the pure steps of the agent's model split.
//!
//! - [`dxf`] and [`geom`]: a small DXF reader and writer, and plane geometry.
//! - [`face_rule`]: which face of a panel is up on the router (the face its pockets open from).
//! - [`straighten`]: turn a flat so that the smallest rectangle around it lies along X.
//! - [`components`]: the components of a design: owners, left-out parts and bill of materials counts.
//! - [`part_key`]: whether two flats are the same part, and grouping.
//! - [`layers`]: the router layers of a flat (`OUTLINE`, `THROUGH`, `DEPTH_<mm>`).
//! - [`naming`]: the name of each part.
//! - [`flow`]: the split of one design in the PDM, with `solidcraft-cli` or a stand-in.
//!
//! `dxf`, `geom`, `face_rule`, `straighten` and `part_key` are ported from FoundryPDM's
//! `pdm-nesting` crate (branch `upstream-feat/model-parts`, commit 4d01987), MIT licence,
//! "Copyright (c) 2026 SolidCraft PDM contributors": see `LICENSE-FoundryPDM` in this folder.

pub mod dxf;
pub mod face_rule;
pub mod flow;
pub mod geom;
pub mod layers;
pub mod naming;
pub mod part_key;
pub mod components;
pub mod straighten;
