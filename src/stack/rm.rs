//! Removing whole stacks: everything is checked before anything is removed.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};

use super::record::{StackMemberRecord, StackRecord};
use super::scope;
use crate::config::Config;
use crate::git;
use crate::ui::confirm::{ConfirmDefault, confirm};
use crate::workflow::{self, WorkflowContext};

/// A worktree to remove, of whichever repository.
pub struct Target {
    context: WorkflowContext,
    handle: String,
    worktree: PathBuf,
    /// Name of the stack member, if it is one.
    member: Option<String>,
}

/// What removing a worktree would lose.
#[derive(Default)]
pub struct Losses {
    pub uncommitted: bool,
    /// The branch and the base it has unmerged commits on top of.
    pub unmerged: Option<(String, String)>,
}

#[derive(Default)]
pub struct Summary {
    pub removed: usize,
    /// Roots of the worktrees that were removed.
    pub paths: Vec<PathBuf>,
    pub scheduled: usize,
    pub failed: Vec<(String, String)>,
}

/// The worktrees `names` stand for, if any of them is in a stack: that
/// worktree's whole stack, or the worktree itself.
pub fn targets(names: &[String]) -> Result<Option<Vec<Target>>> {
    let cwd = std::env::current_dir().context("Failed to get current directory")?;
    let found = names
        .iter()
        .map(|name| scope::find(name, &cwd))
        .collect::<Result<Vec<_>>>()?;
    if found.iter().all(Option::is_none) {
        return Ok(None);
    }
    let mut targets: Vec<Target> = Vec::new();
    for (name, stack) in names.iter().zip(found) {
        let new = match stack {
            Some((record, _)) => Target::of_stack(&record)?,
            None => {
                let (worktree, _) = git::find_worktree(name).map_err(|error| {
                    error.context(format!(
                        "Worktree '{name}' not found. Use 'workmux list' to see available worktrees."
                    ))
                })?;
                vec![Target::of_worktree(&worktree)?]
            }
        };
        for target in new {
            if !targets.iter().any(|t| t.worktree == target.worktree) {
                targets.push(target);
            }
        }
    }
    Ok(Some(targets))
}

/// Remove `targets` after checking all of them.
pub fn run(targets: Vec<Target>, force: bool, keep_branch: bool) -> Result<()> {
    if !force {
        let mut uncommitted = Vec::new();
        let mut unmerged = Vec::new();
        for target in &targets {
            let losses = target.losses(keep_branch)?;
            if losses.uncommitted {
                uncommitted.push(target.label());
            }
            unmerged.extend(losses.unmerged.map(|loss| (target.label(), loss)));
        }
        if !uncommitted.is_empty() {
            bail!(
                "Nothing was removed. The following worktrees have uncommitted changes:\n  - {}\n\
                 Use --force to remove them anyway, or --only to remove one worktree.",
                uncommitted.join("\n  - ")
            );
        }
        print_list(&targets);
        if !unmerged.is_empty() {
            println!("\nThe following branches have commits not merged into their base:");
            for (label, (branch, base)) in &unmerged {
                println!("  - {branch} (base: {base}) of {label}");
            }
            println!("\nThis will delete the worktrees, tmux windows, and local branches.");
            if !confirm("Are you sure you want to continue?", ConfirmDefault::No)? {
                println!("Aborted.");
                return Ok(());
            }
        }
    } else {
        print_list(&targets);
    }

    let summary = remove(targets, keep_branch, false);
    if summary.failed.is_empty() {
        return Ok(());
    }
    let failed: Vec<String> = summary
        .failed
        .iter()
        .map(|(label, error)| format!("{label}: {error}"))
        .collect();
    Err(anyhow!(
        "Some worktrees could not be removed:\n  - {}",
        failed.join("\n  - ")
    ))
}

/// Remove `targets`, the one whose window the command runs in last. That one
/// stays when another could not be removed: its window shows why.
pub fn remove(mut targets: Vec<Target>, keep_branch: bool, quiet: bool) -> Summary {
    let mut summary = Summary::default();
    let current = targets.iter().position(|target| {
        scope::is_current(&target.context, &target.handle, &target.worktree).unwrap_or(false)
    });
    if let Some(index) = current {
        let target = targets.remove(index);
        targets.push(target);
    }
    for (index, target) in targets.iter().enumerate() {
        if current.is_some() && index + 1 == targets.len() && !summary.failed.is_empty() {
            summary.failed.push((
                target.label(),
                "kept, as the command runs in its window".to_string(),
            ));
            break;
        }
        match target.remove(keep_branch, quiet) {
            Ok(true) => summary.scheduled += 1,
            Ok(false) => {
                summary.removed += 1;
                summary.paths.push(target.worktree.clone());
            }
            Err(error) => summary.failed.push((target.label(), format!("{error:#}"))),
        }
    }
    summary
}

/// The stacks `workmux rm --all` or `--gone` removes. Prints why a stack that
/// may have been expected to go stays.
pub fn plan_bulk(
    stacks: &[StackRecord],
    gone: bool,
    force: bool,
    keep_branch: bool,
) -> Result<Vec<Target>> {
    let mut removable = Vec::new();
    let mut fetched = Vec::new();
    for stack in stacks {
        // One stack that a rename left halfway does not keep the others.
        if let Err(halfway) = stack.ensure_settled() {
            println!("Keeping the stack '{}': {halfway:#}", stack.feature);
            continue;
        }
        let targets = Target::of_stack(stack)?;
        if gone {
            fetch(&targets, &mut fetched)?;
        }
        let kept = kept_because(&targets, gone, force, keep_branch)?;
        match kept {
            None => removable.extend(targets),
            Some(reasons) if reasons.is_empty() => {}
            Some(reasons) => println!(
                "Keeping the stack '{}':\n  - {}",
                stack.feature,
                reasons.join("\n  - ")
            ),
        }
    }
    Ok(removable)
}

/// Why a stack stays; `None` removes it. No reasons: it was never due to go.
fn kept_because(
    targets: &[Target],
    gone: bool,
    force: bool,
    keep_branch: bool,
) -> Result<Option<Vec<String>>> {
    let mut reasons = Vec::new();
    let mut any_gone = false;
    for target in targets {
        let label = target.label();
        let losses = target.losses(keep_branch)?;
        if losses.uncommitted && !force {
            reasons.push(format!("{label} has uncommitted changes"));
        }
        if target.branch()?.is_none() {
            reasons.push(format!("{label} has no branch checked out"));
            continue;
        }
        let unmerged = if !gone {
            losses.unmerged.filter(|_| !force)
        } else {
            match target.upstream()? {
                git::Upstream::Gone => {
                    any_gone = true;
                    None
                }
                git::Upstream::Present => {
                    reasons.push(format!("the upstream branch of {label} still exists"));
                    None
                }
                // Never pushed, so a gone branch elsewhere says nothing about
                // these commits, --force or not.
                git::Upstream::Unset if keep_branch => None,
                git::Upstream::Unset => target.unmerged()?,
            }
        };
        reasons.extend(unmerged.map(|(branch, base)| {
            format!("branch '{branch}' of {label} has commits not merged into '{base}'")
        }));
    }
    if gone && !any_gone {
        return Ok(Some(Vec::new()));
    }
    Ok((!reasons.is_empty()).then_some(reasons))
}

/// Update what the members' repositories know of their upstream branches. The
/// repository the command runs in was fetched already.
fn fetch(targets: &[Target], fetched: &mut Vec<PathBuf>) -> Result<()> {
    if fetched.is_empty() {
        fetched.push(git::get_git_common_dir_in(None)?);
    }
    for target in targets {
        let repo = &target.context.git_common_dir;
        if fetched.iter().any(|done| scope::same_path(done, repo))
            || target.upstream()? == git::Upstream::Unset
        {
            continue;
        }
        git::fetch_prune_in(Some(&target.context.execution_dir))
            .with_context(|| format!("Failed to fetch for {}", target.label()))?;
        fetched.push(repo.clone());
    }
    Ok(())
}

impl Target {
    pub fn of_member(member: &StackMemberRecord) -> Result<Self> {
        Ok(Self {
            context: member.context(None, None)?,
            handle: member.handle.clone(),
            worktree: member.worktree.clone(),
            member: Some(member.name.clone()),
        })
    }

    pub fn of_stack(record: &StackRecord) -> Result<Vec<Self>> {
        record.ensure_settled()?;
        record.live_members().map(Self::of_member).collect()
    }

    /// A worktree outside stacks, with the config of the current directory.
    pub fn of_worktree(worktree: &Path) -> Result<Self> {
        Ok(Self {
            context: scope::repository_context(worktree, Config::load(None)?, None)?,
            handle: scope::handle_of(worktree)?,
            worktree: worktree.to_path_buf(),
            member: None,
        })
    }

    pub(super) fn worktree(&self) -> &Path {
        &self.worktree
    }

    pub(super) fn main_worktree_root(&self) -> &Path {
        &self.context.main_worktree_root
    }

    pub fn label(&self) -> String {
        let repo = self
            .context
            .main_worktree_root
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        match &self.member {
            Some(member) => format!("{repo}/{} (stack member '{member}')", self.handle),
            None => format!("{repo}/{}", self.handle),
        }
    }

    /// Leave `pre_remove` out.
    pub fn without_hooks(mut self) -> Self {
        self.context.config.pre_remove = None;
        self
    }

    /// The branch checked out in the worktree; `None` for a detached HEAD.
    pub(super) fn branch(&self) -> Result<Option<String>> {
        git::worktree_branch_in(&self.worktree, &self.context.execution_dir)
    }

    fn losses(&self, keep_branch: bool) -> Result<Losses> {
        let confirm = self.context.config.confirm_unmerged_removal.unwrap_or(true);
        Ok(Losses {
            uncommitted: git::has_uncommitted_changes(&self.worktree)?,
            unmerged: if confirm && !keep_branch {
                self.unmerged()?
            } else {
                None
            },
        })
    }

    /// The branch and its base, if it has commits the base does not.
    pub(super) fn unmerged(&self) -> Result<Option<(String, String)>> {
        let Some(branch) = self.branch()? else {
            return Ok(None);
        };
        let workdir = Some(self.context.execution_dir.as_path());
        let base = git::get_branch_base_in(&branch, workdir)
            .unwrap_or_else(|_| self.context.main_branch.clone());
        let base_commit = git::get_merge_base_in(workdir, &base)
            .or_else(|_| git::get_merge_base_in(workdir, &self.context.main_branch))
            .context("Cannot establish whether the branch is merged")?;
        let unmerged = git::get_unmerged_branches_in(workdir, &base_commit)?;
        Ok(unmerged.contains(&branch).then_some((branch, base)))
    }

    pub(super) fn upstream(&self) -> Result<git::Upstream> {
        match self.branch()? {
            Some(branch) => git::branch_upstream_in(&branch, Some(&self.context.execution_dir)),
            None => Ok(git::Upstream::Unset),
        }
    }

    /// Returns whether the removal was only scheduled.
    fn remove(&self, keep_branch: bool, quiet: bool) -> Result<bool> {
        if quiet {
            let result = workflow::remove_quiet(&self.handle, true, keep_branch, &self.context)?;
            return Ok(result.cleanup_scheduled);
        }
        crate::command::announce_hooks(
            &self.context.config,
            None,
            crate::command::HookPhase::PreRemove,
        );
        let result = workflow::remove(&self.handle, true, keep_branch, &self.context)?;
        if !result.cleanup_scheduled {
            match result.branch_removed.as_deref() {
                Some(branch) if keep_branch => {
                    println!("✓ Removed {} (branch '{branch}' kept)", self.label());
                }
                Some(branch) => println!("✓ Removed {} and branch '{branch}'", self.label()),
                None => println!("✓ Removed {}", self.label()),
            }
        }
        crate::command::sidebar::request_refresh_for(self.context.mux.as_ref());
        Ok(result.cleanup_scheduled)
    }
}

fn print_list(targets: &[Target]) {
    println!("Removing {} worktree(s):", targets.len());
    for target in targets {
        println!("  - {}", target.label());
    }
}
