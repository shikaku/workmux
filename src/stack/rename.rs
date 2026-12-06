//! Renaming a whole stack: everything is checked before anything is renamed,
//! and a failure takes back what was renamed already.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};

use super::add::target_name;
use super::record::{StackMemberRecord, StackRecord};
use super::scope::handle_of;
use crate::config::MuxMode;
use crate::multiplexer::WindowTarget;
use crate::multiplexer::util::prefixed;
use crate::state::StateStore;
use crate::util::canon_or_self;
use crate::workflow::WorkflowContext;
use crate::workflow::rename::{duplicate_name_regex, remap_duplicate_name};
use crate::{git, naming};

/// What becomes of one worktree.
struct Step {
    context: WorkflowContext,
    /// Position in the record.
    index: usize,
    name: String,
    old_handle: String,
    new_handle: String,
    old_path: PathBuf,
    new_path: PathBuf,
    /// Directory of the member's project inside the worktree.
    rel_dir: PathBuf,
    /// Set when the branch is renamed too.
    branches: Option<(String, String)>,
    target: Option<TargetStep>,
}

/// What becomes of a worktree's window or session. One that was opened with a
/// name of its own keeps it.
struct TargetStep {
    mode: MuxMode,
    new_name: String,
    /// The name is in the worktree's metadata.
    stored: bool,
    old_full: String,
    new_full: String,
    parent_session: Option<String>,
    windows: Vec<WindowTarget>,
}

/// Rename the worktrees of the stack so that the main one is called
/// `new_name`. The others keep their suffixes.
pub fn run(mut record: StackRecord, new_name: &str, rename_branch: bool) -> Result<()> {
    let cwd = std::env::current_dir().ok();
    let steps = plan(&record, new_name, rename_branch)?;

    let original = record.clone();
    record.rename_absent_main(new_name)?;
    for (index, step) in steps.iter().enumerate() {
        let renamed = step.apply().and_then(|()| {
            record.renamed(step);
            record.store()
        });
        if let Err(error) = renamed {
            let error = error.context(format!("Failed to rename stack member '{}'", step.name));
            return Err(roll_back(original, &steps[..=index], error));
        }
    }

    for step in &steps {
        step.report();
        step.rename_target();
        step.migrate_state();
    }
    if steps
        .iter()
        .any(|step| step.moves() && step.has_open_target())
    {
        println!(
            "\nPrograms running in these worktrees keep the old path: restart agents and servers."
        );
    }
    let moved = steps.iter().find_map(|step| {
        let rest = cwd.as_ref()?.strip_prefix(&step.old_path).ok()?;
        step.moves().then(|| step.new_path.join(rest))
    });
    if let Some(dir) = moved {
        eprintln!(
            "\nNote: your shell's working directory is stale. Run 'cd {}' to refresh.",
            dir.display()
        );
    }
    Ok(())
}

/// Check everything that can be checked, and report all the problems at once.
fn plan(record: &StackRecord, new_name: &str, rename_branch: bool) -> Result<Vec<Step>> {
    let new_main = naming::derive_target_name(new_name)?;
    let mut steps: Vec<Step> = Vec::new();
    let mut errors = Vec::new();
    for member in record.live_members() {
        match Step::new(record, member, new_name, &new_main, rename_branch) {
            Ok(step) => steps.push(step),
            Err(error) => errors.push(format!("{}: {error:#}", member.name)),
        }
    }
    steps.retain(|step| step.moves() || step.branches.is_some());
    if errors.is_empty() && steps.is_empty() {
        bail!("Nothing to rename: the stack is called '{new_main}' already");
    }
    for (index, step) in steps.iter().enumerate() {
        if let Err(error) = step.check(&steps) {
            errors.push(format!("{}: {error:#}", step.name));
        }
        if let Some(other) = steps[..index]
            .iter()
            .find(|other| other.new_path == step.new_path)
        {
            errors.push(format!(
                "{}: '{}' is the new path of '{}' too",
                step.name,
                step.new_path.display(),
                other.name
            ));
        }
    }
    if !errors.is_empty() {
        bail!(
            "Cannot rename the stack, nothing was renamed:\n  {}",
            errors.join("\n  ")
        );
    }
    Ok(steps)
}

/// Give the worktrees in `steps` their old names back and add to `error` what
/// could not be. The record says what each is called in the end.
fn roll_back(original: StackRecord, steps: &[Step], error: anyhow::Error) -> anyhow::Error {
    let mut error = error.context("The stack was not renamed");
    let mut record = original;
    for step in steps.iter().rev() {
        if let Err(undo) = step.undo() {
            let path = if step.moves() && step.new_path.exists() {
                record.renamed(step);
                &step.new_path
            } else {
                &step.old_path
            };
            error = error.context(format!(
                "Could not take back the renaming of stack member '{}', which is now at '{}': \
                 {undo:#}",
                step.name,
                path.display()
            ));
        }
    }
    if let Err(store) = record.store() {
        error = error.context(format!("Could not restore the stack's record: {store:#}"));
    }
    error
}

impl Step {
    fn new(
        record: &StackRecord,
        member: &StackMemberRecord,
        new_name: &str,
        new_main: &str,
        rename_branch: bool,
    ) -> Result<Self> {
        let context = member.context(None, None)?;
        let old_path = canon_or_self(&member.worktree);
        let old_handle = handle_of(&old_path)?;
        let new_handle =
            naming::derive_target_name(&format!("{new_name}{}", record.suffix(member)))?;
        let branches = if rename_branch {
            let branch =
                git::worktree_branch_in(&old_path, &context.execution_dir)?.ok_or_else(|| {
                    anyhow!("no branch is checked out, so --branch has none to rename")
                })?;
            (branch != new_handle).then(|| (branch, new_handle.clone()))
        } else {
            None
        };
        let rel_dir = canon_or_self(&member.dir)
            .strip_prefix(&old_path)
            .map(Path::to_path_buf)
            .unwrap_or_default();
        let target = TargetStep::new(record, member, &context, new_main, &old_path)?;
        Ok(Self {
            index: record
                .members
                .iter()
                .position(|other| other.worktree == member.worktree)
                .context("The member is not in the record")?,
            name: member.name.clone(),
            new_path: old_path.with_file_name(&new_handle),
            context,
            old_handle,
            new_handle,
            old_path,
            rel_dir,
            branches,
            target,
        })
    }

    fn moves(&self) -> bool {
        self.old_handle != self.new_handle
    }

    fn check(&self, steps: &[Step]) -> Result<()> {
        let workdir = Some(self.context.execution_dir.as_path());
        if self.moves() {
            if self.new_path.exists() {
                bail!("'{}' already exists", self.new_path.display());
            }
            if let Ok((path, _)) = git::find_worktree_in(&self.new_handle, workdir)
                && canon_or_self(&path) != self.old_path
            {
                bail!("a worktree named '{}' already exists", self.new_handle);
            }
        }
        if let Some((_, new)) = &self.branches
            && git::local_branch_exists_in(new, workdir)?
        {
            bail!("branch '{new}' already exists");
        }
        match &self.target {
            Some(target) => target.check(&self.context, steps),
            None => Ok(()),
        }
    }

    /// Rename the directory, the metadata and the branch. The git helpers work
    /// in the current directory, which must not be the one that moves.
    fn apply(&self) -> Result<()> {
        self.context.chdir_to_main_worktree()?;
        if self.moves() {
            git::migrate_worktree_meta(&self.old_handle, &self.new_handle)
                .context("Failed to migrate worktree metadata")?;
            git::move_worktree(&self.old_path, &self.new_path)
                .context("Failed to move worktree (is the directory in use?)")?;
        }
        if let Some((old, new)) = &self.branches {
            git::rename_branch(old, new)?;
        }
        Ok(())
    }

    /// Take back whatever `apply` got done.
    fn undo(&self) -> Result<()> {
        self.context.chdir_to_main_worktree()?;
        if let Some((old, new)) = &self.branches
            && !git::local_branch_exists_in(old, None)?
        {
            git::rename_branch(new, old)?;
        }
        if self.moves() {
            if !self.old_path.exists() {
                git::move_worktree(&self.new_path, &self.old_path)?;
            }
            git::migrate_worktree_meta(&self.new_handle, &self.old_handle)?;
        }
        Ok(())
    }

    fn has_open_target(&self) -> bool {
        match &self.target {
            Some(target) if target.mode == MuxMode::Session => self
                .context
                .mux
                .session_exists(&target.new_full)
                .unwrap_or(false),
            Some(target) => !target.windows.is_empty(),
            None => false,
        }
    }

    fn report(&self) {
        let repo = handle_of(&self.context.main_worktree_root).unwrap_or_default();
        if self.moves() {
            println!(
                "✓ Renamed {repo}/{} -> {} (stack member '{}')",
                self.old_handle, self.new_handle, self.name
            );
        }
        if let Some((old, new)) = &self.branches {
            println!("✓ Renamed branch '{old}' -> '{new}' in {repo}");
        }
    }

    /// Rename the windows or the session. The worktree is renamed by now, so a
    /// failure is only reported.
    fn rename_target(&self) {
        if let Some(target) = &self.target
            && let Err(error) = target.rename(&self.context, &self.new_handle, &self.new_path)
        {
            eprintln!(
                "workmux: could not rename the window of stack member '{}': {error:#}",
                self.name
            );
        }
    }

    /// Point the state of the worktree's agents at its new path.
    fn migrate_state(&self) {
        if !self.moves() {
            return;
        }
        // A window that keeps its name is in no need of a new one.
        let (old_full, new_full) = match &self.target {
            Some(target) => (target.old_full.as_str(), target.new_full.as_str()),
            None => (self.old_handle.as_str(), self.new_handle.as_str()),
        };
        let migrated = StateStore::new().and_then(|store| {
            store.migrate_worktree_paths(&self.old_path, &self.new_path, old_full, new_full)?;
            store.migrate_container_handle(
                &self.old_handle,
                &self.new_handle,
                &self.old_path,
                &self.new_path,
            )
        });
        if let Err(error) = migrated {
            eprintln!(
                "workmux: could not update the agent state of stack member '{}': {error:#}",
                self.name
            );
        }
    }
}

impl TargetStep {
    /// `None` when nothing is to be renamed.
    fn new(
        record: &StackRecord,
        member: &StackMemberRecord,
        context: &WorkflowContext,
        new_main: &str,
        worktree: &Path,
    ) -> Result<Option<Self>> {
        let workdir = Some(worktree);
        if !git::get_worktree_attachment_in(&member.handle, workdir).manages_mux() {
            return Ok(None);
        }
        let mode =
            git::get_worktree_mode_opt_in(&member.handle, workdir).unwrap_or(MuxMode::Window);
        let old_main = record.main_handle(member);
        let (default, new_name) = if member.is_main() {
            (member.handle.clone(), new_main.to_string())
        } else {
            (
                target_name(old_main, &member.name),
                target_name(new_main, &member.name),
            )
        };
        let old_name = member.mux_target(mode, old_main);
        if old_name != default || old_name == new_name {
            return Ok(None);
        }
        let stored = match mode {
            MuxMode::Window => git::get_worktree_target_window_in(&member.handle, workdir),
            MuxMode::Session => git::get_worktree_target_session_in(&member.handle, workdir),
        };
        let old_full = prefixed(&context.prefix, &old_name);
        let new_full = prefixed(&context.prefix, &new_name);
        let parent_session = git::get_worktree_window_session_in(&member.handle, workdir)
            .filter(|_| mode == MuxMode::Window);
        // Found before the worktree moves: windows of an older workmux are
        // recognized by the path they are in.
        let mut windows = Vec::new();
        if mode == MuxMode::Window && context.mux.is_running().unwrap_or(false) {
            let token = git::get_worktree_window_token_in(&member.handle, workdir)
                .filter(|_| context.mux.supports_window_ownership());
            windows = match token {
                Some(token) => context
                    .mux
                    .resolve_owned_window_targets(
                        &token,
                        &old_full,
                        parent_session.as_deref(),
                        worktree,
                    )?
                    .into_iter()
                    .map(|owned| owned.target)
                    .collect(),
                None => {
                    let pattern = duplicate_name_regex(&old_full);
                    Self::names(context, parent_session.as_deref())?
                        .into_iter()
                        .filter(|name| pattern.is_match(name))
                        .map(|name| WindowTarget::new(name, parent_session.clone()))
                        .collect()
                }
            };
        }
        Ok(Some(Self {
            mode,
            new_name,
            stored: stored.is_some(),
            old_full,
            new_full,
            parent_session,
            windows,
        }))
    }

    fn names(context: &WorkflowContext, parent_session: Option<&str>) -> Result<Vec<String>> {
        let names = match parent_session {
            Some(session) => context.mux.get_window_names_in_session(session)?,
            None => context.mux.get_all_window_names()?,
        };
        Ok(names.into_iter().collect())
    }

    /// The new name must be free, or be the old one of another member.
    fn check(&self, context: &WorkflowContext, steps: &[Step]) -> Result<()> {
        if !context.mux.is_running().unwrap_or(false) {
            return Ok(());
        }
        match self.mode {
            MuxMode::Session => {
                if context.mux.session_exists(&self.new_full)? {
                    bail!("session '{}' already exists", self.new_full);
                }
            }
            MuxMode::Window => {
                let pattern = duplicate_name_regex(&self.new_full);
                let own: Vec<&str> = steps
                    .iter()
                    .filter_map(|step| step.target.as_ref())
                    .flat_map(|target| &target.windows)
                    .map(|window| window.full_name.as_str())
                    .collect();
                let names = Self::names(context, self.parent_session.as_deref())?;
                if let Some(name) = names
                    .iter()
                    .find(|name| pattern.is_match(name) && !own.contains(&name.as_str()))
                {
                    bail!("window '{name}' already exists");
                }
            }
        }
        Ok(())
    }

    fn rename(&self, context: &WorkflowContext, handle: &str, worktree: &Path) -> Result<()> {
        // First, as workmux finds a window by its name when it has no token.
        if self.stored {
            let key = match self.mode {
                MuxMode::Window => "target-window",
                MuxMode::Session => "target-session",
            };
            git::set_worktree_meta_in(handle, key, &self.new_name, Some(worktree))?;
        }
        if !context.mux.is_running().unwrap_or(false) {
            return Ok(());
        }
        if self.mode == MuxMode::Session {
            if context.mux.session_exists(&self.old_full)? {
                context.mux.rename_session(&self.old_full, &self.new_full)?;
            }
            return Ok(());
        }
        for window in &self.windows {
            let name = remap_duplicate_name(&window.full_name, &self.old_full, &self.new_full);
            match &window.window_id {
                // tmux takes a window's id wherever it takes a pane's.
                Some(id) => context.mux.rename_window_at_pane(id, &name)?,
                None => context.mux.rename_window(&window.full_name, &name)?,
            }
        }
        Ok(())
    }
}

impl StackRecord {
    /// What the branch and the handle of `member` add to those of the main
    /// worktree.
    fn suffix<'a>(&self, member: &'a StackMemberRecord) -> &'a str {
        let Some(main) = self.members.iter().find(|member| member.is_main()) else {
            return "";
        };
        member
            .branch
            .strip_prefix(&main.branch)
            .or_else(|| member.handle.strip_prefix(&main.handle))
            .unwrap_or_default()
    }

    /// The windows of the members are named after the main worktree, also when
    /// it is gone.
    fn rename_absent_main(&mut self, new_name: &str) -> Result<()> {
        let is_live = self.live_members().any(StackMemberRecord::is_main);
        if !is_live && let Some(main) = self.members.iter_mut().find(|member| member.is_main()) {
            main.handle = naming::derive_target_name(new_name)?;
        }
        Ok(())
    }

    /// Note that `step` was done.
    fn renamed(&mut self, step: &Step) {
        let member = &mut self.members[step.index];
        member.handle = step.new_handle.clone();
        member.worktree = step.new_path.clone();
        member.dir = step.new_path.join(&step.rel_dir);
        if let Some((_, new)) = &step.branches {
            member.branch = new.clone();
            if member.is_main() {
                self.feature = new.clone();
            }
        }
    }
}
