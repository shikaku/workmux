//! Renaming one worktree.
//!
//! Everything is checked before anything changes. The branch is renamed
//! before the directory moves, so a failure up to the move takes everything
//! back. The steps after the move (the tmux target, agent state, the
//! `post_rename` hooks) work from what is there to be seen, so running the
//! same rename again finishes one that stopped halfway. The moved worktree's
//! metadata says what it was called (`renamed-from`), which is how a later
//! run tells an unfinished rename from a worktree that only has the new name.
//!
//! The rename of a stack (`crate::stack::rename`) is made of the same parts,
//! one worktree at a time: `build` plans a worktree whose names are given,
//! `check_mux` looks at the tmux names of all of them together, and the
//! steps are there to be run in the stack's own order.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};
use regex::Regex;
use serde::Serialize;
use tracing::{info, warn};

use crate::cmd::{self, ShellOutput};
use crate::config::MuxMode;
use crate::multiplexer::util::prefixed;
use crate::multiplexer::{Multiplexer, OwnedWindowTarget, WindowTarget, adoption_candidates};
use crate::state::StateStore;
use crate::util::canon_or_self;
use crate::{git, naming};

use super::context::WorkflowContext;

/// Metadata keys with the handle and the branch a worktree had before its
/// last rename.
const RENAMED_FROM: &str = "renamed-from";
const RENAMED_FROM_BRANCH: &str = "renamed-from-branch";
/// Metadata key that is there while a rename of the worktree is under way:
/// the command that finishes it. `renamed-from` stays when a rename is
/// finished, so it cannot tell one that is from one that is not.
const RENAME_PENDING: &str = "rename-pending";

/// A worktree's names on one side of the rename.
#[derive(Debug, Clone, Serialize)]
pub struct Names {
    pub handle: String,
    pub path: PathBuf,
    /// Directory of the worktree's project. Told for a member of a stack.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dir: Option<PathBuf>,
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
    /// An earlier rename stopped halfway; this one finishes it.
    pub resumed: bool,
    /// `None` when workmux opens no tmux target for the worktree, or tmux is
    /// not running.
    pub mux: Option<MuxPlan>,
    /// Why the rename cannot be done. Nothing changes while there are any.
    pub problems: Vec<String>,
    #[serde(skip)]
    inner: Internal,
}

impl RenamePlan {
    /// The directory is at its new path already.
    pub(crate) fn is_moved(&self) -> bool {
        self.inner.moved
    }

    /// Whether a window or session of the worktree is open.
    pub(crate) fn has_open_target(&self) -> bool {
        match &self.mux {
            Some(MuxPlan::Window { windows }) => !windows.is_empty(),
            Some(MuxPlan::Session { exists, .. }) => *exists,
            None => false,
        }
    }
}

#[derive(Debug, Clone, Default)]
struct Internal {
    /// The repository's main worktree, where git runs.
    repo: PathBuf,
    rename_branch: bool,
    /// The directory is at the new path already.
    moved: bool,
    /// The handle the metadata was under when the plan was made.
    meta_handle: String,
    /// Record in the metadata what the worktree was called.
    marks_origin: bool,
    /// The command that does this rename, as the metadata keeps it while the
    /// rename is under way.
    command: Option<String>,
    /// The canonical path before the move, which agent state is keyed by.
    old_canonical: PathBuf,
    /// The branch to rename, from and to.
    branch: Option<(String, String)>,
    /// The stored target name to update: metadata key and new value.
    target_meta: Option<(&'static str, String)>,
    /// Prefixed names of the tmux target before and after.
    old_full: String,
    new_full: String,
    /// The session the worktree's windows were opened in, when it is stored.
    parent_session: Option<String>,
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
    pub(crate) fn failed(error: &anyhow::Error) -> Self {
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

    let marked = |key: &str| git::get_worktree_meta_in(&new_handle, key, None);
    // The worktree that has the new name and was renamed from what the user
    // typed, its handle or its branch. Not when that is the branch of another
    // worktree now: the mark stays after a rename is finished, and a worktree
    // that has the name is the one meant.
    let left_unfinished = || {
        let (path, branch) = by_handle(&new_handle)?;
        let from = marked(RENAMED_FROM)?;
        let typed =
            from == user_target || marked(RENAMED_FROM_BRANCH).as_deref() == Some(user_target);
        let another = by_branch(user_target).is_some_and(|(other, _)| other != path);
        let gone = from == new_handle || !path.with_file_name(&from).exists();
        (typed && !another && gone).then(|| (path.clone(), branch.clone(), from))
    };

    let (current_path, current_branch, old_handle, mut resumed) =
        if let Some((path, branch)) = by_handle(user_target) {
            (path.clone(), branch.clone(), user_target.to_string(), false)
        } else if let Some((path, branch, from)) = left_unfinished() {
            (path, branch, from, true)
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
    // With --branch the branch gets the name as it was typed, like the
    // branch of `add`: only the handle is made safe for a path and for tmux.
    let branch_rename = match &branch {
        Some(branch) if rename_branch && branch != new_name => {
            Some((branch.clone(), new_name.to_string()))
        }
        _ => None,
    };
    let detached_branch = rename_branch && branch.is_none();
    // A rename of the branch alone moves nothing. Its mark names the handle
    // the worktree has: the branch is renamed, the steps after it may be left.
    if old_handle == new_handle
        && rename_branch
        && branch_rename.is_none()
        && !detached_branch
        && marked(RENAMED_FROM).as_deref() == Some(new_handle.as_str())
    {
        resumed = true;
    }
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
    if !resumed && !moves && branch_rename.is_none() && !detached_branch {
        match &branch {
            Some(branch) if rename_branch => bail!(
                "Nothing to rename: the worktree is called '{new_handle}' and its branch \
                 '{branch}' already"
            ),
            _ => bail!("Nothing to rename: new name '{new_handle}' matches current handle"),
        }
    }
    // An earlier run stopped between the metadata and the directory.
    let meta_ahead = moves && metadata_went_ahead(&old_handle, &new_handle, None);
    // With --branch the name is the branch's too, so it is repeated as it
    // was typed: its slug would be another branch.
    let command = format!(
        "workmux rename {old_handle} {}",
        if rename_branch {
            format!("{new_name} --branch")
        } else {
            new_handle.clone()
        }
    );
    // Another rename of the worktree is under way, and this one would take
    // its mark: what is left of it could not be found any more. The same
    // command starts over what it had only begun.
    let unfinished = (!resumed && !meta_ahead)
        .then(|| unfinished(&old_handle, &current_path))
        .flatten()
        .filter(|pending| *pending != command);

    // A rename that was started knows the branch from before it.
    let branch_before = (resumed || meta_ahead)
        .then(|| marked(RENAMED_FROM_BRANCH))
        .flatten()
        .or_else(|| {
            branch_rename
                .as_ref()
                .map(|(old, _)| old.clone())
                .or_else(|| branch.clone())
        });
    let new_branch = if rename_branch && branch.is_some() {
        Some(new_name.to_string())
    } else {
        branch.clone()
    };
    let subject = Subject {
        meta_handle: if resumed || meta_ahead {
            &new_handle
        } else {
            &old_handle
        }
        .clone(),
        old: Names {
            handle: old_handle,
            path: old_path,
            dir: None,
            branch: branch_before,
        },
        new: Names {
            handle: new_handle,
            path: new_path,
            dir: None,
            branch: new_branch,
        },
        resumed,
        moved: resumed,
        rename_branch,
        branch: branch_rename,
        targets: None,
        marks_origin: true,
        own_stack: None,
    };
    let mut plan = build(subject, context)?;
    plan.inner.command = Some(command);
    if let Some(pending) = unfinished {
        plan.problems.insert(
            0,
            format!(
                "an earlier rename of '{0}' is not finished: run '{pending}' first (or forget \
                 it with 'git config --local --unset workmux.worktree.{0}.{RENAME_PENDING}')",
                plan.old.handle
            ),
        );
    }
    if detached_branch {
        plan.problems.insert(
            0,
            "the worktree is on a detached HEAD, so --branch has no branch to rename \
             (omit --branch to rename only the worktree)"
                .to_string(),
        );
    }
    check_mux(context.mux.as_ref(), &mut [&mut plan])?;
    Ok(plan)
}

/// A worktree to rename, with everything about it given: nothing here is
/// looked up by a name the user typed.
pub(crate) struct Subject {
    pub old: Names,
    pub new: Names,
    /// An earlier run started this rename.
    pub resumed: bool,
    /// The directory is at `new.path` already.
    pub moved: bool,
    /// The handle the worktree's metadata is under.
    pub meta_handle: String,
    pub rename_branch: bool,
    /// The branch rename that is still to do.
    pub branch: Option<(String, String)>,
    /// Names of the tmux target before and after, without the prefix. `None`
    /// names it after the handle, unless it was opened with a name of its
    /// own, which it keeps.
    pub targets: Option<(String, String)>,
    /// Record in the moved metadata what the worktree was called.
    pub marks_origin: bool,
    /// The id of the worktree's stack: metadata under the new handle that
    /// names it was left by this rename, and is not in the way.
    pub own_stack: Option<String>,
}

/// Plan the rename of one worktree of `context`'s repository: what git has
/// against it, and its tmux target. The tmux names that are taken are left
/// to `check_mux`, which sees every worktree that is renamed.
pub(crate) fn build(subject: Subject, context: &WorkflowContext) -> Result<RenamePlan> {
    let repo = context.main_worktree_root.clone();
    let workdir = Some(repo.as_path());
    let (old, new) = (&subject.old, &subject.new);
    let mut problems = Vec::new();

    if !subject.moved && old.handle != new.handle {
        if let Some(reason) = git::worktree_move_blocker_in(&old.path, workdir)? {
            problems.push(reason);
        }
        if new.path.exists() {
            problems.push(format!("'{}' already exists", new.path.display()));
        }
        let named_alike = git::list_worktrees_in(workdir)?
            .into_iter()
            .find(|(path, _)| {
                path.file_name().is_some_and(|name| *name == *new.handle) && *path != new.path
            });
        if let Some((path, _)) = named_alike {
            problems.push(format!(
                "another worktree is named '{}': {}",
                new.handle,
                path.display()
            ));
        }
        let own = (subject.own_stack.is_some()
            && git::get_worktree_meta_in(&new.handle, "stack", workdir) == subject.own_stack)
            || (subject.marks_origin && metadata_went_ahead(&old.handle, &new.handle, workdir));
        if !own && git::worktree_meta_present_in(&new.handle, workdir) {
            problems.push(format!(
                "git config already holds workmux metadata for '{0}' \
                 (remove it with 'git config --local --remove-section workmux.worktree.{0}')",
                new.handle
            ));
        }
    }
    if let Some((old_branch, new_branch)) = &subject.branch
        && let Some(reason) = git::branch_name_conflict_in(new_branch, Some(old_branch), workdir)?
    {
        problems.push(reason);
    }

    let old_canonical = if old.path.exists() {
        canon_or_self(&old.path)
    } else {
        let parent = old
            .path
            .parent()
            .ok_or_else(|| anyhow!("Cannot determine parent directory of worktree"))?;
        canon_or_self(parent).join(&old.handle)
    };
    let mut inner = Internal {
        repo,
        rename_branch: subject.rename_branch,
        moved: subject.moved,
        meta_handle: subject.meta_handle.clone(),
        marks_origin: subject.marks_origin,
        old_canonical,
        branch: subject.branch.clone(),
        ..Internal::default()
    };
    let mux = discover_mux(context, &subject, &mut inner, &mut problems)?;
    Ok(RenamePlan {
        old: subject.old,
        new: subject.new,
        resumed: subject.resumed,
        mux,
        problems,
        inner,
    })
}

/// A rename of `old` to `new` moved the metadata and stopped before the
/// directory: nothing is under the old handle, and what is under the new one
/// says it came from there.
fn metadata_went_ahead(old: &str, new: &str, workdir: Option<&Path>) -> bool {
    git::get_worktree_meta_in(new, RENAMED_FROM, workdir).as_deref() == Some(old)
        && !git::worktree_meta_present_in(old, workdir)
}

/// What the worktree `handle` was called before a rename to `new_name` that
/// may have stopped halfway. With one argument the rename names the worktree
/// it is run in, which has the new name once it has moved.
///
/// The mark stays when the rename is finished, and `new_name` may be a new
/// name for the branch of that worktree. A rename that is under way is gone
/// on with whatever the branch is to be called. One that is not known to be
/// is no rename to go on with when the branch is asked for and is not called
/// `new_name` (the branch is renamed before the directory moves). Neither is,
/// when something is at the old path again.
pub fn renamed_from(handle: &str, new_name: &str, rename_branch: bool) -> Option<String> {
    let new_handle = naming::derive_target_name(new_name).ok()?;
    if new_handle != handle {
        return None;
    }
    let from = git::get_worktree_meta_in(handle, RENAMED_FROM, None)?;
    let worktrees = git::list_worktrees().ok()?;
    let (path, branch) = worktrees
        .iter()
        .find(|(path, _)| path.file_name().is_some_and(|name| name == handle))?;
    let pending = git::get_worktree_meta_in(handle, RENAME_PENDING, None).is_some();
    let branch_renamed = !rename_branch || branch == new_name;
    let gone = from == handle || !path.with_file_name(&from).exists();
    ((pending || branch_renamed) && gone).then_some(from)
}

/// The command that finishes the rename the worktree `handle` at `path` is
/// in the middle of, if it is in one that can be finished: not when
/// something is at its old path again.
fn unfinished(handle: &str, path: &Path) -> Option<String> {
    let command = git::get_worktree_meta_in(handle, RENAME_PENDING, None)?;
    let from = git::get_worktree_meta_in(handle, RENAMED_FROM, None)?;
    (from == handle || !path.with_file_name(&from).exists()).then_some(command)
}

/// Find the tmux target of the worktree and what it is to be called.
fn discover_mux(
    context: &WorkflowContext,
    subject: &Subject,
    inner: &mut Internal,
    problems: &mut Vec<String>,
) -> Result<Option<MuxPlan>> {
    let workdir = Some(inner.repo.as_path());
    let meta_handle = subject.meta_handle.as_str();
    let (old_handle, new_handle) = (&subject.old.handle, &subject.new.handle);
    let mode = git::get_worktree_mode_opt_in(meta_handle, workdir).unwrap_or(MuxMode::Window);
    let (key, stored) = match mode {
        MuxMode::Window => (
            "target-window",
            git::get_worktree_target_window_in(meta_handle, workdir),
        ),
        MuxMode::Session => (
            "target-session",
            git::get_worktree_target_session_in(meta_handle, workdir),
        ),
    };
    let (old_target, new_target) = match (&subject.targets, stored.as_deref()) {
        (Some((old, new)), _) => (old.as_str(), new.as_str()),
        // A target opened with a name of its own keeps it.
        (None, Some(name)) if name != old_handle && name != new_handle => (name, name),
        (None, _) => (old_handle.as_str(), new_handle.as_str()),
    };
    if stored.as_deref() == Some(old_target) && old_target != new_target {
        inner.target_meta = Some((key, new_target.to_string()));
    }
    inner.old_full = prefixed(&context.prefix, old_target);
    inner.new_full = prefixed(&context.prefix, new_target);

    if !git::get_worktree_attachment_in(meta_handle, workdir).manages_mux()
        || !context.mux.is_running().unwrap_or(false)
    {
        return Ok(None);
    }

    let (old_full, new_full) = (inner.old_full.clone(), inner.new_full.clone());
    if mode == MuxMode::Session {
        let exists = context.mux.session_exists(&old_full)?;
        return Ok(Some(MuxPlan::Session {
            name: old_full,
            new_name: new_full,
            exists,
        }));
    }

    let worktree = if subject.moved {
        &subject.new.path
    } else {
        &subject.old.path
    };
    let resumed = subject.resumed;
    inner.parent_session = git::get_worktree_window_session_in(meta_handle, workdir);
    let parent_session = inner.parent_session.as_deref();
    let ours: Vec<WindowTarget> = if context.mux.supports_window_ownership() {
        let records = context.mux.window_ownership_records()?;
        let mut owned: Vec<OwnedWindowTarget> =
            match git::get_worktree_window_token_in(meta_handle, workdir) {
                Some(token) => context.mux.owned_window_targets(&token)?,
                None => Vec::new(),
            };
        // Windows of an older workmux carry no token: they are known by
        // their name and the directory they are in. Looked for each time, as
        // an earlier run may have marked some of them only.
        let legacy =
            |name: &str| adoption_candidates(records.clone(), name, parent_session, worktree);
        let found = match legacy(&old_full) {
            Ok(found) if found.is_empty() && resumed => legacy(&new_full),
            found => found,
        };
        match found {
            Ok(found) => {
                let has_primary = owned.iter().any(|window| window.is_primary);
                inner.adopt = found
                    .iter()
                    .filter_map(|window| {
                        Some((
                            window.target.window_id.clone()?,
                            window.is_primary && !has_primary,
                        ))
                    })
                    .collect();
                owned.extend(found);
            }
            Err(name) => problems.push(format!(
                "several tmux windows are called '{name}' and none is marked as the \
                 worktree's: close or rename all but one"
            )),
        }
        owned.into_iter().map(|window| window.target).collect()
    } else {
        // Backends that cannot mark windows know them by name only. A
        // name that is another worktree's (`wm-foo-2` of the worktree
        // `foo-2`) is not a second window of this one.
        let old_pattern = duplicate_name_regex(&old_full);
        let new_pattern = duplicate_name_regex(&new_full);
        let others = names_of_other_worktrees(context, &[old_handle, new_handle], workdir)?;
        window_names(context.mux.as_ref(), parent_session)?
            .into_iter()
            .filter(|name| old_pattern.is_match(name) || (resumed && new_pattern.is_match(name)))
            .filter(|name| !others.contains(name))
            .map(|name| WindowTarget::new(name, inner.parent_session.clone()))
            .collect()
    };

    // A window linked into several sessions is listed once for each.
    let mut seen = HashSet::new();
    let windows = ours
        .into_iter()
        .filter(|window| match &window.window_id {
            Some(id) => seen.insert(id.clone()),
            None => true,
        })
        .map(|window| WindowPlan {
            new_name: remap_duplicate_name(&window.full_name, &old_full, &new_full),
            id: window.window_id,
            session: window.parent_session,
            name: window.full_name,
        })
        .collect();
    Ok(Some(MuxPlan::Window { windows }))
}

/// The names the windows of the repository's other worktrees are opened
/// with: all but the main worktree and those called one of `own`.
fn names_of_other_worktrees(
    context: &WorkflowContext,
    own: &[&String],
    workdir: Option<&Path>,
) -> Result<HashSet<String>> {
    let main = canon_or_self(&context.main_worktree_root);
    Ok(git::list_worktrees_in(workdir)?
        .into_iter()
        .filter(|(path, _)| canon_or_self(path) != main)
        .filter_map(|(path, _)| Some(path.file_name()?.to_str()?.to_string()))
        .filter(|handle| !own.contains(&handle))
        .map(|handle| {
            let target = git::get_worktree_target_window_in(&handle, workdir).unwrap_or(handle);
            prefixed(&context.prefix, &target)
        })
        .collect())
}

fn window_names(mux: &dyn Multiplexer, parent_session: Option<&str>) -> Result<HashSet<String>> {
    match parent_session {
        Some(session) => mux.get_window_names_in_session(session),
        None => mux.get_all_window_names(),
    }
}

/// Add to the plans the tmux names that are in the way. `plans` are all the
/// worktrees one command renames: a name is free when the window that has it
/// now gives it up in the same rename, and taken when another of them is to
/// get it or keeps it.
pub(crate) fn check_mux(mux: &dyn Multiplexer, plans: &mut [&mut RenamePlan]) -> Result<()> {
    let mut found: Vec<(usize, String)> = Vec::new();

    if !mux.supports_rename() {
        for (index, plan) in plans.iter().enumerate() {
            let open = match &plan.mux {
                Some(MuxPlan::Window { windows }) => windows
                    .iter()
                    .find(|window| window.name != window.new_name)
                    .map(|window| window.name.as_str()),
                Some(MuxPlan::Session {
                    name,
                    new_name,
                    exists: true,
                }) if name != new_name => Some(name.as_str()),
                _ => None,
            };
            if let Some(name) = open {
                found.push((
                    index,
                    format!(
                        "'{name}' is open, and the {} backend cannot rename it: close it first",
                        mux.name()
                    ),
                ));
            }
        }
    }

    let mut sessions: HashSet<&str> = HashSet::new();
    for (index, plan) in plans.iter().enumerate() {
        let Some(MuxPlan::Session {
            name,
            new_name,
            exists,
        }) = &plan.mux
        else {
            continue;
        };
        if name == new_name {
            continue;
        }
        if !sessions.insert(new_name) {
            found.push((
                index,
                format!("tmux session '{new_name}' would be the name of two worktrees"),
            ));
        } else if mux.session_exists(new_name)? && (*exists || !plan.resumed) {
            found.push((index, format!("tmux session '{new_name}' already exists")));
        }
    }

    let windows = |plan: &RenamePlan| match &plan.mux {
        Some(MuxPlan::Window { windows }) => windows.clone(),
        _ => Vec::new(),
    };
    // Nothing to ask tmux, which may not be running.
    if plans.iter().all(|plan| windows(plan).is_empty()) {
        for (index, problem) in found {
            plans[index].problems.push(problem);
        }
        return Ok(());
    }
    if mux.supports_window_ownership() {
        // What every window is called in the end, by its id.
        let renamed: HashMap<String, String> = plans
            .iter()
            .flat_map(|plan| windows(plan))
            .filter_map(|window| Some((window.id?, window.new_name)))
            .collect();
        // A name is taken only in the session the window is in.
        let mut taken: HashMap<(String, String), HashSet<String>> = HashMap::new();
        let mut sessions_of: HashMap<String, HashSet<String>> = HashMap::new();
        for record in mux.window_ownership_records()? {
            let name = renamed
                .get(&record.window_id)
                .cloned()
                .unwrap_or(record.window_name);
            taken
                .entry((record.session_name.clone(), name))
                .or_default()
                .insert(record.window_id.clone());
            sessions_of
                .entry(record.window_id)
                .or_default()
                .insert(record.session_name);
        }
        for (index, plan) in plans.iter().enumerate() {
            for window in windows(plan) {
                let Some(id) = &window.id else { continue };
                if window.name == window.new_name {
                    continue;
                }
                let clash = sessions_of.get(id).into_iter().flatten().any(|session| {
                    taken
                        .get(&(session.clone(), window.new_name.clone()))
                        .is_some_and(|ids| ids.len() > 1)
                });
                if clash {
                    found.push((
                        index,
                        format!("tmux window '{}' already exists", window.new_name),
                    ));
                }
            }
        }
    } else {
        let ours: HashSet<String> = plans
            .iter()
            .flat_map(|plan| windows(plan))
            .map(|window| window.name)
            .collect();
        for (index, plan) in plans.iter().enumerate() {
            let renamed: Vec<WindowPlan> = windows(plan)
                .into_iter()
                .filter(|window| window.name != window.new_name)
                .collect();
            if renamed.is_empty() {
                continue;
            }
            let names = window_names(mux, plan.inner.parent_session.as_deref())?;
            for window in renamed {
                if names.contains(&window.new_name) && !ours.contains(&window.new_name) {
                    found.push((
                        index,
                        format!("tmux window '{}' already exists", window.new_name),
                    ));
                }
            }
        }
    }

    for (index, problem) in found {
        plans[index].problems.push(problem);
    }
    Ok(())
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
    // The current directory must not be the one that moves.
    context.chdir_to_main_worktree()?;

    adopt(&plan, context)?;

    // Nothing moves that could carry the mark, and the steps after the
    // branch may still fail.
    let branch_alone = plan.inner.marks_origin
        && !plan.inner.moved
        && plan.old.handle == plan.new.handle
        && plan.inner.branch.is_some();
    if branch_alone {
        mark_origin(&plan)?;
    }
    let branch = rename_branch(&plan).inspect_err(|_| {
        if branch_alone {
            let _ = unmark_origin(&plan);
        }
    })?;
    let mut steps = Steps {
        branch,
        ..Steps::default()
    };

    if plan.inner.moved {
        steps.worktree = settle_metadata(&plan);
    } else if plan.old.handle != plan.new.handle {
        if let Err((mut error, mut undone)) = move_worktree(&plan) {
            if steps.branch == Step::Done {
                match undo_branch(&plan) {
                    Ok(()) => steps.branch = Step::Skipped,
                    Err(undo) => {
                        undone = false;
                        error = error.context(format!("{undo:#}"));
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
        steps.worktree = Step::Done;
    }

    let mut tmux_renamed = 0;
    steps.mux = rename_mux(&plan, context, &mut tmux_renamed);
    let mut agents_migrated = 0;
    steps.agent_state = migrate_state(&plan, &mut agents_migrated);
    steps.hook = run_hooks(&plan, context, hook_output, &[]);

    let report = RenameReport {
        plan,
        steps,
        tmux_renamed,
        agents_migrated,
    };
    // Nothing is left of it. A run that could not reach tmux is finished
    // too: the command run again goes by `renamed-from`, as after any
    // finished rename.
    if report.plan.inner.marks_origin && report.failures().is_empty() {
        let workdir = Some(report.plan.inner.repo.as_path());
        if let Err(error) =
            git::unset_worktree_meta_in(&report.plan.new.handle, RENAME_PENDING, workdir)
        {
            warn!(%error, "rename:could not take the pending mark off");
        }
    }
    Ok(report)
}

/// Mark the windows of an older workmux as the worktree's, so that they are
/// found by token from now on.
pub(crate) fn adopt(plan: &RenamePlan, context: &WorkflowContext) -> Result<()> {
    if plan.inner.adopt.is_empty() {
        return Ok(());
    }
    let token = git::ensure_worktree_window_token_in(
        &plan.inner.meta_handle,
        Some(plan.inner.repo.as_path()),
    )?;
    for (window_id, is_primary) in &plan.inner.adopt {
        context
            .mux
            .set_window_ownership(window_id, &token, *is_primary)?;
    }
    Ok(())
}

/// Rename the branch. `Already` when it was asked for and has the name.
pub(crate) fn rename_branch(plan: &RenamePlan) -> Result<Step> {
    let Some((old, new)) = &plan.inner.branch else {
        return Ok(if plan.inner.rename_branch {
            Step::Already
        } else {
            Step::Skipped
        });
    };
    git::rename_branch_in(old, new, Some(plan.inner.repo.as_path()))?;
    info!(old, new, "rename:branch renamed");
    Ok(Step::Done)
}

/// Give the branch its old name back.
pub(crate) fn undo_branch(plan: &RenamePlan) -> Result<()> {
    let Some((old, new)) = &plan.inner.branch else {
        return Ok(());
    };
    git::rename_branch_in(new, old, Some(plan.inner.repo.as_path()))
        .with_context(|| format!("Could not rename branch '{new}' back to '{old}'"))
}

/// The worktree of a resumed rename is where it belongs. Metadata that a
/// migration left under the old handle follows it.
pub(crate) fn settle_metadata(plan: &RenamePlan) -> Step {
    let workdir = Some(plan.inner.repo.as_path());
    let (old, new) = (&plan.old.handle, &plan.new.handle);
    if old == new || !git::worktree_meta_present_in(old, workdir) {
        return Step::Already;
    }
    match git::migrate_worktree_meta_in(old, new, workdir) {
        Ok(()) => Step::Done,
        Err(error) => Step::failed(&error.context("Failed to migrate worktree metadata")),
    }
}

/// Move the metadata and the directory. On failure, the error and whether
/// the metadata was put back.
pub(crate) fn move_worktree(plan: &RenamePlan) -> Result<(), (anyhow::Error, bool)> {
    let workdir = Some(plan.inner.repo.as_path());
    let (old, new) = (&plan.old.handle, &plan.new.handle);
    let mark = || match plan.inner.marks_origin {
        // Set before the metadata moves, so that it moves with it.
        true => mark_origin(plan),
        false => Ok(()),
    };
    let moved = mark()
        .and_then(|()| git::migrate_worktree_meta_in(old, new, workdir))
        .context("Failed to migrate worktree metadata")
        .and_then(|()| {
            git::move_worktree_in(&plan.old.path, &plan.new.path, workdir)
                .context("Failed to move worktree (is the directory in use?)")
        });
    let Err(error) = moved else {
        info!(
            from = %plan.old.path.display(),
            to = %plan.new.path.display(),
            "rename:worktree moved"
        );
        return Ok(());
    };
    match restore_metadata(plan) {
        Ok(()) => Err((error, true)),
        Err(undo) => Err((
            error.context(format!("Could not restore the worktree metadata: {undo:#}")),
            false,
        )),
    }
}

/// Write under the old handle what the worktree is called before the rename.
fn mark_origin(plan: &RenamePlan) -> Result<()> {
    let workdir = Some(plan.inner.repo.as_path());
    let old = &plan.old.handle;
    git::set_worktree_meta_in(old, RENAMED_FROM, old, workdir)?;
    if let Some(command) = &plan.inner.command {
        git::set_worktree_meta_in(old, RENAME_PENDING, command, workdir)?;
    }
    match &plan.old.branch {
        Some(branch) => git::set_worktree_meta_in(old, RENAMED_FROM_BRANCH, branch, workdir),
        None => git::unset_worktree_meta_in(old, RENAMED_FROM_BRANCH, workdir),
    }
}

fn unmark_origin(plan: &RenamePlan) -> Result<()> {
    let workdir = Some(plan.inner.repo.as_path());
    let old = &plan.old.handle;
    git::unset_worktree_meta_in(old, RENAMED_FROM, workdir)?;
    git::unset_worktree_meta_in(old, RENAME_PENDING, workdir)?;
    git::unset_worktree_meta_in(old, RENAMED_FROM_BRANCH, workdir)
}

/// Copy back whatever part of the metadata was copied over.
fn restore_metadata(plan: &RenamePlan) -> Result<()> {
    let workdir = Some(plan.inner.repo.as_path());
    git::migrate_worktree_meta_in(&plan.new.handle, &plan.old.handle, workdir)?;
    if plan.inner.marks_origin {
        unmark_origin(plan)?;
    }
    Ok(())
}

/// Take a finished move back: the directory, then the metadata.
pub(crate) fn undo_move(plan: &RenamePlan) -> Result<()> {
    if !plan.old.path.exists() {
        git::move_worktree_in(
            &plan.new.path,
            &plan.old.path,
            Some(plan.inner.repo.as_path()),
        )?;
    }
    restore_metadata(plan)
}

/// Rename the tmux windows or session, and the stored target name.
pub(crate) fn rename_mux(
    plan: &RenamePlan,
    context: &WorkflowContext,
    renamed: &mut usize,
) -> Step {
    let mut errors = Vec::new();
    let mut done = false;
    let mut already = false;

    if let Some((key, value)) = &plan.inner.target_meta {
        let workdir = Some(plan.inner.repo.as_path());
        match git::set_worktree_meta_in(&plan.new.handle, key, value, workdir) {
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

/// Point agent state and sandbox container markers at the new path, and the
/// agents' window names at the new one. `migrated` gets the number of agent
/// state files.
pub(crate) fn migrate_state(plan: &RenamePlan, migrated: &mut usize) -> Step {
    if plan.old.handle == plan.new.handle && plan.inner.old_full == plan.inner.new_full {
        return Step::Skipped;
    }
    let result = StateStore::new().and_then(|store| {
        let agents = store.migrate_worktree_paths(
            &plan.inner.old_canonical,
            &plan.new.path,
            &plan.inner.old_full,
            &plan.inner.new_full,
        )?;
        let markers = store.migrate_container_handle(
            &plan.old.handle,
            &plan.new.handle,
            &plan.inner.old_canonical,
            &plan.new.path,
        )?;
        Ok((agents, markers))
    });
    match result {
        Ok((0, 0)) => Step::Skipped,
        Ok((agents, _)) => {
            *migrated = agents;
            Step::Done
        }
        Err(error) => {
            warn!(error = %error, "rename:failed to migrate agent state");
            Step::failed(&error)
        }
    }
}

/// Run the `post_rename` hooks in the new directory. `extra_env` is what a
/// stack adds for its members.
pub(crate) fn run_hooks(
    plan: &RenamePlan,
    context: &WorkflowContext,
    output: ShellOutput,
    extra_env: &[(String, String)],
) -> Step {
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
    let env: Vec<(&str, &str)> = env
        .into_iter()
        .chain(
            extra_env
                .iter()
                .map(|(key, value)| (key.as_str(), value.as_str())),
        )
        .collect();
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
            dir: None,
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
