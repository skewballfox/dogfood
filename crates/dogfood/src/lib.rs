//! dogfood: keep a chain of cross-repo Rust work in step.
//!
//! When a change to project A is needed by B, which C in turn builds on,
//! each child points cargo at its parent's fork. dogfood finds that chain,
//! brings every branch up to date with its project's main branch (parents
//! first), checks each child against its parents' local work through
//! temporary path patches, and only then commits, repins (by git revision)
//! and pushes, again parents first.

pub mod config;
pub mod error;
pub mod git;
pub mod manifest;
pub mod registry;
pub mod url;

pub use config::{Config, Paths, Strategy};
pub use error::{Error, Result};
pub use fmtmerge;
pub use softrebase;
pub mod cargo;
pub mod graph;
pub mod journal;
pub mod project;
pub mod session;
pub mod start;
pub mod update;

pub use session::{Dogfood, Event, Observer, Quiet};
pub use start::{StartReport, StartRequest};
pub use update::{AbortReport, Outcome, ResumeOptions, Status};
