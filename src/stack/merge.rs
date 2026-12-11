//! Merging a stack: each repository merges its own branch into its own base,
//! and nothing is removed before all of them have.

use std::path::Path;

use anyhow::{Context, Result, bail};

use super::record::{StackMemberRecord, StackRecord};
use super::rm::{self, Target};
use crate::cmd::Cmd;
use crate::config::MergeStrategy;
use crate::workflow::{self, WorkflowContext};
use crate::{command, git};

/// Metadata key of the squash merge a worktree went through: the commit of its
/// branch, the target's commit after it, and the target. A squash leaves
/// nothing in the history to tell by, and repeating it would fail or undo what
/// was changed since.
const SQUASHED_KEY: &str = "stack-squashed";

pub struct Request<'a> {
    /// Leave the rest of the stack alone.
    pub only: bool,
    pub into: Option<&'a str>,
    pub ignore_uncommitted: bool,
    /// The strategy asked for; each member's config decides otherwise.
    pub rebase: bool,
    pub squash: bool,
    pub keep: bool,
    /// Asked for, and not just the default.
    pub cleanup: bool,
    pub no_verify: bool,
    pub no_hooks: bool,
    pub notification: bool,
}

enum Outcome {
    Merged(String),
    AlreadyMerged(String),
    NothingToMerge(String),
}

pub fn run(record: &StackRecord, named: &StackMemberRecord, request: &Request) -> Result<()> {
    record.ensure_settled()?;
    let members = if request.only {
        vec![named.clone()]
    } else {
        record.live_members().cloned().collect()
    };
    let members = members
        .into_iter()
        .map(|member| {
            let context = member.context(None, None)?;
            Ok((member, context))
        })
        .collect::<Result<Vec<_>>>()?;
    if let Some(into) = request.into {
        check_into(&members, into)?;
    }

    // Without the others, the worktree stays part of the stack.
    let keep = request.keep || (request.only && !request.cleanup);
    let mut failed = Vec::new();
    let mut summary = Vec::new();
    for (member, context) in &members {
        println!("Stack member '{}':", member.name);
        match merge_member(member, context, keep, request) {
            Ok(outcome) => {
                let line = match outcome {
                    Outcome::Merged(target) => format!("✓ {}: merged into '{target}'", member.name),
                    Outcome::AlreadyMerged(target) => {
                        format!("✓ {}: already merged into '{target}'", member.name)
                    }
                    Outcome::NothingToMerge(target) => {
                        format!("✓ {}: nothing to merge into '{target}'", member.name)
                    }
                };
                println!("{line}");
                summary.push(line);
            }
            Err(error) => {
                eprintln!("✗ {error:#}");
                summary.push(format!("✗ {}: not merged, see above", member.name));
                failed.push(member.name.clone());
            }
        }
        println!();
    }

    println!("Stack '{}':", record.feature);
    for line in &summary {
        println!("  {line}");
    }
    if !failed.is_empty() {
        bail!(
            "Not merged: {}. All worktrees are kept. Resolve this and run the command again, \
             it skips what is merged.",
            failed.join(", ")
        );
    }
    if keep {
        println!("Worktrees, windows, and branches kept");
        return Ok(());
    }

    let targets = members
        .iter()
        .map(|(member, _)| {
            let target = Target::of_member(member)?;
            Ok(if request.no_hooks {
                target.without_hooks()
            } else {
                target
            })
        })
        .collect::<Result<Vec<_>>>()?;
    let removed = rm::remove(targets, false, false);
    if !removed.failed.is_empty() {
        let failed: Vec<String> = removed
            .failed
            .iter()
            .map(|(label, error)| format!("{label}: {error}"))
            .collect();
        bail!(
            "Merge completed, but cleanup failed:\n  - {}",
            failed.join("\n  - ")
        );
    }
    Ok(())
}

/// Falling back to another target would put the branch where it was not asked
/// to go.
fn check_into(members: &[(StackMemberRecord, WorkflowContext)], into: &str) -> Result<()> {
    let mut missing = Vec::new();
    for (member, context) in members {
        if !git::local_branch_exists_in(into, Some(&context.execution_dir))? {
            missing.push(member.name.as_str());
        }
    }
    if !missing.is_empty() {
        bail!(
            "Nothing was merged: there is no branch '{into}' in the repository of: {}. \
             Use --only to merge one worktree.",
            missing.join(", ")
        );
    }
    Ok(())
}

fn merge_member(
    member: &StackMemberRecord,
    context: &WorkflowContext,
    keep: bool,
    request: &Request,
) -> Result<Outcome> {
    let repo = Some(context.execution_dir.as_path());
    let Some(branch) = git::worktree_branch_in(&member.worktree, &context.execution_dir)? else {
        bail!(
            "No branch is checked out in '{}'. Finish or abort a rebase there first.",
            member.worktree.display()
        );
    };
    let target = target_branch(&branch, context, request.into)?;

    // `workflow::merge` is called with `keep` and does not check this.
    if !keep && !request.ignore_uncommitted {
        let mut issues = Vec::new();
        if git::has_unstaged_changes(&member.worktree)? {
            issues.push("unstaged changes");
        }
        if git::has_untracked_files(&member.worktree)? {
            issues.push("untracked files (will be lost)");
        }
        if !issues.is_empty() {
            bail!(
                "Worktree '{}' has {}. Please stage or stash them, or use --ignore-uncommitted.",
                member.worktree.display(),
                issues.join(" and ")
            );
        }
    }
    let to_commit = git::has_staged_changes(&member.worktree)? && !request.ignore_uncommitted;
    if !to_commit && branch != target && git::local_branch_exists_in(&target, repo)? {
        if is_squashed(member, &branch, &target, repo)? {
            return Ok(Outcome::AlreadyMerged(target));
        }
        if rev_list_count(&target, &branch, repo)? == 0 {
            return Ok(Outcome::NothingToMerge(target));
        }
    }

    if !request.no_verify && !request.no_hooks {
        command::announce_hooks(&context.config, None, command::HookPhase::PreMerge);
    }
    let (mut rebase, mut squash) = (request.rebase, request.squash);
    if !rebase && !squash {
        match context.config.merge_strategy {
            Some(MergeStrategy::Rebase) => rebase = true,
            Some(MergeStrategy::Squash) => squash = true,
            Some(MergeStrategy::Merge) | None => {}
        }
    }
    let result = workflow::merge(
        &member.handle,
        request.into,
        request.ignore_uncommitted,
        rebase,
        squash,
        true,
        request.no_verify,
        request.no_hooks,
        request.notification,
        context,
    )?;
    if result.had_staged_changes && !request.ignore_uncommitted {
        println!("✓ Committed staged changes");
    }
    let target = result.main_branch;
    if squash {
        let value = format!(
            "{} {} {target}",
            commit_of(&branch, repo)?,
            commit_of(&target, repo)?
        );
        git::set_worktree_meta_in(&member.handle, SQUASHED_KEY, &value, repo)
            .context("Failed to record the squash merge")?;
    }
    Ok(Outcome::Merged(target))
}

/// The branch `workflow::merge` would choose.
fn target_branch(branch: &str, context: &WorkflowContext, into: Option<&str>) -> Result<String> {
    if let Some(into) = into {
        return Ok(into.to_string());
    }
    let repo = Some(context.execution_dir.as_path());
    if let Ok(base) = git::get_branch_base_in(branch, repo)
        && git::local_branch_exists_in(&base, repo)?
    {
        return Ok(base);
    }
    Ok(context.main_branch.clone())
}

/// Whether the branch, as it is, was squashed into the target, and the target
/// was not reset to before that.
fn is_squashed(
    member: &StackMemberRecord,
    branch: &str,
    target: &str,
    repo: Option<&Path>,
) -> Result<bool> {
    let Some(value) = git::get_worktree_meta_in(&member.handle, SQUASHED_KEY, repo) else {
        return Ok(false);
    };
    let mut parts = value.splitn(3, ' ');
    let (Some(source), Some(commit), Some(into)) = (parts.next(), parts.next(), parts.next())
    else {
        return Ok(false);
    };
    if into != target || source != commit_of(branch, repo)? {
        return Ok(false);
    }
    let target_ref = format!("refs/heads/{target}");
    git_in(repo, &["merge-base", "--is-ancestor", commit, &target_ref]).run_as_check()
}

fn rev_list_count(base: &str, branch: &str, repo: Option<&Path>) -> Result<usize> {
    let range = format!("refs/heads/{base}..refs/heads/{branch}");
    git_in(repo, &["rev-list", "--count", &range])
        .run_and_capture_stdout()?
        .trim()
        .parse()
        .context("Unexpected output of git rev-list")
}

fn commit_of(branch: &str, repo: Option<&Path>) -> Result<String> {
    let name = format!("refs/heads/{branch}");
    Ok(git_in(repo, &["rev-parse", "--verify", &name])
        .run_and_capture_stdout()?
        .trim()
        .to_string())
}

fn git_in<'a>(repo: Option<&'a Path>, args: &[&'a str]) -> Cmd<'a> {
    let cmd = Cmd::new("git").args(args);
    match repo {
        Some(path) => cmd.workdir(path),
        None => cmd,
    }
}
