//! Stacks: worktrees of several repositories that make up one feature.
//!
//! A project lists its members in the `stack` section of its `.workmux.yaml`,
//! and `workmux add` there creates a worktree per member next to its own. The
//! rest of the code base only makes short calls into this module.

pub mod add;
pub mod close;
mod config;
pub mod dashboard;
pub mod merge;
pub mod open;
pub mod rebase;
mod record;
pub mod rename;
pub mod resurrect;
pub mod rm;
mod scope;
pub mod select;
pub mod sidebar;

pub use config::StackConfig;
pub use record::{StackMemberRecord, StackRecord};
pub use scope::{find, find_by_path};

/// The name of the worktree the stack was created from, among its members.
pub const MAIN_MEMBER: &str = "main";
