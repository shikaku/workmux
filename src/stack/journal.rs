//! What a stack rename that is under way set out to do.
//!
//! A stack rename changes several repositories, tmux and the agent state, and
//! can stop anywhere in between. Its intent is written into the stack's
//! record before the first change and taken out after the last, so that
//! running the same command again finishes it. Only what cannot be seen
//! later is kept: the names on both sides, and which hooks ran. Where a
//! member is right now is read from the disk and git config.

use std::path::PathBuf;

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};

use super::record::{META_KEY, StackMemberRecord, StackRecord};
use crate::git;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingRename {
    /// What the main worktree is to be called, as workmux normalized it.
    pub new_name: String,
    pub rename_branch: bool,
    /// With `rename_branch`, what the main worktree's branch is to be called:
    /// the new name as it was typed. `None` in the record of a workmux that
    /// called the branch `new_name`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub new_branch: Option<String>,
    pub members: Vec<PendingMember>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingMember {
    /// The member's name in the record.
    pub name: String,
    pub old: PendingNames,
    pub new: PendingNames,
    /// The member's `post_rename` hooks ran through.
    #[serde(default)]
    pub hooks_done: bool,
    /// What the member's names add to the main worktree's, as the first run
    /// found it: a later one cannot take it from names that have changed.
    /// `None` for the main worktree.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub suffix: Option<String>,
}

/// A member's names on one side of the rename.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingNames {
    pub handle: String,
    /// Root of the worktree.
    pub worktree: PathBuf,
    /// Directory of the member's project inside the worktree.
    pub dir: PathBuf,
    /// `None` for a detached HEAD.
    pub branch: Option<String>,
    /// Name of the window or session, without the prefix.
    pub target: String,
}

/// Where a member of an unfinished rename is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Place {
    /// Directory and metadata have the old name.
    Old,
    /// Directory and metadata have the new name.
    New,
    /// Neither: the rename stopped while it moved this member. Says what is
    /// where.
    Between(String),
}

impl PendingRename {
    /// The new name as the command that finishes the rename takes it: with
    /// `--branch` it names the branch too, which keeps what was typed.
    pub fn typed(&self) -> &str {
        match &self.new_branch {
            Some(branch) if self.rename_branch => branch,
            _ => &self.new_name,
        }
    }

    pub fn member(&self, name: &str) -> Option<&PendingMember> {
        self.members.iter().find(|member| member.name == name)
    }
}

impl PendingMember {
    /// Whether the rename changes the member's directory.
    pub fn moves(&self) -> bool {
        self.old.handle != self.new.handle
    }

    /// The side whose directory is there, the new one first.
    pub fn present(&self) -> Option<&PendingNames> {
        [&self.new, &self.old]
            .into_iter()
            .find(|names| names.worktree.exists())
    }

    /// Where the member is, by its directory and by the handle its metadata
    /// names the stack `stack_id` under.
    pub fn place(&self, stack_id: &str) -> Place {
        let Some(present) = self.present() else {
            return Place::Between(format!(
                "neither '{}' nor '{}' exists",
                self.old.worktree.display(),
                self.new.worktree.display()
            ));
        };
        let points_here = |handle: &str| {
            git::get_worktree_meta_in(handle, META_KEY, Some(&present.worktree)).as_deref()
                == Some(stack_id)
        };
        if !self.moves() {
            return if points_here(&self.new.handle) {
                Place::New
            } else {
                Place::Between(format!(
                    "'{}' has no metadata of the stack",
                    self.new.handle
                ))
            };
        }
        let (meta_old, meta_new) = (points_here(&self.old.handle), points_here(&self.new.handle));
        let (dir_old, dir_new) = (self.old.worktree.exists(), self.new.worktree.exists());
        match (dir_old && meta_old, dir_new && meta_new) {
            (true, false) if !meta_new => Place::Old,
            (false, true) if !meta_old => Place::New,
            _ => Place::Between(format!(
                "the directory is at {}, the metadata under {}",
                side(dir_old, dir_new, "the old path", "the new path"),
                side(meta_old, meta_new, "the old name", "the new name"),
            )),
        }
    }
}

fn side(old: bool, new: bool, old_name: &str, new_name: &str) -> String {
    match (old, new) {
        (true, true) => format!("both {old_name} and {new_name}"),
        (true, false) => old_name.to_string(),
        (false, true) => new_name.to_string(),
        (false, false) => "neither".to_string(),
    }
}

impl StackRecord {
    /// The entry of `member` in the unfinished rename, if there is one.
    pub fn pending(&self, member: &StackMemberRecord) -> Option<&PendingMember> {
        self.rename.as_ref()?.member(&member.name)
    }

    /// Make the members say where they are, not where the record last saw
    /// them: an unfinished rename may have moved one without getting to write
    /// it down. Changes nothing on disk.
    pub(super) fn settle(&mut self) {
        let Some(pending) = self.rename.clone() else {
            return;
        };
        for entry in &pending.members {
            let Some(member) = self
                .members
                .iter_mut()
                .find(|member| member.name == entry.name)
            else {
                continue;
            };
            let Some(present) = entry.present() else {
                continue;
            };
            member.handle = present.handle.clone();
            member.worktree = present.worktree.clone();
            member.dir = present.dir.clone();
            if let Ok(branch) = git::get_current_branch_in(&present.worktree)
                && !branch.is_empty()
            {
                member.branch = branch;
            }
        }
    }

    /// The stack whose unfinished rename names the worktree at `worktree` on
    /// either side.
    pub(super) fn renaming(worktree: &std::path::Path) -> Result<Option<Self>> {
        let names = |names: &PendingNames| super::scope::same_path(&names.worktree, worktree);
        Ok(Self::load_all()?.into_iter().find(|record| {
            record.rename.as_ref().is_some_and(|pending| {
                pending
                    .members
                    .iter()
                    .any(|entry| names(&entry.old) || names(&entry.new))
            })
        }))
    }

    /// The command that finishes the unfinished rename, and where to run it.
    pub fn finish_hint(&self) -> Option<String> {
        let pending = self.rename.as_ref()?;
        let entry = pending
            .members
            .iter()
            .find(|entry| entry.present().is_some())?;
        let branch = if pending.rename_branch {
            " --branch"
        } else {
            ""
        };
        Some(format!(
            "'workmux rename {} {}{branch}' in '{}'",
            entry.old.handle,
            pending.typed(),
            entry.present()?.worktree.display()
        ))
    }

    /// Refuse to change a stack with a member that an unfinished rename left
    /// halfway: its directory and its metadata disagree, so a command would
    /// act on the wrong names.
    pub fn ensure_settled(&self) -> Result<()> {
        let Some(pending) = &self.rename else {
            return Ok(());
        };
        let halfway: Vec<String> = pending
            .members
            .iter()
            .filter_map(|entry| match entry.place(&self.id) {
                Place::Between(what) => Some(format!("{}: {what}", entry.name)),
                Place::Old | Place::New => None,
            })
            .collect();
        if halfway.is_empty() {
            return Ok(());
        }
        let hint = self
            .finish_hint()
            .map(|hint| format!("\nFinish it first: run {hint}"))
            .unwrap_or_default();
        bail!(
            "The rename of the stack '{}' to '{}' stopped halfway:\n  {}{hint}",
            self.feature,
            pending.new_name,
            halfway.join("\n  ")
        );
    }
}
