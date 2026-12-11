//! Which worktrees a command on an existing worktree acts on.

use std::path::Path;

use anyhow::{Result, anyhow};

use super::add::target_name;
use super::record::{StackMemberRecord, StackRecord};
use crate::config::{Config, ConfigLocation, MuxMode};
use crate::git;
use crate::multiplexer::util::prefixed;
use crate::multiplexer::{MuxHandle, WindowTarget, create_backend, detect_backend};
use crate::workflow::{WorkflowContext, cleanup};

/// The stack of the worktree `name` (a handle or branch) of the repository at
/// `workdir`, and that worktree's entry in it.
pub fn find(name: &str, workdir: &Path) -> Result<Option<(StackRecord, StackMemberRecord)>> {
    match git::find_worktree_in(name, Some(workdir)) {
        Ok((worktree, _)) => find_by_path(&worktree),
        Err(_) => Ok(None),
    }
}

/// The stack of the worktree at `worktree`, and that worktree's entry in it.
///
/// A sandboxed agent's command acts on its own worktree alone: the host
/// handles it with a frozen config, and the guest has no stack records.
pub fn find_by_path(worktree: &Path) -> Result<Option<(StackRecord, StackMemberRecord)>> {
    lookup(worktree, true)
}

/// Like `find_by_path`, for a program that draws on the terminal.
pub fn find_by_path_quiet(worktree: &Path) -> Result<Option<(StackRecord, StackMemberRecord)>> {
    lookup(worktree, false)
}

/// Whether commands here act on single worktrees only: a sandboxed agent's
/// command is handled with a frozen config, and the guest has no records.
pub(super) fn outside_stacks() -> bool {
    std::env::var_os(crate::frozen_config::FROZEN_CONFIG_ENV).is_some()
        || crate::sandbox::guest::is_sandbox_guest()
}

fn lookup(worktree: &Path, warn: bool) -> Result<Option<(StackRecord, StackMemberRecord)>> {
    if outside_stacks() || !worktree.exists() {
        return Ok(None);
    }
    let record = match StackRecord::of_worktree(&handle_of(worktree)?, worktree, warn)? {
        Some(record) => record,
        // An unfinished rename may have left the metadata under the handle
        // the directory does not have.
        None => match StackRecord::renaming(worktree)? {
            Some(record) => record,
            None => return Ok(None),
        },
    };
    let named = record
        .live_members()
        .find(|member| same_path(&member.worktree, worktree))
        .cloned();
    Ok(named.map(|named| (record, named)))
}

pub fn handle_of(worktree: &Path) -> Result<String> {
    worktree
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .ok_or_else(|| anyhow!("Worktree '{}' has no name", worktree.display()))
}

pub fn same_path(a: &Path, b: &Path) -> bool {
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => a == b,
    }
}

impl StackMemberRecord {
    pub fn is_main(&self) -> bool {
        self.main
    }

    /// The member's own config and repository, wherever the command runs.
    pub fn context(
        &self,
        agent: Option<&str>,
        config_override: Option<&Path>,
    ) -> Result<WorkflowContext> {
        let dir = if self.dir.is_dir() {
            &self.dir
        } else {
            &self.worktree
        };
        let (config, location) =
            Config::load_with_location_from_override(dir, agent, config_override)?;
        repository_context(&self.worktree, config, location)
    }

    /// The name of the window or session, without the prefix: what it was
    /// opened with, or what `workmux add` would have opened it with.
    pub fn mux_target(&self, mode: MuxMode, main_handle: &str) -> String {
        let workdir = Some(self.worktree.as_path());
        let stored = match mode {
            MuxMode::Window => git::get_worktree_target_window_in(&self.handle, workdir),
            MuxMode::Session => git::get_worktree_target_session_in(&self.handle, workdir),
        };
        stored.unwrap_or_else(|| {
            if self.is_main() {
                self.handle.clone()
            } else {
                target_name(main_handle, &self.name)
            }
        })
    }

    /// Whether the member's window or session exists.
    pub fn is_open(&self, context: &WorkflowContext) -> Result<bool> {
        let workdir = Some(self.worktree.as_path());
        if !git::get_worktree_attachment_in(&self.handle, workdir).manages_mux()
            || !context.mux.is_running().unwrap_or(false)
        {
            return Ok(false);
        }
        let target = MuxTarget::of(context, &self.handle, &self.worktree);
        let full_name = prefixed(&context.prefix, &target.name);
        if target.mode == MuxMode::Session {
            return MuxHandle::exists_full(context.mux.as_ref(), target.mode, &full_name);
        }
        match &target.window_token {
            Some(token) => Ok(context
                .mux
                .resolve_owned_window_targets(
                    token,
                    &full_name,
                    target.parent_session.as_deref(),
                    &self.worktree,
                )?
                .iter()
                .any(|owned| owned.is_primary)),
            None => context
                .mux
                .window_target_exists(&WindowTarget::new(full_name, target.parent_session)),
        }
    }
}

/// A context that stays valid when `worktree` is removed: it runs in the main
/// worktree of the repository.
pub fn repository_context(
    worktree: &Path,
    config: Config,
    location: Option<ConfigLocation>,
) -> Result<WorkflowContext> {
    let root = git::get_main_worktree_root_in(Some(worktree))?;
    WorkflowContext::new_in(&root, config, create_backend(detect_backend()), location)
}

/// Whether the command runs in the worktree's window or session, so that
/// closing it ends the command.
pub fn is_current(context: &WorkflowContext, handle: &str, worktree: &Path) -> Result<bool> {
    let workdir = Some(worktree);
    if !git::get_worktree_attachment_in(handle, workdir).manages_mux()
        || !context.mux.is_running().unwrap_or(false)
    {
        return Ok(false);
    }
    let target = MuxTarget::of(context, handle, worktree);
    let current = cleanup::is_inside_matching_target(
        context.mux.as_ref(),
        &context.prefix,
        &target.name,
        target.mode,
        target.parent_session.as_deref(),
        target.window_token.as_deref(),
        worktree,
    )?;
    Ok(current.is_some())
}

/// What a worktree's metadata says about its window or session.
struct MuxTarget {
    mode: MuxMode,
    name: String,
    parent_session: Option<String>,
    window_token: Option<String>,
}

impl MuxTarget {
    fn of(context: &WorkflowContext, handle: &str, worktree: &Path) -> Self {
        let workdir = Some(worktree);
        let mode = git::get_worktree_mode_opt_in(handle, workdir).unwrap_or(MuxMode::Window);
        let (name, parent_session, window_token) = match mode {
            MuxMode::Session => (
                git::get_worktree_target_session_in(handle, workdir),
                None,
                None,
            ),
            MuxMode::Window => (
                git::get_worktree_target_window_in(handle, workdir),
                git::get_worktree_window_session_in(handle, workdir),
                context
                    .mux
                    .supports_window_ownership()
                    .then(|| git::get_worktree_window_token_in(handle, workdir))
                    .flatten(),
            ),
        };
        Self {
            mode,
            name: name.unwrap_or_else(|| handle.to_string()),
            parent_session,
            window_token,
        }
    }
}
