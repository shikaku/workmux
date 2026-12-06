//! Finding stacks and their members by name.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};
use serde::Serialize;

use super::record::{StackMemberRecord, StackRecord};
use super::scope::{find, find_by_path, same_path};
use crate::git;
use crate::util::canon_or_self;
use crate::workflow::find_worktree_root;

/// The worktree the command runs in and its stack.
pub fn current() -> Result<Option<(StackRecord, StackMemberRecord)>> {
    let cwd = std::env::current_dir().context("Failed to get current directory")?;
    match find_worktree_root(&cwd) {
        Some(root) => find_by_path(&root),
        None => Ok(None),
    }
}

/// The stack of the current worktree, or the one `feature` names: a feature,
/// or `project:feature`.
pub fn stack(feature: Option<&str>) -> Result<StackRecord> {
    match feature {
        Some(feature) => by_feature(feature),
        None => current()?.map(|(record, _)| record).ok_or_else(|| {
            anyhow!("This directory is not part of a stack; name one with --stack <feature>")
        }),
    }
}

/// The stack `name` stands for: a worktree of this repository, or a feature.
pub fn stack_of_name(name: &str) -> Result<StackRecord> {
    let cwd = std::env::current_dir().context("Failed to get current directory")?;
    match find(name, &cwd)? {
        Some((record, _)) => Ok(record),
        None => by_feature(name),
    }
}

/// All stacks that have worktrees, by feature and project.
pub fn all() -> Result<Vec<StackRecord>> {
    let mut stacks: Vec<StackRecord> = StackRecord::load_all()?
        .into_iter()
        .filter(|stack| stack.live_members().next().is_some())
        .collect();
    stacks.sort_by(|a, b| (&a.feature, &a.project).cmp(&(&b.feature, &b.project)));
    Ok(stacks)
}

fn by_feature(selector: &str) -> Result<StackRecord> {
    let stacks = all()?;
    let mut found: Vec<&StackRecord> = stacks
        .iter()
        .filter(|stack| matches(stack, selector))
        .collect();
    match found.len() {
        1 => Ok(found.remove(0).clone()),
        0 if stacks.is_empty() => bail!("No stack '{selector}': there are no stacks"),
        0 => bail!("No stack '{selector}'. Stacks:\n  {}", describe(&stacks)),
        _ => bail!(
            "Several stacks match '{selector}', name one as <project>:<feature>:\n  {}",
            describe(found)
        ),
    }
}

/// A branch name has no colon, so the project is told apart by it.
fn matches(stack: &StackRecord, selector: &str) -> bool {
    let is_feature = |name: &str| {
        stack.feature == name
            || stack
                .members
                .iter()
                .any(|member| member.is_main() && member.handle == name)
    };
    match selector.split_once(':') {
        Some((project, feature)) => stack.project == project && is_feature(feature),
        None => is_feature(selector),
    }
}

fn describe<'a>(stacks: impl IntoIterator<Item = &'a StackRecord>) -> String {
    stacks
        .into_iter()
        .map(|stack| format!("{}:{}", stack.project, stack.feature))
        .collect::<Vec<_>>()
        .join("\n  ")
}

impl StackRecord {
    /// The member `name`, whose worktree exists; the main one goes by the
    /// project's name.
    pub fn member(&self, name: &str) -> Result<&StackMemberRecord> {
        let mut found = self.live_members().filter(|member| member.name == name);
        match (found.next(), found.next()) {
            (Some(member), None) => Ok(member),
            (Some(_), Some(_)) => bail!(
                "The stack '{}' has more than one member named '{name}': the project and a \
                 member of its config; rename that member",
                self.feature
            ),
            (None, _) => {
                let names: Vec<&str> = self.live_members().map(|m| m.name.as_str()).collect();
                bail!(
                    "The stack '{}' has no member '{name}' (members: {})",
                    self.feature,
                    names.join(", ")
                )
            }
        }
    }

    /// Whether the command runs in the worktree of `member`.
    pub fn is_here(member: &StackMemberRecord) -> bool {
        std::env::current_dir()
            .ok()
            .and_then(|cwd| find_worktree_root(&cwd))
            .is_some_and(|root| same_path(&root, &member.worktree))
    }
}

/// A worktree's place in its stack.
#[derive(Debug, Clone, Serialize)]
pub struct Place {
    pub id: String,
    pub project: String,
    pub feature: String,
    pub member: String,
}

impl Place {
    pub fn label(&self) -> String {
        format!("{}:{}", self.feature, self.member)
    }
}

/// The places of the worktrees of the repository at `root`, by canonical path.
pub fn places(root: &Path) -> HashMap<PathBuf, Place> {
    let mut places = HashMap::new();
    for (handle, id) in git::get_all_worktree_meta_key_in(Some(root), super::record::META_KEY) {
        let Ok(Some(record)) = StackRecord::load(&id) else {
            continue;
        };
        for member in &record.members {
            if member.handle != handle {
                continue;
            }
            let worktree = canon_or_self(&member.worktree);
            if git::get_main_worktree_root_in(Some(&worktree))
                .is_ok_and(|repo| same_path(&repo, root))
            {
                places.insert(
                    worktree,
                    Place {
                        id: record.id.clone(),
                        project: record.project.clone(),
                        feature: record.feature.clone(),
                        member: member.name.clone(),
                    },
                );
            }
        }
    }
    places
}
