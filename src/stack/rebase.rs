//! Rebasing a stack: each repository rebases its own branch onto its own
//! base, and a failure in one does not stop the others.

use std::path::Path;

use anyhow::{Context, Result, bail};

use super::record::{StackMemberRecord, StackRecord};
use crate::cmd::Cmd;
use crate::git;
use crate::workflow::WorkflowContext;

enum Outcome {
    Rebased(String),
    UpToDate(String),
}

pub fn run(record: &StackRecord) -> Result<()> {
    record.ensure_settled()?;
    let mut failed = Vec::new();
    let mut summary = Vec::new();
    for member in record.live_members() {
        println!("Stack member '{}':", member.name);
        let outcome = member
            .context(None, None)
            .and_then(|context| rebase_member(member, &context));
        match outcome {
            Ok(Outcome::Rebased(base)) => {
                let line = format!("✓ {}: rebased onto '{base}'", member.name);
                println!("{line}");
                summary.push(line);
            }
            Ok(Outcome::UpToDate(base)) => {
                let line = format!("✓ {}: already on '{base}'", member.name);
                println!("{line}");
                summary.push(line);
            }
            Err(error) => {
                eprintln!("✗ {error:#}");
                summary.push(format!("✗ {}: not rebased, see above", member.name));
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
            "Not rebased: {}. Resolve this and run the command again, \
             it skips what is rebased.",
            failed.join(", ")
        );
    }
    Ok(())
}

fn rebase_member(member: &StackMemberRecord, context: &WorkflowContext) -> Result<Outcome> {
    let worktree = member.worktree.as_path();
    if rebase_in_progress(worktree)? {
        bail!(
            "A rebase is in progress in '{}'. Finish it with 'git rebase --continue' \
             or cancel it with 'git rebase --abort'.",
            worktree.display()
        );
    }
    let branch = git::get_current_branch_in(worktree)
        .with_context(|| format!("No branch in '{}'", worktree.display()))?;
    let base = match git::get_branch_base_in(&branch, Some(worktree)) {
        Ok(base) if git::local_branch_exists_in(&base, Some(worktree))? => base,
        _ => context.main_branch.clone(),
    };
    if branch == base {
        bail!("Cannot rebase branch '{branch}' onto itself.");
    }
    if !git::local_branch_exists_in(&base, Some(worktree))? {
        bail!("Base branch '{base}' does not exist");
    }
    if is_ancestor(worktree, &base)? {
        return Ok(Outcome::UpToDate(base));
    }

    println!("Rebasing '{branch}' onto '{base}'...");
    if let Err(error) = git::rebase_branch_onto_base(worktree, &base) {
        if rebase_in_progress(worktree)? {
            bail!(
                "Rebase stopped on a conflict. Resolve it in '{}', run \
                 'git rebase --continue' there (or 'git rebase --abort' to cancel).",
                worktree.display()
            );
        }
        return Err(error);
    }
    Ok(Outcome::Rebased(base))
}

/// Whether `base` is already in the history of the worktree's branch.
fn is_ancestor(worktree: &Path, base: &str) -> Result<bool> {
    Cmd::new("git")
        .workdir(worktree)
        .args(&["merge-base", "--is-ancestor", base, "HEAD"])
        .run_as_check()
}

fn rebase_in_progress(worktree: &Path) -> Result<bool> {
    for state in ["rebase-merge", "rebase-apply"] {
        let path = Cmd::new("git")
            .workdir(worktree)
            .args(&["rev-parse", "--path-format=absolute", "--git-path", state])
            .run_and_capture_stdout()?;
        if Path::new(&path).is_dir() {
            return Ok(true);
        }
    }
    Ok(false)
}
