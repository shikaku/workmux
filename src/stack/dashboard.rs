//! What the dashboard does with the stack of a worktree. Nothing here prints:
//! the dashboard draws on the terminal.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};

use super::add::{AddRequest, OpenRequest, plan};
use super::open::Request;
use super::record::{META_KEY, StackRecord};
use super::rm::{self, Target};
use super::scope::find_by_path_quiet;
use crate::command::args::StackArgs;
use crate::config::ConfigLocation;
use crate::git;
use crate::util::canon_or_self;
use crate::workflow::types::CreateResult;
use crate::workflow::{self, CreateArgs, WorkflowContext};

/// The stacks of the worktrees of the repository at `root`, as the names of
/// their members, by path.
pub fn labels(root: &Path) -> HashMap<PathBuf, String> {
    let mut labels = HashMap::new();
    for record in records(root) {
        let label = record.label();
        for member in record.live_members() {
            labels.insert(canon_or_self(&member.worktree), label.clone());
        }
    }
    labels
}

fn records(root: &Path) -> Vec<StackRecord> {
    let ids: HashSet<String> = git::get_all_worktree_meta_key_in(Some(root), META_KEY)
        .into_values()
        .collect();
    ids.iter()
        .filter_map(|id| StackRecord::load(id).ok()?)
        .collect()
}

/// An error for the status line.
fn one_line(error: anyhow::Error) -> anyhow::Error {
    let text = format!("{error:#}");
    let lines: Vec<&str> = text.lines().map(str::trim).collect();
    anyhow!(lines.join(" "))
}

/// Open the whole stack of `worktree`. Returns whether it is in one.
pub fn open(worktree: &Path) -> Result<bool> {
    let Some((record, named)) = find_by_path_quiet(worktree)? else {
        return Ok(false);
    };
    super::open::run(
        &record,
        &named,
        &Request {
            only: false,
            background: false,
            run_hooks: false,
            force_files: false,
            continue_session: false,
            mode_override: None,
            parent_session: None,
            new_window: false,
            target_name: None,
            prompt: None,
            prompt_file_only: false,
            config_override: None,
            quiet: true,
        },
    )
    .map_err(one_line)?;
    Ok(true)
}

/// Close the windows of the whole stack of `worktree`. Returns whether it is
/// in one.
pub fn close(worktree: &Path) -> Result<bool> {
    let Some((record, _)) = find_by_path_quiet(worktree)? else {
        return Ok(false);
    };
    super::close::run(&record, true).map_err(one_line)?;
    Ok(true)
}

/// Create the worktree `args` describes, and the rest of its stack if the
/// project has one. `cli_base` is a base that was chosen, not just shown.
pub fn create(
    context: &WorkflowContext,
    location: Option<&ConfigLocation>,
    cli_base: Option<&str>,
    args: CreateArgs,
) -> Result<CreateResult> {
    create_stack(context, location, cli_base, args).map_err(one_line)
}

fn create_stack(
    context: &WorkflowContext,
    location: Option<&ConfigLocation>,
    cli_base: Option<&str>,
    mut args: CreateArgs,
) -> Result<CreateResult> {
    if git::worktree_exists_in(args.branch_name, Some(&context.execution_dir))? {
        return workflow::create(context, args);
    }
    let stack_args = StackArgs::default();
    let planned = plan(&AddRequest {
        main: context,
        location,
        config_override: false,
        branch: args.branch_name,
        handle: args.handle,
        explicit_name: None,
        cli_base,
        main_base: args.base_branch,
        is_new_branch: args.remote_branch.is_none(),
        layout: None,
        agent: None,
        sandbox: false,
        prompt_file_only: false,
        options: &args.options,
        args: &stack_args,
    })?;
    let Some(planned) = planned else {
        return workflow::create(context, args);
    };

    args.options.quiet = true;
    let mut options = args.options.clone();
    let provisioned = planned.provision(&options)?;
    args.options.hook_env = provisioned.hook_env();
    let branch = args.branch_name;
    let created = workflow::create(context, args);
    let (result, ready) = provisioned.finish(created, context, branch)?;
    options.focus_window = false;
    ready.open(&OpenRequest {
        layout: None,
        agent: None,
        sandbox: false,
        prompt_file_only: false,
        options: &options,
        mode_override: None,
    })?;
    Ok(result)
}

/// A stack that may be removed, and what that would lose.
pub struct Removal {
    pub feature: String,
    pub members: Vec<RemovalMember>,
}

pub struct RemovalMember {
    pub name: String,
    pub path: PathBuf,
    pub uncommitted: bool,
    pub unmerged: bool,
}

impl Removal {
    pub fn of(worktree: &Path) -> Result<Option<Self>> {
        let Some((record, _)) = find_by_path_quiet(worktree)? else {
            return Ok(None);
        };
        let members = record
            .live_members()
            .map(|member| {
                let target = Target::of_member(member)?;
                Ok(RemovalMember {
                    name: record.member_label(&member.name),
                    path: canon_or_self(&member.worktree),
                    // What cannot be told may be there.
                    uncommitted: git::has_uncommitted_changes(&member.worktree).unwrap_or(true),
                    unmerged: target
                        .unmerged()
                        .map_or(true, |unmerged| unmerged.is_some()),
                })
            })
            .collect::<Result<Vec<_>>>()?;
        Ok(Some(Self {
            feature: record.feature.clone(),
            members,
        }))
    }
}

/// Held while a stack is removed: its members change the process's directory,
/// which one removal saves and restores for the next.
static REMOVING: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Remove the whole stack of `worktree`. Without `force`, uncommitted changes
/// in any of its worktrees keep all of them.
pub fn remove(worktree: &Path, keep_branch: bool, force: bool) -> Result<rm::Summary> {
    let (record, _) =
        find_by_path_quiet(worktree)?.context("The worktree is not part of a stack any more")?;
    if !force {
        for member in record.live_members() {
            if git::has_uncommitted_changes(&member.worktree)? {
                bail!(
                    "{} has uncommitted changes now, nothing was removed",
                    record.member_label(&member.name)
                );
            }
        }
    }
    let targets = Target::of_stack(&record)?;
    let canonical: HashMap<PathBuf, PathBuf> = record
        .live_members()
        .map(|member| (member.worktree.clone(), canon_or_self(&member.worktree)))
        .collect();
    let _removing = REMOVING
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    // Removing a worktree moves into the main worktree of its repository.
    // Come back to where the dashboard was, or, from a worktree of the stack,
    // which may go only later, stay in its repository's main worktree, as a
    // worktree outside stacks does.
    let back = std::env::current_dir().ok().map(|cwd| {
        let canonical = canon_or_self(&cwd);
        targets
            .iter()
            .find(|target| canonical.starts_with(canon_or_self(target.worktree())))
            .map_or(cwd, |target| target.main_worktree_root().to_path_buf())
    });
    let mut summary = rm::remove(targets, keep_branch, true);
    if let Some(back) = back {
        let _ = std::env::set_current_dir(back);
    }
    for path in &mut summary.paths {
        if let Some(canonical) = canonical.get(path) {
            *path = canonical.clone();
        }
    }
    Ok(summary)
}

/// How far a stack is from being finished.
pub struct Progress {
    pub feature: String,
    /// All its worktrees.
    pub paths: Vec<PathBuf>,
    pub label: String,
    /// Some member's branch is done with.
    pub any_done: bool,
    /// What keeps the stack: nothing when every member may go.
    pub kept_by: Vec<String>,
}

/// Whether the pull request of a branch is merged or closed, by the key of its
/// repository.
pub type IsPrDone<'a> = dyn Fn(&Path, &str) -> bool + Sync + 'a;

/// The state of the stacks with worktrees in the repository at `root`. Those
/// of other repositories count too.
pub fn progress(root: &Path, is_pr_done: &IsPrDone) -> Vec<Progress> {
    let mut records = records(root);
    records.sort_by(|a, b| (&a.feature, &a.id).cmp(&(&b.feature, &b.id)));
    // `git status` takes a while in a large repository.
    std::thread::scope(|scope| {
        let checks: Vec<_> = records
            .iter()
            .map(|record| scope.spawn(move || Progress::of(record, is_pr_done)))
            .collect();
        checks
            .into_iter()
            .filter_map(|check| check.join().ok())
            .collect()
    })
}

impl Progress {
    fn of(record: &StackRecord, is_pr_done: &IsPrDone) -> Self {
        let mut any_done = false;
        let mut kept_by = Vec::new();
        for member in record.live_members() {
            let kept = Target::of_member(member).and_then(|target| {
                let unfinished = target.unfinished(is_pr_done)?;
                any_done |= unfinished.is_none();
                Ok(if git::has_uncommitted_changes(&member.worktree)? {
                    Some("uncommitted changes")
                } else {
                    unfinished
                }
                .map(str::to_string))
            });
            let reason = kept.unwrap_or_else(|error| Some(format!("{error:#}")));
            kept_by.extend(
                reason.map(|reason| format!("{}: {reason}", record.member_label(&member.name))),
            );
        }
        Self {
            feature: record.feature.clone(),
            paths: record
                .live_members()
                .map(|member| canon_or_self(&member.worktree))
                .collect(),
            label: record.label(),
            any_done,
            kept_by,
        }
    }
}

impl Target {
    /// Why the branch is not done with, if it is not.
    fn unfinished(&self, is_pr_done: &IsPrDone) -> Result<Option<&'static str>> {
        let Some(branch) = self.branch()? else {
            return Ok(Some("no branch"));
        };
        if is_pr_done(&git::get_repository_key_in(Some(self.worktree()))?, &branch) {
            return Ok(None);
        }
        Ok(match self.upstream()? {
            git::Upstream::Gone => None,
            git::Upstream::Present => Some("upstream exists"),
            git::Upstream::Unset => self.unmerged()?.map(|_| "unmerged commits"),
        })
    }
}

impl StackRecord {
    /// The names of the members, the main one by its project.
    fn label(&self) -> String {
        self.live_members()
            .map(|member| self.member_label(&member.name))
            .collect::<Vec<_>>()
            .join(", ")
    }

    pub(super) fn member_label(&self, name: &str) -> String {
        if name == super::MAIN_MEMBER {
            self.project.clone()
        } else {
            name.to_string()
        }
    }
}
