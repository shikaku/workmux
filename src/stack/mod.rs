//! Stacks: worktrees of several repositories that make up one feature.
//!
//! A project lists its members in the `stack` section of its `.workmux.yaml`,
//! and `workmux add` there creates a worktree per member next to its own. The
//! rest of the code base only makes short calls into this module.

pub mod add;
mod config;
mod record;

pub use config::StackConfig;
pub use record::StackRecord;

/// The name of the worktree the stack was created from, among its members.
pub const MAIN_MEMBER: &str = "main";
