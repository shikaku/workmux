//! What a created stack consists of.
//!
//! The members are listed in a state file, and each worktree's git metadata
//! holds the stack's id. The metadata goes with the worktree however it is
//! removed, so a member counts only while its worktree points back here.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::git;

const META_KEY: &str = "stack";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StackMemberRecord {
    pub name: String,
    pub handle: String,
    pub branch: String,
    /// Root of the worktree.
    pub worktree: PathBuf,
    /// Directory of the member's project inside the worktree.
    pub dir: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StackRecord {
    pub id: String,
    /// Name of the project the stack was created from.
    pub project: String,
    /// The branch of the main worktree.
    pub feature: String,
    /// The main worktree first, then the members in the order of the config.
    pub members: Vec<StackMemberRecord>,
}

impl StackRecord {
    pub fn new(
        project: String,
        feature: String,
        main_handle: &str,
        members: Vec<StackMemberRecord>,
    ) -> Result<Self> {
        let mut bytes = [0_u8; 4];
        getrandom::fill(&mut bytes).context("Failed to generate a stack id")?;
        let nonce: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
        Ok(Self {
            id: format!("{main_handle}-{nonce}"),
            project,
            feature,
            members,
        })
    }

    /// The stack of the worktree `handle` of the repository at `workdir`.
    pub fn of_worktree(handle: &str, workdir: &Path) -> Result<Option<Self>> {
        match git::get_worktree_meta_in(handle, META_KEY, Some(workdir)) {
            Some(id) => Self::load(&id),
            None => Ok(None),
        }
    }

    /// The members whose worktrees are still there and still in this stack.
    pub fn live_members(&self) -> impl Iterator<Item = &StackMemberRecord> {
        self.members.iter().filter(|member| {
            member.worktree.exists()
                && git::get_worktree_meta_in(&member.handle, META_KEY, Some(&member.worktree))
                    .as_deref()
                    == Some(self.id.as_str())
        })
    }

    /// Write the state file, then point the worktrees at it.
    pub fn save(&self) -> Result<()> {
        let path = state_path(&self.id)?;
        let dir = path.parent().context("Stack state has no directory")?;
        std::fs::create_dir_all(dir)
            .with_context(|| format!("Failed to create '{}'", dir.display()))?;
        let mut file = tempfile::NamedTempFile::new_in(dir)
            .with_context(|| format!("Failed to write to '{}'", dir.display()))?;
        serde_json::to_writer_pretty(&mut file, self)?;
        file.persist(&path)
            .with_context(|| format!("Failed to write '{}'", path.display()))?;
        for member in &self.members {
            git::set_worktree_meta_in(&member.handle, META_KEY, &self.id, Some(&member.worktree))?;
        }
        Ok(())
    }

    fn load(id: &str) -> Result<Option<Self>> {
        let path = state_path(id)?;
        let json = match std::fs::read(&path) {
            Ok(json) => json,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => {
                return Err(error).with_context(|| format!("Failed to read '{}'", path.display()));
            }
        };
        serde_json::from_slice(&json)
            .with_context(|| format!("Failed to parse '{}'", path.display()))
            .map(Some)
    }
}

fn state_path(id: &str) -> Result<PathBuf> {
    Ok(crate::xdg::state_dir()?
        .join("stacks")
        .join(format!("{id}.json")))
}
