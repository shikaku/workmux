use anyhow::{Context, Result, anyhow, bail};

use crate::config;
use crate::git;
use crate::multiplexer::{create_backend, detect_backend};
use crate::workflow::WorkflowContext;
use crate::workflow::rename::{self as workflow, RenameReport, Step};

pub fn run(names: Vec<String>, rename_branch: bool) -> Result<()> {
    // Capture the caller's CWD before any chdir operations, so we can warn
    // accurately at the end if it's rooted inside the worktree being moved.
    let original_cwd = std::env::current_dir().ok();

    let (old_name, new_name) = match names.as_slice() {
        [new] => (current_worktree()?, new.clone()),
        [old, new] => (old.clone(), new.clone()),
        _ => return Err(anyhow!("Expected 1 or 2 positional arguments")),
    };

    let config = config::Config::load(None)?;
    let mux = create_backend(detect_backend());
    let context = WorkflowContext::new(config, mux, None)?;

    let plan = workflow::plan(&old_name, &new_name, rename_branch, &context)?;
    let report = workflow::apply(plan, &context)?;
    print_report(&report);

    // Warn if the caller's shell is still rooted inside the old (now moved) path.
    if report.steps.worktree == Step::Done
        && let Some(cwd) = original_cwd
        && cwd.starts_with(&report.plan.old.path)
    {
        eprintln!(
            "\nNote: your shell's working directory is stale. Run \
             'cd {}' (or 'cd .') to refresh.",
            report.plan.new.path.display()
        );
    }

    let failures = report.failures();
    if !failures.is_empty() {
        let steps: Vec<&str> = failures.iter().map(|(step, _)| *step).collect();
        bail!(
            "'{}' was renamed to '{}' only in part (failed: {})",
            report.plan.old.handle,
            report.plan.new.handle,
            steps.join(", "),
        );
    }
    Ok(())
}

/// The handle of the worktree the current directory is in.
fn current_worktree() -> Result<String> {
    let root = git::get_repo_root()
        .context("Not inside a worktree: pass the worktree's current name as the first argument")?;
    root.file_name()
        .and_then(|name| name.to_str())
        .map(str::to_string)
        .ok_or_else(|| anyhow!("Could not derive handle from {}", root.display()))
}

fn print_report(report: &RenameReport) {
    let plan = &report.plan;
    let steps = &report.steps;
    if steps.worktree == Step::Done {
        println!(
            "✓ Renamed worktree '{}' -> '{}'",
            plan.old.handle, plan.new.handle
        );
    }
    if steps.branch == Step::Done
        && let (Some(old), Some(new)) = (&plan.old.branch, &plan.new.branch)
    {
        println!("✓ Renamed branch '{old}' -> '{new}'");
    }
    if report.tmux_renamed > 0 {
        let noun = if report.tmux_renamed == 1 {
            "target"
        } else {
            "targets"
        };
        println!("✓ Renamed {} tmux {}", report.tmux_renamed, noun);
    }
    if report.agents_migrated > 0 {
        let noun = if report.agents_migrated == 1 {
            "file"
        } else {
            "files"
        };
        println!("✓ Updated {} agent state {}", report.agents_migrated, noun);
    }
    for (step, error) in report.failures() {
        eprintln!("✗ {step}: {error}");
    }
}
