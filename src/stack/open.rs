//! Opening a stack that exists.

use std::path::Path;

use anyhow::{Context, Result, bail};

use super::config::env_key;
use super::record::{StackMemberRecord, StackRecord};
use crate::config::MuxMode;
use crate::multiplexer::conversation::resolve_forker;
use crate::multiplexer::handle::mode_label;
use crate::multiplexer::types::ResumeMode;
use crate::prompt::Prompt;
use crate::workflow::types::CreateResult;
use crate::workflow::{self, SetupOptions, WorkflowContext};
use crate::{cmd, command};

/// What `workmux open` was asked to do with a worktree of a stack.
pub struct Request<'a> {
    /// Leave the rest of the stack alone.
    pub only: bool,
    pub background: bool,
    pub run_hooks: bool,
    pub force_files: bool,
    pub continue_session: bool,
    pub mode_override: Option<MuxMode>,
    pub parent_session: Option<&'a str>,
    /// The following go to the worktree that was named.
    pub new_window: bool,
    pub target_name: Option<&'a str>,
    pub prompt: Option<&'a Prompt>,
    pub prompt_file_only: bool,
    pub config_override: Option<&'a Path>,
}

/// Open the windows of a stack, the one of `named` first and with the focus.
pub fn run(record: &StackRecord, named: &StackMemberRecord, request: &Request) -> Result<()> {
    let mut members = vec![(named.clone(), named.context(None, request.config_override)?)];
    if !request.only {
        for member in record.live_members().filter(|member| *member != named) {
            members.push((member.clone(), member.context(None, None)?));
        }
    }
    if request.run_hooks || request.force_files {
        provision(record, &members, request)?;
    }

    let mut errors = Vec::new();
    for (index, (member, context)) in members.iter().enumerate() {
        if let Err(error) = open_window(record, member, context, index == 0, request) {
            errors.push(format!("{}: {error:#}", member.name));
        }
    }
    if !errors.is_empty() {
        bail!("Failed to open stack members:\n  {}", errors.join("\n  "));
    }
    Ok(())
}

/// Run the hooks of the members whose windows are about to open, the main
/// worktree's last: they read what the others' set up.
fn provision(
    record: &StackRecord,
    members: &[(StackMemberRecord, WorkflowContext)],
    request: &Request,
) -> Result<()> {
    let mut closed = Vec::new();
    for (index, (member, context)) in members.iter().enumerate() {
        if (index == 0 && request.new_window) || !member.is_open(context)? {
            closed.push((member, context));
        }
    }
    closed.sort_by_key(|(member, _)| member.is_main());
    for (member, context) in closed {
        let mut options = SetupOptions::new(request.run_hooks, request.force_files, false);
        options.working_dir = Some(member.dir.clone()).filter(|dir| dir.is_dir());
        options.config_root = Some(context.config_source_dir.clone());
        if member.is_main() {
            options.hook_env = record
                .live_members()
                .filter(|member| !member.is_main())
                .map(|member| {
                    (
                        env_key(&member.name),
                        member.dir.to_string_lossy().into_owned(),
                    )
                })
                .collect();
        }
        command::announce_hooks(
            &context.config,
            Some(&options),
            command::HookPhase::PostCreate,
        );
        workflow::provision_environment(
            &member.branch,
            &member.handle,
            &member.worktree,
            &context.main_worktree_root,
            &context.config,
            &options,
            cmd::ShellOutput::Inherit,
        )
        .with_context(|| format!("Nothing was opened: setup of '{}' failed", member.name))?;
    }
    Ok(())
}

fn open_window(
    record: &StackRecord,
    member: &StackMemberRecord,
    context: &WorkflowContext,
    is_named: bool,
    request: &Request,
) -> Result<()> {
    let mut options = SetupOptions::new(false, false, true);
    options.mode = context.config.mode();
    options.focus_window = is_named && !request.background;
    options.window_session_name = request.parent_session.map(str::to_string);
    if request.continue_session
        && (is_named || member.is_open(context)? || has_conversation(member, context))
    {
        options.resume_mode = ResumeMode::Continue;
    }
    if is_named && let Some(target) = request.target_name {
        options.target_window_name = Some(target.to_string());
        options.target_session_name = Some(target.to_string());
    }
    let prompt = request.prompt.filter(|_| is_named);
    let result = open_member(
        record,
        member,
        context,
        options,
        is_named && request.new_window,
        request.mode_override,
        prompt,
        request.prompt_file_only,
        None,
    )?;
    let kind = mode_label(result.mode);
    let outcome = match (result.did_switch, is_named && !request.background) {
        (true, true) => "Switched to existing",
        (true, false) => "Kept existing",
        (false, _) => "Opened",
    };
    println!(
        "✓ {outcome} tmux {kind} for stack member '{}'\n  Worktree: {}",
        member.name,
        member.worktree.display()
    );
    Ok(())
}

/// Open the window of one member. `options` may name it; by default it keeps
/// its name.
#[allow(clippy::too_many_arguments)]
pub(super) fn open_member(
    record: &StackRecord,
    member: &StackMemberRecord,
    context: &WorkflowContext,
    mut options: SetupOptions,
    new_window: bool,
    mode_override: Option<MuxMode>,
    prompt: Option<&Prompt>,
    prompt_file_only: bool,
    agent: Option<&str>,
) -> Result<CreateResult> {
    let main_handle = record
        .members
        .iter()
        .find(|member| member.is_main())
        .map_or(member.handle.as_str(), |main| main.handle.as_str());
    // A member that was never opened has no name of its own, and its handle is
    // what the main worktree's window is called.
    for (mode, name) in [
        (MuxMode::Window, &mut options.target_window_name),
        (MuxMode::Session, &mut options.target_session_name),
    ] {
        let target = member.mux_target(mode, main_handle);
        if name.is_none() && target != member.handle {
            *name = Some(target);
        }
    }
    let file_only = prompt_file_only || context.config.prompt_file_only.unwrap_or(false);
    if !file_only && let Some(prompt) = prompt {
        options.prompt_file_path = Some(workflow::write_prompt_file(
            None,
            &format!("{}-{}", member.handle, member.name),
            prompt,
        )?);
    }
    workflow::open(
        &member.handle,
        context,
        options,
        new_window,
        mode_override,
        prompt.filter(|_| file_only),
        agent,
    )
}

/// Whether the member's agent has a conversation to continue. An agent whose
/// conversations workmux cannot look up is taken to have one.
fn has_conversation(member: &StackMemberRecord, context: &WorkflowContext) -> bool {
    let Some(forker) = context.config.agent.as_deref().and_then(resolve_forker) else {
        return true;
    };
    let found = matches!(
        forker.find_latest_conversation(&member.worktree),
        Ok(Some(_)) | Err(_)
    );
    if !found {
        println!(
            "Stack member '{}' has no conversation to continue, its agent starts anew",
            member.name
        );
    }
    found
}
