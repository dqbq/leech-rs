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
// Menu-bar summary: the panel lane is its caller; parts of the
// surface (clear on Trash, meter maths) land with that wiring.
#[allow(dead_code)]
pub mod menu_summary;
pub mod render;
pub mod scan;
pub mod trash;
pub mod treemap;
// Scripted `--render` visit: `main::render_scan` drives it; parts of
// the surface (one-off frame painting, action inspection) are for
// tests and the next wiring wave.
#[allow(dead_code)]
pub mod visit;
// Update state machine: UI wiring lands next wave; surface is
// fake-runner tested meanwhile.
#[allow(dead_code)]
pub mod updates;
pub mod worktrees;
