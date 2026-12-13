use anyhow::{Context, Result, anyhow, bail};

use crate::agent_error::{AgentError, AgentErrorKind};
use crate::cmd::ShellOutput;
use crate::config;
use crate::git;
use crate::multiplexer::{create_backend, detect_backend};
use crate::workflow::WorkflowContext;
use crate::workflow::rename::{self as workflow, MuxPlan, RenamePlan, RenameReport, Step};

pub fn run(names: Vec<String>, rename_branch: bool, dry_run: bool, json: bool) -> Result<()> {
    // Capture the caller's CWD before any chdir operations, so we can warn
    // accurately at the end if it's rooted inside the worktree being moved.
    let original_cwd = std::env::current_dir().ok();

    let (old_name, new_name) = match names.as_slice() {
        [new] => {
            let current = current_worktree()?;
            // Run again in the worktree it moved, it is the rename left there.
            let old = workflow::renamed_from(&current, new, rename_branch).unwrap_or(current);
            (old, new.clone())
        }
        [old, new] => (old.clone(), new.clone()),
        _ => return Err(anyhow!("Expected 1 or 2 positional arguments")),
    };

    if let Some((record, named)) = crate::stack::rename::find(&old_name, &std::env::current_dir()?)?
    {
        let request = crate::stack::rename::Request {
            new_name: &new_name,
            rename_branch,
            dry_run,
            json,
        };
        return crate::stack::rename::run(record, &named, &request);
    }

    let config = config::Config::load(None)?;
    let mux = create_backend(detect_backend());
    let context = WorkflowContext::new(config, mux, None)?;

    let plan = workflow::plan(&old_name, &new_name, rename_branch, &context)?;
    if dry_run {
        if json {
            println!("{}", serde_json::to_string_pretty(&plan)?);
        } else {
            print_plan(&plan);
        }
        if !plan.problems.is_empty() {
            bail!(
                "Cannot rename '{}':\n  {}",
                plan.old.handle,
                plan.problems.join("\n  ")
            );
        }
        return Ok(());
    }

    // A script reads why from the same place as with --dry-run.
    if json && !plan.problems.is_empty() {
        println!("{}", serde_json::to_string_pretty(&plan)?);
    }

    // Hook output must not mix with the JSON on stdout.
    let hook_output = if json {
        ShellOutput::RedirectToStderr
    } else {
        ShellOutput::Inherit
    };
    let report = workflow::apply(plan, &context, hook_output)?;
    if json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        print_report(&report);
    }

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
        // With --branch the name is the branch's too, so it is repeated as
        // it was typed: its slug would rename the branch once more.
        let (again, branch) = if rename_branch {
            (new_name.as_str(), " --branch")
        } else {
            (report.plan.new.handle.as_str(), "")
        };
        return Err(AgentError::error(
            AgentErrorKind::RenameIncomplete,
            format!(
                "'{}' was renamed to '{}' only in part (failed: {}). Run \
                 'workmux rename {} {again}{branch}' again to finish.",
                report.plan.old.handle,
                report.plan.new.handle,
                steps.join(", "),
                report.plan.old.handle,
            ),
        ));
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

pub(crate) fn print_plan(plan: &RenamePlan) {
    if plan.resumed && plan.old.handle == plan.new.handle {
        println!(
            "Would finish renaming the branch of '{}' (it is renamed already)",
            plan.new.handle
        );
    } else if plan.resumed {
        println!(
            "Would finish renaming '{}' -> '{}' (the directory has moved already)",
            plan.old.handle, plan.new.handle
        );
    } else {
        println!(
            "Would rename worktree '{}' -> '{}'",
            plan.old.handle, plan.new.handle
        );
    }
    println!(
        "  path:   {} -> {}",
        plan.old.path.display(),
        plan.new.path.display()
    );
    match (&plan.old.branch, &plan.new.branch) {
        (Some(old), Some(new)) if old != new => println!("  branch: {old} -> {new}"),
        (Some(branch), _) => println!("  branch: {branch} (kept)"),
        (None, _) => println!("  branch: (detached HEAD)"),
    }
    match &plan.mux {
        None => {}
        Some(MuxPlan::Session {
            name,
            new_name,
            exists,
        }) => {
            let open = if *exists { "" } else { " (not open)" };
            println!("  tmux session: {name} -> {new_name}{open}");
        }
        Some(MuxPlan::Window { windows }) => {
            if windows.is_empty() {
                println!("  tmux windows: none open");
            }
            for window in windows {
                let id = window.id.as_deref().unwrap_or("?");
                if window.name == window.new_name {
                    println!("  tmux window {id}: {} (kept)", window.name);
                } else {
                    println!("  tmux window {id}: {} -> {}", window.name, window.new_name);
                }
            }
        }
    }
    if !plan.problems.is_empty() {
        println!("Problems:");
        for problem in &plan.problems {
            println!("  - {problem}");
        }
    }
}

fn print_report(report: &RenameReport) {
    let plan = &report.plan;
    let steps = &report.steps;
    if plan.resumed && plan.old.handle == plan.new.handle {
        println!(
            "Finishing the rename of the branch of '{}'",
            plan.new.handle
        );
    } else if plan.resumed {
        println!(
            "Finishing the rename of '{}' -> '{}'",
            plan.old.handle, plan.new.handle
        );
    }
    if steps.worktree == Step::Done && !plan.resumed {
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
    if steps.hook == Step::Done {
        println!("✓ Ran post_rename hooks");
    }
    let steps_done = [
        &steps.branch,
        &steps.worktree,
        &steps.mux,
        &steps.agent_state,
        &steps.hook,
    ];
    if plan.resumed && !steps_done.contains(&&Step::Done) && report.failures().is_empty() {
        println!("Nothing left to do");
    }
    for (step, error) in report.failures() {
        eprintln!("✗ {step}: {error}");
    }
}
