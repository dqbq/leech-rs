//! Core engine: scan, classification, treemap layout, formatting.
//! No GPUI dependency lives in this module tree.

pub mod cargo;
pub mod classify;
pub mod cleanup;
pub mod filter;
pub mod format;
pub mod inspect;
pub mod render;
pub mod scan;
pub mod trash;
pub mod treemap;
pub mod updates;
pub mod worktrees;
