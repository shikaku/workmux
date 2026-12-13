//! Renaming a whole stack.
//!
//! Every member is planned and checked before anything changes, with the
//! parts the rename of one worktree is made of (`workflow::rename`). Then:
//!
//! 1. the intent goes into the stack's record (`journal`);
//! 2. every member is moved: branch, metadata, directory. A failure here
//!    takes the moves back, and if that works nothing was renamed;
//! 3. windows or sessions, agent state and `post_rename` hooks follow, for
//!    all members. A failure here stays: the record keeps the intent, the
//!    exit code says so, and running the same command again goes on from
//!    wherever each member is. It never goes back.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};
use serde::Serialize;

use super::add::target_name;
use super::config::env_key;
use super::journal::{PendingMember, PendingNames, PendingRename, Place};
use super::record::{META_KEY, StackMemberRecord, StackRecord};
use super::scope::{handle_of, outside_stacks, same_path};
use crate::agent_error::{AgentError, AgentErrorKind};
use crate::cmd::ShellOutput;
use crate::config::MuxMode;
use crate::util::canon_or_self;
use crate::workflow::WorkflowContext;
use crate::workflow::rename::{self as workflow, Names, RenamePlan, RenameReport, Step, Steps};
use crate::{git, naming};

pub struct Request<'a> {
    pub new_name: &'a str,
    pub rename_branch: bool,
    pub dry_run: bool,
    pub json: bool,
}

/// The stack that `workmux rename old_name ...` run in `cwd` is about, and
/// the name of the member it names. A stack whose rename is not finished is
/// also found by what a member was called before.
pub fn find(old_name: &str, cwd: &Path) -> Result<Option<(StackRecord, String)>> {
    if let Some((record, member)) = super::find(old_name, cwd)? {
        return Ok(Some((record, member.name)));
    }
    // A worktree that has the name now is the one that is meant.
    if outside_stacks() || git::find_worktree_in(old_name, Some(cwd)).is_ok() {
        return Ok(None);
    }
    let Ok(repository) = git::get_main_worktree_root_in(Some(cwd)) else {
        return Ok(None);
    };
    let here = |names: &PendingNames| {
        git::get_main_worktree_root_in(Some(&names.worktree))
            .is_ok_and(|root| same_path(&root, &repository))
    };
    for record in StackRecord::load_all()? {
        let named = record.rename.as_ref().and_then(|pending| {
            pending.members.iter().find(|entry| {
                (entry.old.handle == old_name || entry.old.branch.as_deref() == Some(old_name))
                    && entry.present().is_some_and(here)
            })
        });
        if let Some(name) = named.map(|entry| entry.name.clone()) {
            return Ok(Some((record, name)));
        }
    }
    Ok(None)
}

/// Rename the worktrees of the stack so that the main one is called
/// `request.new_name`, or finish a rename that an earlier run left. The
/// others keep their suffixes. `named` is the member the command named: the
/// JSON output is about it first.
pub fn run(record: StackRecord, named: &str, request: &Request) -> Result<()> {
    let cwd = std::env::current_dir().ok().map(|dir| canon_or_self(&dir));
    let mut rename = Rename::plan(record, named, request)?;

    let problems = rename.all_problems();
    if request.dry_run {
        rename.print_plan(request.json)?;
        if !problems.is_empty() {
            bail!("Cannot rename the stack:\n  {}", problems.join("\n  "));
        }
        return Ok(());
    }
    if !problems.is_empty() {
        if request.json {
            rename.print_plan(true)?;
        }
        if rename.resumed {
            return Err(AgentError::error(
                AgentErrorKind::RenameIncomplete,
                format!(
                    "Cannot finish the rename of the stack to '{}':\n  {}",
                    rename.new_main,
                    problems.join("\n  ")
                ),
            ));
        }
        bail!(
            "Cannot rename the stack, nothing was renamed:\n  {}",
            problems.join("\n  ")
        );
    }

    // Hook output must not mix with the JSON on stdout.
    let hook_output = if request.json {
        ShellOutput::RedirectToStderr
    } else {
        ShellOutput::Inherit
    };
    rename.apply(hook_output)?;
    rename.print_report(request.json)?;

    let moved = rename.members.iter().find_map(|member| {
        let rest = cwd
            .as_ref()?
            .strip_prefix(canon_parent(&member.plan.old.path))
            .ok()?;
        (member.steps.worktree == Step::Done).then(|| member.plan.new.path.join(rest))
    });
    if let Some(dir) = moved {
        eprintln!(
            "\nNote: your shell's working directory is stale. Run 'cd {}' to refresh.",
            dir.display()
        );
    }

    let failures = rename.failures();
    if failures.is_empty() {
        return Ok(());
    }
    let failed: Vec<String> = failures
        .iter()
        .map(|(member, step, _)| format!("{member}: {step}"))
        .collect();
    Err(AgentError::error(
        AgentErrorKind::RenameIncomplete,
        format!(
            "The stack was renamed to '{}' only in part (failed: {}). Run {} again to finish.",
            rename.new_main,
            failed.join(", "),
            rename.command(),
        ),
    ))
}

/// A path whose last part may not exist any more, with the rest resolved.
fn canon_parent(path: &Path) -> PathBuf {
    match (path.parent(), path.file_name()) {
        (Some(parent), Some(name)) => canon_or_self(parent).join(name),
        _ => path.to_path_buf(),
    }
}

/// One worktree of the stack in the rename.
struct Member {
    name: String,
    main: bool,
    /// Position in the record.
    index: usize,
    context: WorkflowContext,
    plan: RenamePlan,
    /// Names of the window or session, without the prefix.
    targets: (String, String),
    /// What the member's handle adds to the main worktree's.
    suffix: String,
    /// Its hooks ran through in an earlier run.
    hooks_done: bool,
    steps: Steps,
    tmux_renamed: usize,
    agents_migrated: usize,
}

impl Member {
    fn moves(&self) -> bool {
        self.plan.old.handle != self.plan.new.handle
    }

    /// The directory or the branch gets a new name: what the hooks are for.
    fn renames(&self) -> bool {
        self.moves() || self.plan.old.branch != self.plan.new.branch
    }

    fn changes(&self) -> bool {
        self.renames() || self.targets.0 != self.targets.1
    }

    fn repository(&self) -> String {
        handle_of(&self.context.main_worktree_root).unwrap_or_default()
    }

    /// A member of a stack that is renamed for the first time.
    fn fresh(
        record: &StackRecord,
        member: &StackMemberRecord,
        request: &Request,
        new_main: &str,
    ) -> Result<Self> {
        let context = member.context(None, None)?;
        refuse_jj(&context)?;
        let old_path = canon_or_self(&member.worktree);
        let old_handle = handle_of(&old_path)?;
        let suffix = record.suffix(member).to_string();
        // The branch gets the name as it was typed, the handle its slug: as
        // `add` names them.
        let wanted = format!("{}{suffix}", request.new_name);
        let new_handle = naming::derive_target_name(&wanted)?;
        let branch = checked_out(&old_path, &context)?;
        let branch_rename = match (&branch, request.rename_branch) {
            (None, true) => bail!("no branch is checked out, so --branch has none to rename"),
            (Some(branch), true) if *branch != wanted => Some((branch.clone(), wanted.clone())),
            _ => None,
        };
        let new_branch = if request.rename_branch {
            Some(wanted)
        } else {
            branch.clone()
        };
        let rel_dir = canon_or_self(&member.dir)
            .strip_prefix(&old_path)
            .map(Path::to_path_buf)
            .unwrap_or_default();
        let new_path = old_path.with_file_name(&new_handle);
        let targets = targets(record, member, new_main);
        let subject = workflow::Subject {
            old: Names {
                dir: Some(old_path.join(&rel_dir)),
                handle: old_handle.clone(),
                path: old_path,
                branch,
            },
            new: Names {
                dir: Some(new_path.join(&rel_dir)),
                handle: new_handle,
                path: new_path,
                branch: new_branch,
            },
            resumed: false,
            moved: false,
            meta_handle: old_handle,
            rename_branch: request.rename_branch,
            branch: branch_rename,
            targets: Some(targets.clone()),
            marks_origin: false,
            own_stack: Some(record.id.clone()),
        };
        Ok(Self {
            name: member.name.clone(),
            main: member.is_main(),
            index: record.index_of(member)?,
            plan: workflow::build(subject, &context)?,
            context,
            targets,
            suffix,
            hooks_done: false,
            steps: Steps::default(),
            tmux_renamed: 0,
            agents_migrated: 0,
        })
    }

    /// A member of a rename that an earlier run left: its names are in the
    /// record, where it is now is looked up. `None` for a member whose
    /// worktree is at neither path any more, which the rename goes on
    /// without.
    fn resumed(
        record: &StackRecord,
        pending: &PendingRename,
        entry: &PendingMember,
    ) -> Result<Option<Self>> {
        let Some(present) = entry.present() else {
            return Ok(None);
        };
        let member = record
            .members
            .iter()
            .find(|member| member.name == entry.name)
            .with_context(|| format!("'{}' is not in the stack's record", entry.name))?;
        let context = member.context(None, None)?;
        let points_here = |handle: &str| {
            git::get_worktree_meta_in(handle, META_KEY, Some(&present.worktree)).as_deref()
                == Some(record.id.as_str())
        };
        let (meta_old, meta_new) = (
            points_here(&entry.old.handle),
            points_here(&entry.new.handle),
        );
        let moved = if !entry.moves() {
            true
        } else if entry.old.worktree.exists() && entry.new.worktree.exists() {
            // Something else took one of the paths: the metadata tells.
            meta_new && !meta_old
        } else {
            entry.new.worktree.exists()
        };
        let now = checked_out(&present.worktree, &context)?;
        let branch_rename = match (&entry.new.branch, now) {
            (Some(wanted), Some(now)) if pending.rename_branch && *wanted != now => {
                Some((now, wanted.clone()))
            }
            _ => None,
        };
        let names = |names: &PendingNames| Names {
            handle: names.handle.clone(),
            path: names.worktree.clone(),
            dir: Some(names.dir.clone()),
            branch: names.branch.clone(),
        };
        let targets = (entry.old.target.clone(), entry.new.target.clone());
        let subject = workflow::Subject {
            old: names(&entry.old),
            new: names(&entry.new),
            resumed: true,
            moved,
            meta_handle: if meta_old {
                entry.old.handle.clone()
            } else {
                entry.new.handle.clone()
            },
            rename_branch: pending.rename_branch,
            branch: branch_rename,
            targets: Some(targets.clone()),
            marks_origin: false,
            own_stack: Some(record.id.clone()),
        };
        Ok(Some(Self {
            name: entry.name.clone(),
            main: member.is_main(),
            index: record.index_of(member)?,
            plan: workflow::build(subject, &context)?,
            context,
            targets,
            suffix: entry
                .suffix
                .clone()
                .or_else(|| member.suffix.clone())
                .unwrap_or_default(),
            hooks_done: entry.hooks_done,
            steps: Steps::default(),
            tmux_renamed: 0,
            agents_migrated: 0,
        }))
    }

    fn journal(&self) -> PendingMember {
        let names = |names: &Names, target: &str| PendingNames {
            handle: names.handle.clone(),
            worktree: names.path.clone(),
            dir: names.dir.clone().unwrap_or_else(|| names.path.clone()),
            branch: names.branch.clone(),
            target: target.to_string(),
        };
        PendingMember {
            name: self.name.clone(),
            old: names(&self.plan.old, &self.targets.0),
            new: names(&self.plan.new, &self.targets.1),
            hooks_done: self.hooks_done,
            suffix: (!self.main).then(|| self.suffix.clone()),
        }
    }

    fn report(&self) -> RenameReport {
        RenameReport {
            plan: self.plan.clone(),
            steps: self.steps.clone(),
            tmux_renamed: self.tmux_renamed,
            agents_migrated: self.agents_migrated,
        }
    }
}

fn refuse_jj(context: &WorkflowContext) -> Result<()> {
    if context.jj {
        bail!("renaming is not supported in jj repositories");
    }
    Ok(())
}

/// The branch checked out in the worktree at `path`; `None` for a detached
/// HEAD.
fn checked_out(path: &Path, context: &WorkflowContext) -> Result<Option<String>> {
    git::list_worktrees_in(Some(&context.execution_dir))?
        .into_iter()
        .find(|(listed, _)| same_path(listed, path))
        .map(|(_, branch)| (branch != "(detached)").then_some(branch))
        .ok_or_else(|| anyhow!("Worktree '{}' is not registered", path.display()))
}

/// The names of the member's window or session before and after, without the
/// prefix. One that was opened with a name of its own keeps it.
fn targets(record: &StackRecord, member: &StackMemberRecord, new_main: &str) -> (String, String) {
    let workdir = Some(member.worktree.as_path());
    let mode = git::get_worktree_mode_opt_in(&member.handle, workdir).unwrap_or(MuxMode::Window);
    let old_main = record.main_handle(member);
    let (default, renamed) = if member.is_main() {
        (member.handle.clone(), new_main.to_string())
    } else {
        (
            target_name(old_main, &member.name),
            target_name(new_main, &member.name),
        )
    };
    let old = member.mux_target(mode, old_main);
    if old == default {
        (old, renamed)
    } else {
        (old.clone(), old)
    }
}

struct Rename {
    record: StackRecord,
    /// The record as it was, for a rename that is taken back.
    original: StackRecord,
    members: Vec<Member>,
    /// What is in the way of the stack as a whole, or of a member that could
    /// not be planned.
    problems: Vec<String>,
    /// The member the command named, in `members`.
    named: usize,
    new_main: String,
    rename_branch: bool,
    /// With `rename_branch`, what the main worktree's branch is to be called:
    /// the new name as it was typed.
    main_branch: Option<String>,
    /// An earlier run left this rename unfinished.
    resumed: bool,
}

impl Rename {
    /// Check everything that can be checked. Changes nothing.
    fn plan(record: StackRecord, named: &str, request: &Request) -> Result<Self> {
        let new_main = naming::derive_target_name(request.new_name)?;
        let mut members = Vec::new();
        let mut problems = Vec::new();
        let resumed = record.rename.is_some();

        // The branch a rename that was started is going for is in its record.
        let main_branch = match &record.rename {
            Some(pending) => pending.rename_branch.then(|| pending.typed().to_string()),
            None => request.rename_branch.then(|| request.new_name.to_string()),
        };
        if let Some(pending) = &record.rename {
            // Another spelling of the name is another branch.
            let same = pending.new_name == new_main
                && pending.rename_branch == request.rename_branch
                && (!pending.rename_branch || pending.typed() == request.new_name);
            if !same {
                let hint = record.finish_hint().unwrap_or_default();
                bail!(
                    "A rename of this stack to '{}' is not finished. Finish it first: run {hint}",
                    pending.new_name
                );
            }
            for entry in &pending.members {
                match Member::resumed(&record, pending, entry) {
                    Ok(Some(member)) => members.push(member),
                    Ok(None) => eprintln!(
                        "workmux: the worktree of stack member '{}' is gone, going on without it",
                        entry.name
                    ),
                    Err(error) => problems.push(format!("{}: {error:#}", entry.name)),
                }
            }
        } else {
            for member in record.unreachable() {
                problems.push(format!(
                    "{}: '{}' cannot be reached (is its disk mounted?), and renaming the \
                     others would leave it behind",
                    member.name,
                    member.worktree.display()
                ));
            }
            let live: Vec<&StackMemberRecord> = record.live_members().collect();
            for member in live {
                match Member::fresh(&record, member, request, &new_main) {
                    Ok(member) => members.push(member),
                    Err(error) => problems.push(format!("{}: {error:#}", member.name)),
                }
            }
            if problems.is_empty() && !members.iter().any(Member::changes) {
                bail!("Nothing to rename: the stack is called '{new_main}' already");
            }
            problems.extend(clashes(&members));
        }

        if members.is_empty() {
            bail!(
                "Cannot rename the stack, nothing was renamed:\n  {}",
                if problems.is_empty() {
                    "none of its worktrees is left".to_string()
                } else {
                    problems.join("\n  ")
                }
            );
        }
        let mux = members[0].context.mux.clone();
        let mut plans: Vec<&mut RenamePlan> =
            members.iter_mut().map(|member| &mut member.plan).collect();
        workflow::check_mux(mux.as_ref(), &mut plans)?;

        Ok(Self {
            original: record.clone(),
            named: members
                .iter()
                .position(|member| member.name == named)
                .unwrap_or(0),
            record,
            members,
            problems,
            new_main,
            rename_branch: request.rename_branch,
            main_branch,
            resumed,
        })
    }

    /// Every problem, with the member it belongs to.
    fn all_problems(&self) -> Vec<String> {
        let of_members = self.members.iter().flat_map(|member| {
            member
                .plan
                .problems
                .iter()
                .map(move |problem| format!("{}: {problem}", member.name))
        });
        self.problems.iter().cloned().chain(of_members).collect()
    }

    /// The command that finishes the rename, as the named member's
    /// repository takes it.
    fn command(&self) -> String {
        let branch = if self.rename_branch { " --branch" } else { "" };
        format!(
            "'workmux rename {} {}{branch}'",
            self.members[self.named].plan.old.handle,
            self.main_branch.as_deref().unwrap_or(&self.new_main)
        )
    }

    fn failures(&self) -> Vec<(String, &'static str, String)> {
        self.members
            .iter()
            .flat_map(|member| {
                let steps = &member.steps;
                [
                    ("branch", &steps.branch),
                    ("worktree", &steps.worktree),
                    ("mux", &steps.mux),
                    ("agent_state", &steps.agent_state),
                    ("hook", &steps.hook),
                ]
                .into_iter()
                .filter_map(|(name, step)| match step {
                    Step::Failed { error } => Some((member.name.clone(), name, error.clone())),
                    _ => None,
                })
                .collect::<Vec<_>>()
            })
            .chain(
                self.problems
                    .iter()
                    .map(|problem| ("stack".to_string(), "record", problem.clone())),
            )
            .collect()
    }

    /// Carry the plan out. An error means nothing was renamed. Otherwise the
    /// members' steps say how far it got.
    fn apply(&mut self, hook_output: ShellOutput) -> Result<()> {
        if !self.resumed {
            self.record.rename = Some(PendingRename {
                new_name: self.new_main.clone(),
                rename_branch: self.rename_branch,
                new_branch: self.main_branch.clone(),
                members: self
                    .members
                    .iter()
                    .filter(|member| member.changes())
                    .map(Member::journal)
                    .collect(),
            });
            self.record
                .store()
                .context("Could not record the rename, so nothing was renamed")?;
        }
        // The current directory must not be one that moves.
        self.members[self.named].context.chdir_to_main_worktree()?;

        // While the old name and directory still tell whose they are.
        let mut unmarked = Vec::new();
        for (index, member) in self.members.iter().enumerate() {
            if let Err(error) = workflow::adopt(&member.plan, &member.context) {
                if !self.resumed {
                    self.original.store()?;
                    return Err(error.context(format!(
                        "Could not mark the windows of stack member '{}', so nothing was renamed",
                        member.name
                    )));
                }
                unmarked.push((index, error));
            }
        }

        for index in 0..self.members.len() {
            let Err(error) = self.move_member(index) else {
                continue;
            };
            if self.resumed {
                return Ok(());
            }
            return self.take_back(index, error);
        }

        for (index, member) in self.members.iter_mut().enumerate() {
            member.steps.mux = match unmarked.iter().find(|(failed, _)| *failed == index) {
                Some((_, error)) => Step::failed(error),
                None => {
                    workflow::rename_mux(&member.plan, &member.context, &mut member.tmux_renamed)
                }
            };
        }
        for member in &mut self.members {
            member.steps.agent_state =
                workflow::migrate_state(&member.plan, &mut member.agents_migrated);
        }
        self.run_hooks(hook_output);

        if self.failures().is_empty() {
            self.finish_record();
        }
        Ok(())
    }

    /// Branch, metadata and directory of one member, and the record after
    /// them. On failure the member's own branch is put back, its step says
    /// what failed, and the error is returned.
    fn move_member(&mut self, index: usize) -> Result<()> {
        let member = &mut self.members[index];
        match workflow::rename_branch(&member.plan) {
            Ok(step) => member.steps.branch = step,
            Err(error) => {
                member.steps.branch = Step::failed(&error);
                return Err(error);
            }
        }
        if member.plan.is_moved() {
            member.steps.worktree = workflow::settle_metadata(&member.plan);
            if let Step::Failed { error } = &member.steps.worktree {
                return Err(anyhow!("{error}"));
            }
        } else if member.moves() {
            if let Err((mut error, _)) = workflow::move_worktree(&member.plan) {
                if member.steps.branch == Step::Done {
                    match workflow::undo_branch(&member.plan) {
                        Ok(()) => member.steps.branch = Step::Skipped,
                        Err(undo) => error = error.context(format!("{undo:#}")),
                    }
                }
                member.steps.worktree = Step::failed(&error);
                return Err(error);
            }
            member.steps.worktree = Step::Done;
        }
        self.note_moved(index);
        self.record.store().inspect_err(|error| {
            self.members[index].steps.worktree = Step::failed(error);
        })
    }

    /// Write into the record where the member is now.
    fn note_moved(&mut self, index: usize) {
        let member = &self.members[index];
        let entry = &mut self.record.members[member.index];
        let new = &member.plan.new;
        entry.handle = new.handle.clone();
        entry.worktree = new.path.clone();
        entry.dir = new.dir.clone().unwrap_or_else(|| new.path.clone());
        if !entry.is_main() && entry.suffix.is_none() {
            entry.suffix = Some(member.suffix.clone());
        }
        if self.rename_branch
            && let Some(branch) = &new.branch
        {
            entry.branch = branch.clone();
            if entry.is_main() {
                self.record.feature = branch.clone();
            }
        }
    }

    /// Give the members before `failed` their old names back. When every
    /// member is where it was, the record is too and the error says that
    /// nothing was renamed. When not, the rename stays unfinished.
    fn take_back(&mut self, failed: usize, error: anyhow::Error) -> Result<()> {
        let mut left = Vec::new();
        for member in self.members[..failed].iter_mut().rev() {
            // A step that is taken back is not reported as done.
            if member.steps.worktree == Step::Done {
                match workflow::undo_move(&member.plan) {
                    Ok(()) => member.steps.worktree = Step::Skipped,
                    Err(undo) => {
                        left.push(format!("{}: {undo:#}", member.name));
                        continue;
                    }
                }
            }
            if member.steps.branch == Step::Done {
                match workflow::undo_branch(&member.plan) {
                    Ok(()) => member.steps.branch = Step::Skipped,
                    Err(undo) => left.push(format!("{}: {undo:#}", member.name)),
                }
            }
        }
        // The member that failed puts its own branch back, and may fail at
        // that too.
        let member = &self.members[failed];
        if member.steps.branch == Step::Done
            && let Some(branch) = &member.plan.new.branch
        {
            left.push(format!("{}: its branch is still '{branch}'", member.name));
        }
        let id = self.record.id.clone();
        let everything_back = left.is_empty()
            && self.record.rename.as_ref().is_some_and(|pending| {
                pending
                    .members
                    .iter()
                    .all(|entry| !entry.moves() || entry.place(&id) == Place::Old)
            });
        if everything_back {
            self.original.store()?;
            return Err(error
                .context(format!(
                    "Failed to rename stack member '{}'",
                    self.members[failed].name
                ))
                .context("The stack was not renamed"));
        }
        for problem in &left {
            eprintln!("workmux: could not take back the renaming of stack member {problem}");
        }
        // The members say where they are; the intent stays for the next run.
        self.record.settle();
        if let Err(store) = self.record.store() {
            self.problems
                .push(format!("could not write the stack's record: {store:#}"));
        }
        Ok(())
    }

    /// The members' hooks first, the main worktree's last: it may read what
    /// the others set up, so it waits for a later run when one of theirs
    /// failed. A member whose hooks ran through is not run again.
    fn run_hooks(&mut self, output: ShellOutput) {
        let mut order: Vec<usize> = (0..self.members.len()).collect();
        order.sort_by_key(|index| self.members[*index].main);
        let mut failed: Option<String> = None;
        for index in order {
            let member = &self.members[index];
            if !member.renames() {
                continue;
            }
            let step = if member.hooks_done {
                Step::Already
            } else if let Some(other) = failed.as_ref().filter(|_| member.main) {
                Step::Failed {
                    error: format!("not run: the hooks of stack member '{other}' failed first"),
                }
            } else {
                workflow::run_hooks(&member.plan, &member.context, output, &self.hook_env(index))
            };
            match &step {
                Step::Done => self.note_hooks_done(index),
                Step::Failed { .. } if !member.main => failed = Some(member.name.clone()),
                _ => {}
            }
            self.members[index].steps.hook = step;
        }
    }

    fn hook_env(&self, index: usize) -> Vec<(String, String)> {
        let dir = |member: &Member| {
            let new = &member.plan.new;
            canon_or_self(new.dir.as_ref().unwrap_or(&new.path))
                .to_string_lossy()
                .into_owned()
        };
        let member = &self.members[index];
        let mut env = vec![
            ("WM_STACK_MEMBER".to_string(), member.name.clone()),
            ("WM_CONFIG_DIR".to_string(), dir(member)),
        ];
        if member.main {
            env.extend(
                self.members
                    .iter()
                    .filter(|other| !other.main)
                    .map(|other| (env_key(&other.name), dir(other))),
            );
        }
        env
    }

    fn note_hooks_done(&mut self, index: usize) {
        self.members[index].hooks_done = true;
        let name = &self.members[index].name;
        if let Some(entry) = self
            .record
            .rename
            .as_mut()
            .and_then(|pending| pending.members.iter_mut().find(|entry| entry.name == *name))
        {
            entry.hooks_done = true;
        }
        // A record that is not written only runs the hooks once more.
        if let Err(error) = self.record.store() {
            eprintln!("workmux: could not note that the hooks of '{name}' ran: {error:#}");
        }
    }

    /// Everything is done: the record forgets the rename. A main worktree
    /// that is gone is renamed in the record, as the windows of the members
    /// are named after it.
    fn finish_record(&mut self) {
        self.record.rename = None;
        if !self.members.iter().any(|member| member.main)
            && let Some(main) = self
                .record
                .members
                .iter_mut()
                .find(|member| member.is_main())
        {
            main.handle = self.new_main.clone();
            if let Some(branch) = &self.main_branch {
                main.branch = branch.clone();
                self.record.feature = branch.clone();
            }
        }
        if let Err(error) = self.record.store() {
            self.problems
                .push(format!("could not write the stack's record: {error:#}"));
        }
    }

    fn print_plan(&self, json: bool) -> Result<()> {
        if json {
            let mut named = self.members[self.named].plan.clone();
            named.problems = self.all_problems();
            let output = Output {
                named,
                stack: self.stack_info(),
                members: self
                    .members
                    .iter()
                    .map(|member| OutputMember {
                        name: &member.name,
                        main: member.main,
                        body: &member.plan,
                    })
                    .collect(),
            };
            println!("{}", serde_json::to_string_pretty(&output)?);
            return Ok(());
        }
        if self.resumed {
            println!(
                "Would finish the rename of the stack to '{}'",
                self.new_main
            );
        } else {
            println!("Would rename the stack to '{}'", self.new_main);
        }
        for member in &self.members {
            println!("Stack member '{}' ({}):", member.name, member.repository());
            crate::command::rename::print_plan(&member.plan);
        }
        if !self.problems.is_empty() {
            println!("Problems of the stack:");
            for problem in &self.problems {
                println!("  - {problem}");
            }
        }
        Ok(())
    }

    fn print_report(&self, json: bool) -> Result<()> {
        if json {
            let mut named = self.members[self.named].report();
            named.plan.problems = self.all_problems();
            let reports: Vec<RenameReport> = self.members.iter().map(Member::report).collect();
            let output = Output {
                named,
                stack: self.stack_info(),
                members: self
                    .members
                    .iter()
                    .zip(&reports)
                    .map(|(member, report)| OutputMember {
                        name: &member.name,
                        main: member.main,
                        body: report,
                    })
                    .collect(),
            };
            println!("{}", serde_json::to_string_pretty(&output)?);
        } else {
            self.print_text();
        }
        for (member, step, error) in self.failures() {
            eprintln!("✗ {member}: {step}: {error}");
        }
        Ok(())
    }

    fn print_text(&self) {
        if self.resumed {
            println!("Finishing the rename of the stack to '{}'", self.new_main);
        }
        let mut done = false;
        for member in &self.members {
            let (plan, steps, repo) = (&member.plan, &member.steps, member.repository());
            if steps.worktree == Step::Done && !plan.is_moved() {
                println!(
                    "✓ Renamed {repo}/{} -> {} (stack member '{}')",
                    plan.old.handle, plan.new.handle, member.name
                );
            }
            if steps.branch == Step::Done
                && let (Some(old), Some(new)) = (&plan.old.branch, &plan.new.branch)
            {
                println!("✓ Renamed branch '{old}' -> '{new}' in {repo}");
            }
            if steps.hook == Step::Done {
                println!("✓ Ran post_rename hooks of stack member '{}'", member.name);
            }
            done |= [
                &steps.branch,
                &steps.worktree,
                &steps.mux,
                &steps.agent_state,
                &steps.hook,
            ]
            .contains(&&Step::Done);
        }
        let count = |noun: &str, count: usize| {
            let plural = if count == 1 { "" } else { "s" };
            format!("{count} {noun}{plural}")
        };
        let renamed: usize = self.members.iter().map(|member| member.tmux_renamed).sum();
        if renamed > 0 {
            println!("✓ Renamed {}", count("tmux target", renamed));
        }
        let migrated: usize = self
            .members
            .iter()
            .map(|member| member.agents_migrated)
            .sum();
        if migrated > 0 {
            println!("✓ Updated {}", count("agent state file", migrated));
        }
        if self.resumed && !done && self.failures().is_empty() {
            println!("Nothing left to do");
        }
        if self.members.iter().any(|member| {
            member.steps.worktree == Step::Done
                && !member.plan.is_moved()
                && member.plan.has_open_target()
        }) {
            println!(
                "\nPrograms running in these worktrees keep the old path: restart agents and \
                 servers."
            );
        }
    }

    fn stack_info(&self) -> StackInfo<'_> {
        StackInfo {
            id: &self.record.id,
            project: &self.record.project,
            feature: &self.record.feature,
        }
    }
}

/// Members of one repository that would get the same handle or branch.
fn clashes(members: &[Member]) -> Vec<String> {
    let mut problems = Vec::new();
    for (index, member) in members.iter().enumerate() {
        let same_repository = |other: &&Member| {
            same_path(
                &other.context.git_common_dir,
                &member.context.git_common_dir,
            )
        };
        for other in members[..index].iter().filter(same_repository) {
            let (new, taken) = (&member.plan.new, &other.plan.new);
            if new.handle == taken.handle {
                problems.push(format!(
                    "{}: '{}' is what '{}' would be called too",
                    member.name, new.handle, other.name
                ));
            } else if new.branch.is_some()
                && new.branch == taken.branch
                && member.plan.old.branch != member.plan.new.branch
            {
                problems.push(format!(
                    "{}: branch '{}' is what the branch of '{}' would be called too",
                    member.name,
                    new.branch.as_deref().unwrap_or_default(),
                    other.name
                ));
            }
        }
    }
    problems
}

/// The plan or the report of a stack: that of the named member, as the
/// rename of one worktree prints it, then the stack and all its members.
#[derive(Serialize)]
struct Output<'a, Named: Serialize, Body: Serialize> {
    #[serde(flatten)]
    named: Named,
    stack: StackInfo<'a>,
    members: Vec<OutputMember<'a, Body>>,
}

#[derive(Serialize)]
struct StackInfo<'a> {
    id: &'a str,
    project: &'a str,
    feature: &'a str,
}

#[derive(Serialize)]
struct OutputMember<'a, Body: Serialize> {
    name: &'a str,
    main: bool,
    #[serde(flatten)]
    body: &'a Body,
}

impl StackRecord {
    /// What the branch and the handle of `member` add to those of the main
    /// worktree. A record that does not say derives it from the names, which
    /// holds as long as the main worktree's are up to date.
    fn suffix<'a>(&self, member: &'a StackMemberRecord) -> &'a str {
        if member.is_main() {
            return "";
        }
        if let Some(suffix) = &member.suffix {
            return suffix;
        }
        let Some(main) = self.members.iter().find(|member| member.is_main()) else {
            return "";
        };
        member
            .branch
            .strip_prefix(&main.branch)
            .or_else(|| member.handle.strip_prefix(&main.handle))
            .unwrap_or_default()
    }

    fn index_of(&self, member: &StackMemberRecord) -> Result<usize> {
        self.members
            .iter()
            .position(|other| other.name == member.name)
            .context("The member is not in the record")
    }
}
