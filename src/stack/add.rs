//! Creating a stack: the members' worktrees go along with the main one.
//!
//! The members are created first, without windows. The main worktree is then
//! created as usual, so its hooks can read what the members' hooks set up and
//! nothing that runs in a window has started yet. The members' windows come
//! last, in the background.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

use super::StackConfig;
use super::config::StackMember;
use super::record::{StackMemberRecord, StackRecord};
use super::scope::handle_of;
use crate::command::args::StackArgs;
use crate::config::{Config, ConfigLocation, MuxMode};
use crate::git;
use crate::prompt::Prompt;
use crate::workflow::cleanup::{CleanupOptions, cleanup_headless};
use crate::workflow::prompt_loader::parse_prompt_with_frontmatter;
use crate::workflow::{self, SetupOptions, WorkflowContext};

/// What `workmux add` decided about the main worktree.
pub struct AddRequest<'a> {
    pub main: &'a WorkflowContext,
    pub location: Option<&'a ConfigLocation>,
    /// `--config`: relative member paths start at the directory of that file.
    pub config_override: bool,
    pub branch: &'a str,
    pub handle: &'a str,
    pub explicit_name: Option<&'a str>,
    pub cli_base: Option<&'a str>,
    /// What the main worktree's branch starts from, when it is not the branch
    /// checked out where the command runs.
    pub main_base: Option<&'a str>,
    /// The main worktree's branch is an ordinary local one.
    pub is_new_branch: bool,
    pub layout: Option<&'a str>,
    pub agent: Option<&'a str>,
    pub sandbox: bool,
    pub prompt_file_only: bool,
    pub options: &'a SetupOptions,
    pub args: &'a StackArgs,
}

struct PlannedMember {
    name: String,
    env_key: String,
    context: WorkflowContext,
    branch: String,
    branch_exists: bool,
    handle: String,
    /// What the member adds to the main worktree's branch and handle.
    suffix: String,
    base: Option<String>,
    prompt: Option<Prompt>,
}

/// A checked stack, nothing of which exists yet.
pub struct PlannedStack {
    project: String,
    members: Vec<PlannedMember>,
}

/// The members' worktrees, waiting for the main one.
pub struct ProvisionedStack {
    project: String,
    quiet: bool,
    members: Vec<(PlannedMember, StackMemberRecord)>,
}

/// A recorded stack whose members' windows are to be opened.
pub struct ReadyStack {
    record: StackRecord,
    prompts: Vec<(String, Prompt)>,
}

impl From<StackRecord> for ReadyStack {
    fn from(record: StackRecord) -> Self {
        Self {
            record,
            prompts: Vec::new(),
        }
    }
}

/// How the windows of members are opened.
pub struct OpenRequest<'a> {
    pub layout: Option<&'a str>,
    pub agent: Option<&'a str>,
    pub sandbox: bool,
    pub prompt_file_only: bool,
    pub options: &'a SetupOptions,
    pub mode_override: Option<MuxMode>,
}

/// The stack `workmux add` should create along with the main worktree.
pub fn plan(request: &AddRequest) -> Result<Option<PlannedStack>> {
    match &request.main.config.stack {
        Some(config) if is_active(config, request.args) => {
            PlannedStack::new(config, request).map(Some)
        }
        _ => Ok(None),
    }
}

/// Refuse options that a stack cannot honour, and prompts without a stack.
pub fn check_options(
    config: &Config,
    args: &StackArgs,
    unsupported: &[(bool, &str)],
) -> Result<()> {
    let active = config
        .stack
        .as_ref()
        .is_some_and(|stack| is_active(stack, args));
    if active {
        if let Some((_, option)) = unsupported.iter().find(|(set, _)| *set) {
            bail!(
                "{option} is not supported in a project with a stack; pass --only to create \
                 this project's worktree alone"
            );
        }
    } else if !args.member_prompt.is_empty() || !args.member_prompt_file.is_empty() {
        bail!("--member-prompt needs a project with a 'stack' section, and no --only");
    }
    Ok(())
}

/// A sandboxed agent asks the host for one worktree, not for worktrees of
/// other repositories.
fn is_active(stack: &StackConfig, args: &StackArgs) -> bool {
    !args.only
        && !stack.is_empty()
        && std::env::var_os(crate::frozen_config::FROZEN_CONFIG_ENV).is_none()
}

impl PlannedStack {
    /// Check everything that can be checked before anything is created, and
    /// report all the problems at once.
    pub fn new(config: &StackConfig, request: &AddRequest) -> Result<Self> {
        let mut errors = Vec::new();
        let mut prompts = member_prompts(config, request.args, &mut errors);

        let base_dir = member_base_dir(request);
        let mut members: Vec<PlannedMember> = Vec::new();
        for member in config.members() {
            match plan_member(member, &base_dir, request) {
                Ok(mut planned) => {
                    planned.prompt = prompts
                        .iter()
                        .position(|(name, _)| *name == member.name)
                        .map(|index| prompts.swap_remove(index).1);
                    if let Err(error) = check_prompt(&planned, request) {
                        errors.push(format!("{}: {error:#}", member.name));
                    }
                    members.push(planned);
                }
                Err(error) => errors.push(format!("{}: {error:#}", member.name)),
            }
        }
        errors.extend(branch_conflicts(&members, request));
        let project = project_name(request);
        if let Some(member) = config.members().iter().find(|m| m.name == project) {
            errors.push(format!(
                "{}: a stack member cannot have the name of the project itself",
                member.name
            ));
        }

        if !errors.is_empty() {
            bail!(
                "Cannot create the stack, nothing was created:\n  {}\n\
                 Use --only to create this worktree without its stack.",
                errors.join("\n  ")
            );
        }
        Ok(Self { project, members })
    }

    /// Say what would be created.
    pub fn print_dry_run(&self, main_handle: &str) -> Result<()> {
        for member in &self.members {
            println!();
            println!("Member:   {}", member.name);
            println!(
                "Worktree: {}",
                member
                    .context
                    .worktree_base_dir()?
                    .join(&member.handle)
                    .display()
            );
            println!("Branch:   {}", member.branch);
            println!("Base:     {}", member.base_label()?);
            println!(
                "Target:   {}{}",
                member.context.prefix,
                target_name(main_handle, &member.name)
            );
        }
        Ok(())
    }

    /// Create the members' worktrees, without windows. A failure takes back
    /// the ones already created.
    pub fn provision(self, options: &SetupOptions) -> Result<ProvisionedStack> {
        let mut stack = ProvisionedStack {
            project: self.project,
            quiet: options.quiet,
            members: Vec::new(),
        };
        for member in self.members {
            if !options.quiet {
                println!(
                    "Creating stack member '{}' ({}): {}",
                    member.name,
                    repo_name(&member.context),
                    member.branch
                );
            }
            match provision_member(&member, options) {
                Ok(record) => stack.members.push((member, record)),
                Err(error) => {
                    let error =
                        error.context(format!("Failed to create stack member '{}'", member.name));
                    return Err(stack.roll_back(error));
                }
            }
        }
        Ok(stack)
    }
}

impl PlannedMember {
    fn base_label(&self) -> Result<String> {
        if self.branch_exists {
            return Ok("existing branch".to_string());
        }
        match &self.base {
            Some(base) => Ok(base.clone()),
            None => git::get_current_branch_in(&self.context.execution_dir)
                .map(|branch| branch.trim().to_string()),
        }
    }
}

impl ProvisionedStack {
    /// Where the members are, for the main worktree's hooks.
    pub fn hook_env(&self) -> Vec<(String, String)> {
        self.members
            .iter()
            .map(|(member, record)| {
                (
                    member.env_key.clone(),
                    record.dir.to_string_lossy().into_owned(),
                )
            })
            .collect()
    }

    /// Record the stack after the main worktree was created, or failed to be.
    /// `created` is the outcome of that.
    pub fn finish<T>(
        self,
        created: Result<T>,
        main: &WorkflowContext,
        branch: &str,
    ) -> Result<(T, ReadyStack)> {
        // A failed hook or window leaves the main worktree in place.
        let worktree = match git::get_worktree_path_in(branch, Some(&main.execution_dir)) {
            Ok(worktree) => worktree,
            Err(missing) if missing.is::<git::WorktreeNotFound>() => {
                let error = created.err().unwrap_or(missing);
                return Err(self.roll_back(error));
            }
            Err(error) => return Err(created.err().unwrap_or(error)),
        };
        let handle = handle_of(&worktree)?;
        let mut records = vec![StackMemberRecord {
            name: self.project.clone(),
            main: true,
            handle: handle.clone(),
            branch: branch.to_string(),
            dir: project_dir(&worktree, &main.config_rel_dir),
            worktree,
            suffix: None,
        }];
        records.extend(self.members.iter().map(|(_, record)| record.clone()));
        let record = StackRecord::new(self.project, branch.to_string(), &handle, records)?;
        record.save().context("Failed to record the stack")?;

        let value = created.with_context(|| {
            format!(
                "The stack's worktrees are kept, without windows for {}",
                member_list(&record)
            )
        })?;
        let prompts = self
            .members
            .into_iter()
            .filter_map(|(member, _)| Some((member.name, member.prompt?)))
            .collect();
        Ok((value, ReadyStack { record, prompts }))
    }

    /// Remove the members created so far and add to `error` what could not be
    /// removed. They are seconds old and nothing but hooks ran in them.
    fn roll_back(self, error: anyhow::Error) -> anyhow::Error {
        let mut error = error;
        for (member, record) in self.members.into_iter().rev() {
            let result = cleanup_headless(
                &member.context,
                &record.branch,
                &record.handle,
                &record.worktree,
                CleanupOptions {
                    force: true,
                    keep_branch: member.branch_exists,
                    no_hooks: true,
                    show_hook_output: false,
                },
            );
            match result {
                Ok(_) if self.quiet => {}
                Ok(_) => println!("Removed stack member '{}'", member.name),
                Err(cleanup) => {
                    error = error.context(format!(
                        "Could not remove stack member '{}' at '{}': {cleanup:#}",
                        member.name,
                        record.worktree.display()
                    ));
                }
            }
        }
        error
    }
}

impl ReadyStack {
    /// Open the members' windows in the background, all but the main
    /// worktree's. One that fails does not keep the others closed.
    pub fn open(mut self, request: &OpenRequest) -> Result<()> {
        let mut errors = Vec::new();
        for member in self.record.live_members() {
            if member.is_main() {
                continue;
            }
            let prompt = self
                .prompts
                .iter()
                .position(|(name, _)| *name == member.name)
                .map(|index| self.prompts.swap_remove(index).1);
            match open_member(&self.record, member, request, prompt) {
                Ok(_) if request.options.quiet => {}
                Ok(kept) => println!(
                    "✓ {} window for stack member '{}'\n  Worktree: {}",
                    if kept { "Kept existing" } else { "Opened" },
                    member.name,
                    member.worktree.display()
                ),
                Err(error) => errors.push(format!("{}: {error:#}", member.name)),
            }
        }
        if !errors.is_empty() {
            bail!("Failed to open stack members:\n  {}", errors.join("\n  "));
        }
        Ok(())
    }
}

/// Open one member's window. Returns whether it was open already.
fn open_member(
    record: &StackRecord,
    member: &StackMemberRecord,
    request: &OpenRequest,
    prompt: Option<Prompt>,
) -> Result<bool> {
    let (mut config, location) = Config::load_with_location_from(&member.dir, request.agent)?;
    if request.sandbox {
        config.sandbox.enabled = Some(true);
    }
    if let Some(layout) = request.layout {
        if has_layout(&config, layout) {
            crate::command::add::resolve_layout(&mut config, layout)?;
        } else {
            println!(
                "Stack member '{}' has no layout '{layout}', its default panes open",
                member.name
            );
        }
    }
    let context = super::scope::repository_context(&member.worktree, config, location)?;

    let mut options = SetupOptions::new(false, false, request.options.run_pane_commands);
    options.focus_window = false;
    options.mode = request.options.mode;
    if options.mode == MuxMode::Window {
        options.window_session_name = request.options.window_session_name.clone();
    }
    let result = super::open::open_member(
        record,
        member,
        &context,
        options,
        false,
        request.mode_override,
        prompt.as_ref(),
        request.prompt_file_only,
        request.agent,
    )?;
    Ok(result.did_switch)
}

fn plan_member(
    member: &StackMember,
    base_dir: &Path,
    request: &AddRequest,
) -> Result<PlannedMember> {
    let path = member.resolve_path(base_dir);
    if !path.is_dir() {
        bail!("no such directory '{}'", path.display());
    }
    let (mut config, location) = Config::load_with_location_from(&path, request.agent)?;
    if request.sandbox {
        config.sandbox.enabled = Some(true);
    }
    let branch = format!("{}{}", request.branch, member.suffix());
    let explicit_name = request
        .explicit_name
        .map(|name| format!("{name}{}", member.suffix()));
    let handle = crate::naming::derive_handle(&branch, explicit_name.as_deref(), &config)?;
    let context = WorkflowContext::new_in(&path, config, request.main.mux.clone(), location)
        .with_context(|| format!("'{}'", path.display()))?;

    if !git::is_valid_branch_name(&branch)? {
        bail!("invalid branch name '{branch}'");
    }
    if let Ok(existing) = git::get_worktree_path_in(&branch, Some(&context.execution_dir)) {
        bail!(
            "a worktree for branch '{branch}' already exists at '{}'",
            existing.display()
        );
    }
    let worktree = context.worktree_base_dir()?.join(&handle);
    if git::find_worktree_in(&handle, Some(&context.execution_dir)).is_ok() {
        bail!("a worktree named '{handle}' already exists");
    }
    if worktree.join(".git").exists() {
        bail!("'{}' already exists", worktree.display());
    }
    Ok(PlannedMember {
        name: member.name.clone(),
        env_key: member.env_key(),
        base: member_base(&context, request)?,
        branch_exists: git::branch_exists_in(
            &format!("refs/heads/{branch}"),
            Some(&context.execution_dir),
        )?,
        context,
        branch,
        handle,
        suffix: member.suffix().to_string(),
        prompt: None,
    })
}

/// What the member's branch starts from; `None` is the branch checked out in
/// its main worktree.
fn member_base(context: &WorkflowContext, request: &AddRequest) -> Result<Option<String>> {
    let exists = |base: &str| {
        git::branch_exists_in(&format!("{base}^{{commit}}"), Some(&context.execution_dir))
    };
    if let Some(base) = request.cli_base
        && exists(base)?
    {
        return Ok(Some(base.to_string()));
    }
    if let Some(base) =
        workflow::resolve_configured_base_branch(&context.config, &context.execution_dir)?
    {
        return Ok(Some(base));
    }
    let main_base = match request.main_base {
        Some(base) => Some(base.to_string()),
        None if request.is_new_branch => {
            git::get_current_branch_in(&request.main.execution_dir).ok()
        }
        None => None,
    };
    match main_base.filter(|base| !base.trim().is_empty()) {
        Some(base) if exists(base.trim())? => Ok(Some(base.trim().to_string())),
        _ => Ok(None),
    }
}

/// Two worktrees of one repository need different branches and directories.
fn branch_conflicts(members: &[PlannedMember], request: &AddRequest) -> Vec<String> {
    let project = project_name(request);
    let mut taken = vec![(
        project.as_str(),
        &request.main.git_common_dir,
        request.branch,
        request.handle,
    )];
    let mut errors = Vec::new();
    for member in members {
        let conflict = taken.iter().find(|(_, repo, branch, handle)| {
            **repo == member.context.git_common_dir
                && (*branch == member.branch || *handle == member.handle)
        });
        if let Some((other, ..)) = conflict {
            errors.push(format!(
                "{}: shares the repository '{}' with '{other}', so it needs a 'suffix' of its own",
                member.name,
                repo_name(&member.context)
            ));
        }
        taken.push((
            &member.name,
            &member.context.git_common_dir,
            &member.branch,
            &member.handle,
        ));
    }
    errors
}

fn provision_member(member: &PlannedMember, options: &SetupOptions) -> Result<StackMemberRecord> {
    let quiet = options.quiet;
    let mut options = SetupOptions::new(options.run_hooks, options.run_file_ops, false);
    options.quiet = quiet;
    if !quiet {
        crate::command::announce_hooks(
            &member.context.config,
            Some(&options),
            crate::command::HookPhase::PostCreate,
        );
    }
    let result = workflow::create_headless(
        &member.context,
        workflow::CreateArgs {
            branch_name: &member.branch,
            handle: &member.handle,
            base_branch: member.base.as_deref(),
            remote_branch: None,
            checkout_ref: None,
            prompt: None,
            options,
            mode_override: None,
            agent: None,
            is_explicit_name: true,
            prompt_file_only: false,
            fork_source: None,
            rescue: None,
        },
        false,
    )?;
    Ok(StackMemberRecord {
        name: member.name.clone(),
        main: false,
        handle: result.resolved_handle,
        branch: result.branch_name,
        worktree: result.worktree_path,
        dir: result.working_directory,
        suffix: Some(member.suffix.clone()),
    })
}

fn member_prompts(
    config: &StackConfig,
    args: &StackArgs,
    errors: &mut Vec<String>,
) -> Vec<(String, Prompt)> {
    let sources = args
        .member_prompt
        .iter()
        .map(|(name, text)| (name, Prompt::Inline(text.clone())))
        .chain(
            args.member_prompt_file
                .iter()
                .map(|(name, path)| (name, Prompt::FromFile(PathBuf::from(path)))),
        );
    let mut prompts: Vec<(String, Prompt)> = Vec::new();
    for (name, prompt) in sources {
        if !config.members().iter().any(|member| member.name == *name) {
            let names: Vec<&str> = config.members().iter().map(|m| m.name.as_str()).collect();
            errors.push(format!(
                "no stack member '{name}' to prompt (members: {})",
                names.join(", ")
            ));
            continue;
        }
        if prompts.iter().any(|(existing, _)| existing == name) {
            errors.push(format!("{name}: more than one prompt"));
            continue;
        }
        let from_file = matches!(prompt, Prompt::FromFile(_));
        match parse_prompt_with_frontmatter(&prompt, from_file) {
            Ok(doc) => prompts.push((name.clone(), Prompt::Inline(doc.body))),
            Err(error) => errors.push(format!("{name}: {error:#}")),
        }
    }
    prompts
}

/// A prompt that no pane would read fails before anything is created.
fn check_prompt(member: &PlannedMember, request: &AddRequest) -> Result<()> {
    let config = &member.context.config;
    if member.prompt.is_none()
        || request.prompt_file_only
        || config.prompt_file_only.unwrap_or(false)
    {
        return Ok(());
    }
    let panes = request
        .layout
        .filter(|layout| has_layout(config, layout))
        .and_then(|layout| Some(config.layouts.as_ref()?.get(layout)?.panes.clone()))
        .or_else(|| config.panes.clone())
        .unwrap_or_default();
    workflow::validate_prompt_consumption(&panes, request.agent, config, request.options)
}

fn has_layout(config: &Config, name: &str) -> bool {
    config
        .layouts
        .as_ref()
        .is_some_and(|layouts| layouts.contains_key(name))
}

/// Relative member paths mean the same in every worktree: they start in the
/// main worktree, even when the config was read from a linked one.
fn member_base_dir(request: &AddRequest) -> PathBuf {
    match request.location {
        Some(location) if request.config_override => location.config_dir.clone(),
        Some(location) => request.main.main_worktree_root.join(&location.rel_dir),
        None => request.main.main_worktree_root.clone(),
    }
}

fn project_name(request: &AddRequest) -> String {
    request
        .main
        .config_rel_dir
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| repo_name(request.main))
}

fn repo_name(context: &WorkflowContext) -> String {
    context
        .main_worktree_root
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
}

fn project_dir(worktree: &Path, rel_dir: &Path) -> PathBuf {
    if rel_dir.as_os_str().is_empty() {
        return worktree.to_path_buf();
    }
    let dir = worktree.join(rel_dir);
    if dir.exists() {
        dir
    } else {
        worktree.to_path_buf()
    }
}

pub(super) fn target_name(main_handle: &str, member: &str) -> String {
    slug::slugify(format!("{main_handle}-{member}"))
}

fn member_list(record: &StackRecord) -> String {
    record
        .members
        .iter()
        .filter(|member| !member.is_main())
        .map(|member| format!("'{}'", member.name))
        .collect::<Vec<_>>()
        .join(", ")
}
