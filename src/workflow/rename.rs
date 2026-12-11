//! Renaming one worktree.
//!
//! Everything is checked before anything changes. The branch is renamed
//! before the directory moves, so a failure up to the move takes everything
//! back. The steps after the move (the tmux target, agent state, the
//! `post_rename` hooks) work from what is there to be seen, so running the
//! same rename again finishes one that stopped halfway. The moved worktree's
//! metadata says what it was called (`renamed-from`), which is how a later
//! run tells an unfinished rename from a worktree that only has the new name.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};
use regex::Regex;
use serde::Serialize;
use tracing::{info, warn};

use crate::cmd::{self, ShellOutput};
use crate::config::MuxMode;
use crate::multiplexer::util::prefixed;
use crate::multiplexer::{OwnedWindowTarget, WindowTarget, adoption_targets};
use crate::state::StateStore;
use crate::util::canon_or_self;
use crate::{git, naming};

use super::context::WorkflowContext;

/// Metadata keys with the handle and the branch a worktree had before its
/// last rename.
const RENAMED_FROM: &str = "renamed-from";
const RENAMED_FROM_BRANCH: &str = "renamed-from-branch";

/// A worktree's names on one side of the rename.
#[derive(Debug, Clone, Serialize)]
pub struct Names {
    pub handle: String,
    pub path: PathBuf,
    /// `None` for a detached HEAD.
    pub branch: Option<String>,
}

/// A window of the worktree and the name it gets.
#[derive(Debug, Clone, Serialize)]
pub struct WindowPlan {
    pub id: Option<String>,
    pub session: Option<String>,
    pub name: String,
    pub new_name: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum MuxPlan {
    Window {
        windows: Vec<WindowPlan>,
    },
    Session {
        name: String,
        new_name: String,
        exists: bool,
    },
}

/// What a rename would do, found before anything changes.
#[derive(Debug, Clone, Serialize)]
pub struct RenamePlan {
    pub old: Names,
    pub new: Names,
    /// The directory was moved by an earlier rename that stopped halfway;
    /// this one finishes it.
    pub resumed: bool,
    /// `None` when workmux opens no tmux target for the worktree, or tmux is
    /// not running.
    pub mux: Option<MuxPlan>,
    /// Why the rename cannot be done. Nothing changes while there are any.
    pub problems: Vec<String>,
    #[serde(skip)]
    inner: Internal,
}

#[derive(Debug, Clone, Default)]
struct Internal {
    rename_branch: bool,
    /// The canonical path before the move, which agent state is keyed by.
    old_canonical: PathBuf,
    /// The branch to rename, from and to.
    branch: Option<(String, String)>,
    /// The stored target name to update: metadata key and new value.
    target_meta: Option<(&'static str, String)>,
    /// Prefixed names of the tmux target before and after.
    old_full: String,
    new_full: String,
    /// Windows without a token, taken over before they are renamed: window
    /// id and whether it is the primary one.
    adopt: Vec<(String, bool)>,
}

/// The outcome of one step of a rename.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum Step {
    Done,
    /// An earlier run did it.
    Already,
    /// There was nothing to do.
    Skipped,
    Failed {
        error: String,
    },
}

impl Step {
    fn failed(error: &anyhow::Error) -> Self {
        Self::Failed {
            error: format!("{error:#}"),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Steps {
    pub branch: Step,
    pub worktree: Step,
    pub mux: Step,
    pub agent_state: Step,
    pub hook: Step,
}

impl Default for Steps {
    fn default() -> Self {
        Self {
            branch: Step::Skipped,
            worktree: Step::Skipped,
            mux: Step::Skipped,
            agent_state: Step::Skipped,
            hook: Step::Skipped,
        }
    }
}

/// What a rename did.
#[derive(Debug, Clone, Serialize)]
pub struct RenameReport {
    #[serde(flatten)]
    pub plan: RenamePlan,
    pub steps: Steps,
    /// tmux windows and sessions renamed.
    pub tmux_renamed: usize,
    /// Agent state files updated.
    pub agents_migrated: usize,
}

impl RenameReport {
    /// The steps that failed, by name, with their errors.
    pub fn failures(&self) -> Vec<(&'static str, &str)> {
        let steps = &self.steps;
        [
            ("branch", &steps.branch),
            ("worktree", &steps.worktree),
            ("mux", &steps.mux),
            ("agent_state", &steps.agent_state),
            ("hook", &steps.hook),
        ]
        .into_iter()
        .filter_map(|(name, step)| match step {
            Step::Failed { error } => Some((name, error.as_str())),
            _ => None,
        })
        .collect()
    }
}

/// Find out what renaming `user_target` (a handle or a branch) to `new_name`
/// would do. Changes nothing.
///
/// When `user_target` is no worktree any more and the worktree `new_name`
/// was renamed from it, an earlier rename may have stopped halfway: the plan
/// finishes it.
pub fn plan(
    user_target: &str,
    new_name: &str,
    rename_branch: bool,
    context: &WorkflowContext,
) -> Result<RenamePlan> {
    if context.jj {
        bail!(
            "Renaming is not supported in jj repositories, where workmux identifies a \
             workspace by its name, path and bookmark."
        );
    }
    // The current directory may be the worktree that moved.
    context.chdir_to_main_worktree()?;

    // Treat new_name as an explicit handle, as `add --name` does: the prefix
    // is bypassed, slugify still runs to keep it filesystem and tmux safe.
    let new_handle = naming::derive_target_name(new_name)?;
    let worktrees = git::list_worktrees()?;
    let by_handle = |handle: &str| {
        worktrees
            .iter()
            .find(|(path, _)| path.file_name().is_some_and(|name| name == handle))
    };
    let by_branch = |branch: &str| worktrees.iter().find(|(_, other)| other == branch);

    let (current_path, current_branch, old_handle, resumed) = if let Some((path, branch)) =
        by_handle(user_target)
    {
        (path.clone(), branch.clone(), user_target.to_string(), false)
    } else if let Some((path, branch)) = by_handle(&new_handle).filter(|(path, _)| {
        git::get_worktree_meta_in(&new_handle, RENAMED_FROM, None).as_deref() == Some(user_target)
            && !path.with_file_name(user_target).exists()
    }) {
        (path.clone(), branch.clone(), user_target.to_string(), true)
    } else if let Some((path, branch)) = by_branch(user_target) {
        let handle = path
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| {
                anyhow!(
                    "Could not derive handle from worktree path: {}",
                    path.display()
                )
            })?
            .to_string();
        (path.clone(), branch.clone(), handle, false)
    } else {
        bail!(
            "Worktree '{}' not found. Use 'workmux list' to see available worktrees.",
            user_target
        );
    };

    if current_path == context.main_worktree_root {
        bail!("Cannot rename the main worktree");
    }

    let branch = (current_branch != "(detached)").then_some(current_branch);
    let (old_path, new_path) = if resumed {
        (
            current_path.with_file_name(&old_handle),
            current_path.clone(),
        )
    } else {
        (
            current_path.clone(),
            current_path.with_file_name(&new_handle),
        )
    };
    let moves = !resumed && old_handle != new_handle;
    let branch_rename = match &branch {
        Some(branch) if rename_branch && branch != &new_handle => {
            Some((branch.clone(), new_handle.clone()))
        }
        _ => None,
    };
    let detached_branch = rename_branch && branch.is_none();
    if !resumed && !moves && branch_rename.is_none() && !detached_branch {
        bail!(
            "Nothing to rename: new name '{}' matches current handle",
            new_handle
        );
    }

    let mut problems = Vec::new();
    if detached_branch {
        problems.push(
            "the worktree is on a detached HEAD, so --branch has no branch to rename \
             (omit --branch to rename only the worktree)"
                .to_string(),
        );
    }
    if moves {
        if let Some(reason) = git::worktree_move_blocker(&old_path)? {
            problems.push(reason);
        }
        if new_path.exists() {
            problems.push(format!("'{}' already exists", new_path.display()));
        }
        if let Some((path, _)) = by_handle(&new_handle)
            && path != &new_path
        {
            problems.push(format!(
                "another worktree is named '{}': {}",
                new_handle,
                path.display()
            ));
        }
        if git::worktree_meta_present(&new_handle) {
            problems.push(format!(
                "git config already holds workmux metadata for '{new_handle}' \
                 (remove it with 'git config --local --remove-section workmux.worktree.{new_handle}')"
            ));
        }
    }
    if let Some((_, new)) = &branch_rename
        && let Some(reason) = git::branch_name_conflict(new)?
    {
        problems.push(reason);
    }

    let old_canonical = if resumed {
        let parent = current_path
            .parent()
            .ok_or_else(|| anyhow!("Cannot determine parent directory of worktree"))?;
        canon_or_self(parent).join(&old_handle)
    } else {
        canon_or_self(&old_path)
    };
    let mut inner = Internal {
        rename_branch,
        old_canonical,
        branch: branch_rename,
        ..Internal::default()
    };
    let meta_handle = if resumed { &new_handle } else { &old_handle };
    let mux = plan_mux(
        context,
        meta_handle,
        &old_handle,
        &new_handle,
        &current_path,
        resumed,
        &mut inner,
        &mut problems,
    )?;

    // A finished rename knows the branch from before it.
    let branch_before = resumed
        .then(|| git::get_worktree_meta_in(&new_handle, RENAMED_FROM_BRANCH, None))
        .flatten()
        .or_else(|| {
            inner
                .branch
                .as_ref()
                .map(|(old, _)| old.clone())
                .or_else(|| branch.clone())
        });
    let new_branch = if rename_branch && branch.is_some() {
        Some(new_handle.clone())
    } else {
        branch.clone()
    };
    Ok(RenamePlan {
        old: Names {
            handle: old_handle,
            path: old_path,
            branch: branch_before,
        },
        new: Names {
            handle: new_handle,
            path: new_path,
            branch: new_branch,
        },
        resumed,
        mux,
        problems,
        inner,
    })
}

/// Find the tmux target of the worktree and what it is to be called.
#[allow(clippy::too_many_arguments)]
fn plan_mux(
    context: &WorkflowContext,
    meta_handle: &str,
    old_handle: &str,
    new_handle: &str,
    worktree: &Path,
    resumed: bool,
    inner: &mut Internal,
    problems: &mut Vec<String>,
) -> Result<Option<MuxPlan>> {
    let mode = git::get_worktree_mode(meta_handle);
    let (key, stored) = match mode {
        MuxMode::Window => (
            "target-window",
            git::get_worktree_target_window(meta_handle),
        ),
        MuxMode::Session => (
            "target-session",
            git::get_worktree_target_session(meta_handle),
        ),
    };
    // A target opened with a name of its own keeps it.
    let (old_target, new_target) = match stored.as_deref() {
        Some(name) if name != old_handle && name != new_handle => (name, name),
        _ => (old_handle, new_handle),
    };
    if stored.as_deref() == Some(old_handle) && old_handle != new_handle {
        inner.target_meta = Some((key, new_handle.to_string()));
    }
    inner.old_full = prefixed(&context.prefix, old_target);
    inner.new_full = prefixed(&context.prefix, new_target);

    if !git::get_worktree_attachment(meta_handle).manages_mux()
        || !context.mux.is_running().unwrap_or(false)
    {
        return Ok(None);
    }

    let (old_full, new_full) = (inner.old_full.clone(), inner.new_full.clone());
    if mode == MuxMode::Session {
        let exists = context.mux.session_exists(&old_full)?;
        if old_full != new_full && context.mux.session_exists(&new_full)? && (exists || !resumed) {
            problems.push(format!("tmux session '{new_full}' already exists"));
        }
        return Ok(Some(MuxPlan::Session {
            name: old_full,
            new_name: new_full,
            exists,
        }));
    }

    let parent_session = git::get_worktree_window_session(meta_handle);
    let (ours, others) = if context.mux.supports_window_ownership() {
        let records = context.mux.window_ownership_records()?;
        let mut owned: Vec<OwnedWindowTarget> = match git::get_worktree_window_token(meta_handle) {
            Some(token) => context.mux.owned_window_targets(&token)?,
            None => Vec::new(),
        };
        if owned.is_empty() {
            // Windows of an older workmux carry no token: they are known by
            // their name and the directory they are in.
            owned = adoption_targets(
                records.clone(),
                &old_full,
                parent_session.as_deref(),
                worktree,
            );
            if owned.is_empty() && resumed {
                owned = adoption_targets(
                    records.clone(),
                    &new_full,
                    parent_session.as_deref(),
                    worktree,
                );
            }
            inner.adopt = owned
                .iter()
                .filter_map(|window| Some((window.target.window_id.clone()?, window.is_primary)))
                .collect();
        }
        let ids: HashSet<&str> = owned
            .iter()
            .filter_map(|window| window.target.window_id.as_deref())
            .collect();
        // A name is taken only in the session the window is in.
        let sessions: HashSet<&str> = owned
            .iter()
            .filter_map(|window| window.target.parent_session.as_deref())
            .collect();
        let others: HashSet<String> = records
            .iter()
            .filter(|record| !ids.contains(record.window_id.as_str()))
            .filter(|record| sessions.contains(record.session_name.as_str()))
            .map(|record| record.window_name.clone())
            .collect();
        let ours: Vec<WindowTarget> = owned.into_iter().map(|window| window.target).collect();
        (ours, others)
    } else {
        // Backends that cannot mark windows know them by name only.
        let names = match parent_session.as_deref() {
            Some(session) => context.mux.get_window_names_in_session(session)?,
            None => context.mux.get_all_window_names()?,
        };
        let old_pattern = duplicate_name_regex(&old_full);
        let new_pattern = duplicate_name_regex(&new_full);
        let (ours, others): (Vec<String>, Vec<String>) = names.into_iter().partition(|name| {
            old_pattern.is_match(name) || (resumed && new_pattern.is_match(name))
        });
        let ours = ours
            .into_iter()
            .map(|name| WindowTarget::new(name, parent_session.clone()))
            .collect();
        (ours, others.into_iter().collect())
    };

    let windows: Vec<WindowPlan> = ours
        .into_iter()
        .map(|window| WindowPlan {
            new_name: remap_duplicate_name(&window.full_name, &old_full, &new_full),
            id: window.window_id,
            session: window.parent_session,
            name: window.full_name,
        })
        .collect();
    for window in &windows {
        if window.new_name != window.name && others.contains(&window.new_name) {
            problems.push(format!("tmux window '{}' already exists", window.new_name));
        }
    }
    Ok(Some(MuxPlan::Window { windows }))
}

/// Carry out `plan`. An error means nothing was changed; a report with a
/// failed step means the rename went through partly, and running it again
/// finishes it.
pub fn apply(
    plan: RenamePlan,
    context: &WorkflowContext,
    hook_output: ShellOutput,
) -> Result<RenameReport> {
    if !plan.problems.is_empty() {
        bail!(
            "Cannot rename '{}', nothing was changed:\n  {}",
            plan.old.handle,
            plan.problems.join("\n  ")
        );
    }
    info!(
        old_handle = %plan.old.handle,
        new_handle = %plan.new.handle,
        resumed = plan.resumed,
        rename_branch = plan.inner.rename_branch,
        "rename:starting"
    );
    // The git helpers work in the current directory, which must not be the
    // one that moves.
    context.chdir_to_main_worktree()?;
    let meta_handle = if plan.resumed {
        &plan.new.handle
    } else {
        &plan.old.handle
    };

    // Mark the windows of an older workmux, so that they are found by token
    // from now on.
    if !plan.inner.adopt.is_empty() {
        let token = git::ensure_worktree_window_token_in(meta_handle, None)?;
        for (window_id, is_primary) in &plan.inner.adopt {
            context
                .mux
                .set_window_ownership(window_id, &token, *is_primary)?;
        }
    }

    let mut steps = Steps::default();
    if let Some((old, new)) = &plan.inner.branch {
        git::rename_branch(old, new)?;
        info!(old, new, "rename:branch renamed");
        steps.branch = Step::Done;
    } else if plan.inner.rename_branch {
        steps.branch = Step::Already;
    }

    if plan.resumed {
        steps.worktree = Step::Already;
        // Metadata left behind by a migration that stopped partway.
        if git::worktree_meta_present(&plan.old.handle) {
            steps.worktree = match git::migrate_worktree_meta(&plan.old.handle, &plan.new.handle) {
                Ok(()) => Step::Done,
                Err(error) => Step::failed(&error.context("Failed to migrate worktree metadata")),
            };
        }
    } else if plan.old.handle != plan.new.handle {
        if let Err((mut error, mut undone)) = move_worktree(&plan) {
            if let Some((old, new)) = &plan.inner.branch {
                match git::rename_branch(new, old) {
                    Ok(()) => steps.branch = Step::Skipped,
                    Err(undo) => {
                        undone = false;
                        error = error.context(format!(
                            "Could not rename branch '{new}' back to '{old}': {undo:#}"
                        ));
                    }
                }
            }
            if undone {
                return Err(error.context("Nothing was renamed"));
            }
            steps.worktree = Step::failed(&error);
            return Ok(RenameReport {
                plan,
                steps,
                tmux_renamed: 0,
                agents_migrated: 0,
            });
        }
        info!(
            from = %plan.old.path.display(),
            to = %plan.new.path.display(),
            "rename:worktree moved"
        );
        steps.worktree = Step::Done;
    }

    let mut tmux_renamed = 0;
    steps.mux = rename_mux(&plan, context, &mut tmux_renamed);
    let mut agents_migrated = 0;
    steps.agent_state = migrate_state(&plan, &mut agents_migrated);
    steps.hook = run_hooks(&plan, context, hook_output);

    Ok(RenameReport {
        plan,
        steps,
        tmux_renamed,
        agents_migrated,
    })
}

/// Move the metadata and the directory. On failure, the error and whether
/// the metadata was put back.
fn move_worktree(plan: &RenamePlan) -> Result<(), (anyhow::Error, bool)> {
    let (old, new) = (&plan.old.handle, &plan.new.handle);
    // Set before the metadata moves, so that it moves with it.
    let moved = git::set_worktree_meta_in(old, RENAMED_FROM, old, None)
        .and_then(|()| match &plan.old.branch {
            Some(branch) => git::set_worktree_meta_in(old, RENAMED_FROM_BRANCH, branch, None),
            None => unset_meta(old, RENAMED_FROM_BRANCH),
        })
        .and_then(|()| git::migrate_worktree_meta(old, new))
        .context("Failed to migrate worktree metadata")
        .and_then(|()| {
            git::move_worktree(&plan.old.path, &plan.new.path)
                .context("Failed to move worktree (is the directory in use?)")
        });
    let Err(error) = moved else {
        return Ok(());
    };
    // Copies back whatever part of the metadata was copied over.
    match git::migrate_worktree_meta(new, old)
        .and_then(|()| unset_meta(old, RENAMED_FROM))
        .and_then(|()| unset_meta(old, RENAMED_FROM_BRANCH))
    {
        Ok(()) => Err((error, true)),
        Err(undo) => Err((
            error.context(format!("Could not restore the worktree metadata: {undo:#}")),
            false,
        )),
    }
}

fn unset_meta(handle: &str, key: &str) -> Result<()> {
    let key = format!("workmux.worktree.{handle}.{key}");
    crate::cmd::Cmd::new("git")
        .args(&["config", "--local", "--unset-all", &key])
        .run_as_check()
        .map(|_| ())
}

/// Rename the tmux windows or session, and the stored target name.
fn rename_mux(plan: &RenamePlan, context: &WorkflowContext, renamed: &mut usize) -> Step {
    let mut errors = Vec::new();
    let mut done = false;
    let mut already = false;

    if let Some((key, value)) = &plan.inner.target_meta {
        match git::set_worktree_meta_in(&plan.new.handle, key, value, None) {
            Ok(()) => done = true,
            Err(error) => errors.push(format!("{error:#}")),
        }
    }

    match &plan.mux {
        None => {}
        Some(MuxPlan::Session {
            name,
            new_name,
            exists,
        }) => {
            if name == new_name {
            } else if *exists {
                match context.mux.rename_session(name, new_name) {
                    Ok(()) => {
                        *renamed += 1;
                        done = true;
                        info!(old = %name, new = %new_name, "rename:session renamed");
                    }
                    Err(error) => errors.push(format!("session '{name}': {error:#}")),
                }
            } else if plan.resumed && context.mux.session_exists(new_name).unwrap_or(false) {
                already = true;
            }
        }
        Some(MuxPlan::Window { windows }) => {
            for window in windows {
                if window.name == window.new_name {
                    already |= plan.inner.old_full != plan.inner.new_full;
                    continue;
                }
                let result = match &window.id {
                    // tmux takes a window's id wherever it takes a pane's.
                    Some(id) => context.mux.rename_window_at_pane(id, &window.new_name),
                    None => context.mux.rename_window(&window.name, &window.new_name),
                };
                match result {
                    Ok(()) => {
                        *renamed += 1;
                        done = true;
                        info!(old = %window.name, new = %window.new_name, "rename:window renamed");
                    }
                    Err(error) => errors.push(format!("window '{}': {error:#}", window.name)),
                }
            }
        }
    }

    if !errors.is_empty() {
        warn!(errors = ?errors, "rename:tmux rename failed");
        Step::Failed {
            error: errors.join("; "),
        }
    } else if done {
        Step::Done
    } else if already {
        Step::Already
    } else {
        Step::Skipped
    }
}

/// Point agent state and sandbox container markers at the new path.
fn migrate_state(plan: &RenamePlan, migrated: &mut usize) -> Step {
    if plan.old.handle == plan.new.handle {
        return Step::Skipped;
    }
    let result = StateStore::new().and_then(|store| {
        let count = store.migrate_worktree_paths(
            &plan.inner.old_canonical,
            &plan.new.path,
            &plan.inner.old_full,
            &plan.inner.new_full,
        )?;
        store.migrate_container_handle(
            &plan.old.handle,
            &plan.new.handle,
            &plan.inner.old_canonical,
            &plan.new.path,
        )?;
        Ok(count)
    });
    match result {
        Ok(0) => Step::Skipped,
        Ok(count) => {
            *migrated = count;
            Step::Done
        }
        Err(error) => {
            warn!(error = %error, "rename:failed to migrate agent state");
            Step::failed(&error)
        }
    }
}

/// Run the `post_rename` hooks in the new directory.
fn run_hooks(plan: &RenamePlan, context: &WorkflowContext, output: ShellOutput) -> Step {
    let Some(hooks) = context
        .config
        .post_rename
        .as_ref()
        .filter(|hooks| !hooks.is_empty())
    else {
        return Step::Skipped;
    };
    let new_path = canon_or_self(&plan.new.path);
    let new_path = new_path.to_string_lossy();
    let old_path = plan.inner.old_canonical.to_string_lossy();
    let project_root = canon_or_self(&context.main_worktree_root);
    let project_root = project_root.to_string_lossy();
    let env = [
        ("WM_HANDLE", plan.new.handle.as_str()),
        ("WM_OLD_HANDLE", plan.old.handle.as_str()),
        ("WM_WORKTREE_PATH", new_path.as_ref()),
        ("WM_OLD_WORKTREE_PATH", old_path.as_ref()),
        ("WM_BRANCH", plan.new.branch.as_deref().unwrap_or_default()),
        (
            "WM_OLD_BRANCH",
            plan.old.branch.as_deref().unwrap_or_default(),
        ),
        ("WM_PROJECT_ROOT", project_root.as_ref()),
    ];
    info!(count = hooks.len(), "rename:running post_rename hooks");
    for command in hooks {
        if let Err(error) = cmd::shell_command_with_env_mode(
            context.config.hook_shell.as_deref(),
            command,
            &plan.new.path,
            &env,
            output,
        ) {
            warn!(command, error = %error, "rename:post_rename hook failed");
            return Step::Failed {
                error: format!("post_rename: {error:#}"),
            };
        }
    }
    Step::Done
}

/// Build a regex that matches `base` or `base-<digits>`.
pub(crate) fn duplicate_name_regex(base: &str) -> Regex {
    let pattern = format!(r"^{}(-\d+)?$", regex::escape(base));
    Regex::new(&pattern).expect("static regex pattern")
}

/// Rename a window name that may carry a numeric `-N` duplicate suffix.
pub(crate) fn remap_duplicate_name(name: &str, old_base: &str, new_base: &str) -> String {
    if name == old_base {
        return new_base.to_string();
    }
    if let Some(suffix) = name.strip_prefix(&format!("{}-", old_base))
        && !suffix.is_empty()
        && suffix.chars().all(|c| c.is_ascii_digit())
    {
        return format!("{}-{}", new_base, suffix);
    }
    name.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remap_exact_match() {
        assert_eq!(remap_duplicate_name("wm-old", "wm-old", "wm-new"), "wm-new");
    }

    #[test]
    fn remap_numeric_suffix() {
        assert_eq!(
            remap_duplicate_name("wm-old-2", "wm-old", "wm-new"),
            "wm-new-2"
        );
        assert_eq!(
            remap_duplicate_name("wm-old-42", "wm-old", "wm-new"),
            "wm-new-42"
        );
    }

    #[test]
    fn remap_non_matching_unchanged() {
        assert_eq!(remap_duplicate_name("other", "wm-old", "wm-new"), "other");
        // Non-numeric suffix: not a duplicate pattern
        assert_eq!(
            remap_duplicate_name("wm-old-abc", "wm-old", "wm-new"),
            "wm-old-abc"
        );
    }

    #[test]
    fn duplicate_regex_matches_base_and_suffixes() {
        let re = duplicate_name_regex("wm-feature");
        assert!(re.is_match("wm-feature"));
        assert!(re.is_match("wm-feature-2"));
        assert!(re.is_match("wm-feature-99"));
        assert!(!re.is_match("wm-feature-abc"));
        assert!(!re.is_match("wm-feature-x"));
        assert!(!re.is_match("wm-feature2"));
        assert!(!re.is_match("other"));
    }

    #[test]
    fn report_lists_failed_steps() {
        let names = |handle: &str| Names {
            handle: handle.to_string(),
            path: PathBuf::from(format!("/wt/{handle}")),
            branch: Some(handle.to_string()),
        };
        let report = RenameReport {
            plan: RenamePlan {
                old: names("old"),
                new: names("new"),
                resumed: false,
                mux: None,
                problems: Vec::new(),
                inner: Internal::default(),
            },
            steps: Steps {
                worktree: Step::Done,
                mux: Step::Failed {
                    error: "gone".to_string(),
                },
                ..Steps::default()
            },
            tmux_renamed: 0,
            agents_migrated: 0,
        };
        assert_eq!(report.failures(), vec![("mux", "gone")]);
        let json = serde_json::to_value(&report).unwrap();
        assert_eq!(json["steps"]["worktree"]["status"], "done");
        assert_eq!(json["steps"]["mux"]["error"], "gone");
        assert_eq!(json["old"]["handle"], "old");
        assert!(json.get("inner").is_none());
    }
}
