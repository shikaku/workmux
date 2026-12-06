//! `workmux stack`: the worktrees of a stack and their agents.

use std::path::Path;

use anyhow::{Result, bail};
use serde::Serialize;
use tabled::builder::Builder;
use tabled::settings::{Padding, Style, object::Columns};

use super::{capture, send, wait};
use crate::git;
use crate::multiplexer::{AgentPane, create_backend, detect_backend};
use crate::stack::select;
use crate::stack::{StackMemberRecord, StackRecord};
use crate::workflow;

#[derive(clap::Args, Debug)]
pub struct StackCommandArgs {
    #[command(subcommand)]
    command: StackCommand,
}

#[derive(clap::Subcommand, Debug)]
enum StackCommand {
    /// Show the worktrees of a stack
    Info {
        /// Worktree of this repository, or a feature (project:feature when
        /// several projects have it). Defaults to the current worktree's stack
        name: Option<String>,

        /// Output as JSON
        #[arg(long)]
        json: bool,
    },

    /// List the stacks of all projects
    #[command(visible_alias = "list")]
    Ls {
        /// Output as JSON
        #[arg(long)]
        json: bool,
    },

    /// Send a prompt or instruction to the agent of a member
    ///
    /// Like `workmux send`, with the same error names and exit codes.
    Send {
        /// Member name; the worktree the stack was created from goes by its
        /// project's name
        member: String,

        /// Text to send (reads from --file or stdin if omitted)
        #[arg(conflicts_with = "file")]
        text: Option<String>,

        /// Read prompt from file
        #[arg(short, long, conflicts_with = "text")]
        file: Option<String>,

        /// Confirm the agent acted on the prompt, then wait for an --until
        /// status
        #[arg(long)]
        wait: bool,

        /// Statuses that end --wait, comma-separated [default: done,waiting]
        #[arg(
            long,
            requires = "wait",
            value_delimiter = ',',
            value_parser = ["working", "waiting", "done"]
        )]
        until: Vec<String>,

        /// Give up --wait after this many seconds (exit 124)
        #[arg(long, requires = "wait")]
        timeout: Option<u64>,

        #[command(flatten)]
        stack: StackSelector,
    },

    /// Wait for the agents of members to reach a status
    Wait {
        /// Member names
        #[arg(required = true)]
        members: Vec<String>,

        /// Target status to wait for
        #[arg(long, default_value = "done")]
        status: String,

        /// Maximum wait time in seconds
        #[arg(long)]
        timeout: Option<u64>,

        /// Return when ANY member reaches the target (default: wait for ALL)
        #[arg(long)]
        any: bool,

        #[command(flatten)]
        stack: StackSelector,
    },

    /// Capture terminal output of the agent of a member
    Capture {
        /// Member name
        member: String,

        /// Number of lines to capture
        #[arg(short = 'n', long, default_value = "200")]
        lines: u16,

        #[command(flatten)]
        stack: StackSelector,
    },
}

#[derive(clap::Args, Debug)]
struct StackSelector {
    /// Feature of the stack (project:feature when several projects have it).
    /// Defaults to the current worktree's stack
    #[arg(long = "stack", value_name = "FEATURE")]
    feature: Option<String>,
}

pub fn run(args: StackCommandArgs) -> Result<()> {
    match args.command {
        StackCommand::Info { name, json } => info(name.as_deref(), json),
        StackCommand::Ls { json } => ls(json),
        StackCommand::Send {
            member,
            text,
            file,
            wait,
            until,
            timeout,
            stack,
        } => {
            let wait = send::WaitFor::from_flags(wait, &until, timeout)?;
            let stack = select::stack(stack.feature.as_deref())?;
            let target = stack.member(&member)?;
            if StackRecord::is_here(target) {
                bail!(
                    "'{member}' is the worktree this command runs in; \
                     nothing sent. Use `workmux send` to write to its agent."
                );
            }
            let agent = agent_of(target)?;
            send::run_local(
                &member,
                agent,
                send::Content::Text {
                    text: text.as_deref(),
                    file: file.as_deref(),
                },
                wait,
            )
        }
        StackCommand::Wait {
            members,
            status,
            timeout,
            any,
            stack,
        } => {
            let status = wait::parse_status(&status)?;
            let stack = select::stack(stack.feature.as_deref())?;
            let mut targets = Vec::new();
            for name in members {
                let worktree = stack.member(&name)?.worktree.clone();
                if !targets.iter().any(|(other, _)| *other == name) {
                    targets.push((name, worktree));
                }
            }
            wait::run_targets(Vec::new(), targets, status, timeout, any)
        }
        StackCommand::Capture {
            member,
            lines,
            stack,
        } => {
            let stack = select::stack(stack.feature.as_deref())?;
            let agent = agent_of(stack.member(&member)?)?;
            capture::run_local(&agent, lines)
        }
    }
}

fn agent_of(member: &StackMemberRecord) -> Result<AgentPane> {
    let mux = create_backend(detect_backend());
    workflow::resolve_agent_at(&member.name, &member.worktree, mux.as_ref())
}

#[derive(Serialize)]
struct JsonStack {
    id: String,
    project: String,
    feature: String,
    members: Vec<JsonMember>,
}

#[derive(Serialize)]
struct JsonMember {
    name: String,
    /// Whether this is the worktree the stack was created from.
    main: bool,
    repository: String,
    handle: String,
    branch: Option<String>,
    worktree: String,
    /// Directory of the member's project inside the worktree.
    dir: String,
    /// Whether the command ran in this worktree.
    is_current: bool,
}

impl JsonStack {
    fn new(stack: &StackRecord) -> Self {
        Self {
            id: stack.id.clone(),
            project: stack.project.clone(),
            feature: stack.feature.clone(),
            members: stack.live_members().map(JsonMember::new).collect(),
        }
    }
}

impl JsonMember {
    fn new(member: &StackMemberRecord) -> Self {
        Self {
            name: member.name.clone(),
            main: member.main,
            repository: git::project_identity(&member.worktree)
                .0
                .unwrap_or_default(),
            handle: member.handle.clone(),
            branch: git::worktree_branch_in(&member.worktree, &member.worktree)
                .ok()
                .flatten(),
            worktree: member.worktree.to_string_lossy().into_owned(),
            dir: member.dir.to_string_lossy().into_owned(),
            is_current: StackRecord::is_here(member),
        }
    }
}

fn info(name: Option<&str>, json: bool) -> Result<()> {
    let stack = match name {
        Some(name) => select::stack_of_name(name)?,
        None => match select::current()? {
            Some((stack, _)) => stack,
            None => bail!("This directory is not part of a stack; see `workmux stack ls`"),
        },
    };
    let stack = JsonStack::new(&stack);
    if json {
        println!("{}", serde_json::to_string(&stack)?);
        return Ok(());
    }
    println!("{} ({})", stack.feature, stack.project);
    let rows = stack.members.into_iter().map(|member| {
        let name = if member.is_current {
            format!("{} *", member.name)
        } else {
            member.name
        };
        let branch = member.branch.unwrap_or_else(|| "(detached)".to_string());
        [name, member.repository, branch, short_path(&member.dir)]
    });
    print_table(["MEMBER", "REPO", "BRANCH", "PATH"], rows);
    Ok(())
}

fn ls(json: bool) -> Result<()> {
    let stacks: Vec<JsonStack> = select::all()?.iter().map(JsonStack::new).collect();
    if json {
        println!("{}", serde_json::to_string(&stacks)?);
        return Ok(());
    }
    if stacks.is_empty() {
        println!("No stacks found");
        return Ok(());
    }
    let rows = stacks.into_iter().map(|stack| {
        let path = stack
            .members
            .first()
            .map(|member| short_path(&member.dir))
            .unwrap_or_default();
        let members: Vec<String> = stack.members.into_iter().map(|m| m.name).collect();
        [stack.feature, stack.project, members.join(", "), path]
    });
    print_table(["STACK", "PROJECT", "MEMBERS", "PATH"], rows);
    Ok(())
}

fn short_path(path: &str) -> String {
    let home = home::home_dir();
    match home.and_then(|home| {
        Path::new(path)
            .strip_prefix(home)
            .ok()
            .map(Path::to_path_buf)
    }) {
        Some(rest) => format!("~/{}", rest.display()),
        None => path.to_string(),
    }
}

fn print_table(header: [&str; 4], rows: impl Iterator<Item = [String; 4]>) {
    let mut table = Builder::default();
    table.push_record(header);
    for row in rows {
        table.push_record(row);
    }
    let mut table = table.build();
    table
        .with(Style::blank())
        .modify(Columns::new(..), Padding::new(0, 1, 0, 0));
    println!("{table}");
}
