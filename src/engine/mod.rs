//! Core engine: scan, classification, treemap layout, formatting.
//! No GPUI dependency lives in this module tree.

pub mod cargo;
pub mod classify;
pub mod cleanup;
pub mod filter;
pub mod format;
// The visual modules are the engine API the UI lane builds on;
// parts of the surface have no caller until that lane lands.
#[allow(dead_code)]
pub mod flow;
#[allow(dead_code)]
pub mod frames;
pub mod inspect;
#[allow(dead_code)]
pub mod material;
pub mod render;
pub mod scan;
pub mod trash;
pub mod treemap;
pub mod updates;
pub mod worktrees;
