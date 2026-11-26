//! Fork: what Claude Code says about work in the background.
//!
//! A conversation moved to the background (`/bg`, agent view) goes on in
//! Claude's daemon, and its hooks carry neither `TMUX_PANE` nor a process
//! ancestry that leads to the pane showing it. And a turn ends (`Stop`) while
//! the subagents it started in the background still work.

use super::*;
use std::path::PathBuf;

/// Optional hook fields: a malformed value must not fail the parse.
#[derive(Default, Deserialize)]
pub(super) struct HookExtra {
    /// What still runs when Claude's turn ends.
    #[serde(default)]
    background_tasks: serde_json::Value,
    /// Claude's `Notification`: what the agent asks for.
    #[serde(default, deserialize_with = "lenient_string")]
    message: Option<String>,
    /// The answer a turn ended with.
    #[serde(default, deserialize_with = "lenient_string")]
    last_assistant_message: Option<String>,
}

impl HookExtra {
    /// Whether the agent will go on by itself. Shells (dev servers), monitors,
    /// teammates and cloud sessions can outlive the turn indefinitely, so only
    /// subagents and workflows count.
    fn works_in_background(&self) -> bool {
        let field = |task: &serde_json::Value, name| {
            task.get(name)
                .and_then(|value| value.as_str())
                .map(str::to_string)
        };
        self.background_tasks.as_array().is_some_and(|tasks| {
            tasks.iter().any(|task| {
                field(task, "status").as_deref() == Some("running")
                    && matches!(
                        field(task, "type").as_deref(),
                        Some("subagent" | "workflow")
                    )
            })
        })
    }

    /// The text that goes with `status`.
    pub(super) fn message(&self, status: Option<AgentStatus>) -> Option<&str> {
        match status {
            Some(AgentStatus::Done) => self.last_assistant_message.as_deref(),
            Some(AgentStatus::Waiting) => self.message.as_deref(),
            _ => None,
        }
    }
}

/// `done` is `working` while the agent's own background work goes on.
pub(super) fn effective_status(
    cmd: SetWindowStatusCommand,
    hook: Option<&HookInput>,
) -> SetWindowStatusCommand {
    match cmd {
        SetWindowStatusCommand::Done
            if hook.is_some_and(|hook| hook.extra.works_in_background()) =>
        {
            SetWindowStatusCommand::Working
        }
        cmd => cmd,
    }
}

/// The background job this hook belongs to, if the hook has no pane of its own.
fn detached_job(mux: &dyn Multiplexer) -> Option<String> {
    if mux.name() != "tmux" || mux.current_pane_id().is_some_and(|pane| !pane.is_empty()) {
        return None;
    }
    job_name(std::env::var_os("CLAUDE_JOB_DIR")?.as_ref())
}

fn job_name(dir: &Path) -> Option<String> {
    let name = dir.file_name()?.to_str()?;
    (valid_session_id(name) && !name.starts_with('.')).then(|| name.to_string())
}

/// `<state dir>/claude-jobs/<job>` holds the session the job was last seen
/// with. A job keeps its name when `/clear` gives it a new session.
fn jobs_dir() -> Option<PathBuf> {
    Some(crate::xdg::state_dir().ok()?.join("claude-jobs"))
}

/// The pane that shows a background session no stored agent has: the pane of
/// the job's previous session, the pane whose session continued in this one,
/// or the pane running `claude attach` for the job.
pub(super) fn find_pane(mux: &dyn Multiplexer, hook: Option<&HookInput>) -> Option<String> {
    let job = detached_job(mux)?;
    let hook = hook?;
    let session_id = hook.session_id()?;
    let live_panes = mux.get_all_live_pane_info().ok()?;
    let agents = StateStore::new().ok()?.list_all_agents().ok()?;
    let boot_id = mux.server_boot_id().ok().flatten();
    let instance = mux.instance_id();
    let pane_of = |session: &str| {
        select_pane_for_agent_session(
            &agents,
            &live_panes,
            mux.name(),
            &instance,
            session,
            boot_id.as_deref(),
        )
    };

    if let Some(pane_id) = jobs_dir()
        .and_then(|dir| std::fs::read_to_string(dir.join(&job)).ok())
        .and_then(|previous| pane_of(&previous))
    {
        return Some(pane_id);
    }
    if let Some(transcript) = hook.transcript_path()
        && let Some(pane_id) = only(
            agents
                .iter()
                .filter_map(|agent| agent.agent_session_id.as_deref())
                .filter(|previous| {
                    transcript_records_continuation(transcript, previous, session_id)
                })
                .filter_map(pane_of),
        )
    {
        return Some(pane_id);
    }
    let processes = crate::cmd::Cmd::new("ps")
        .args(&["-axo", "pid=,ppid=,command="])
        .run_and_capture_stdout()
        .ok()?;
    select_attached_pane(&live_panes, &processes, &job)
}

/// The pane running `claude attach <job>`, if exactly one.
fn select_attached_pane(
    live_panes: &HashMap<String, LivePaneInfo>,
    processes: &str,
    job: &str,
) -> Option<String> {
    let parents = parse_process_parents(processes);
    only(processes.lines().filter_map(|line| {
        let mut fields = line.split_whitespace();
        let pid = fields.next()?.parse().ok()?;
        let args: Vec<&str> = fields.skip(1).take(4).collect();
        fn name(arg: &str) -> Option<&str> {
            Path::new(arg).file_name().and_then(|name| name.to_str())
        }
        // A native install, or an npm one run by its interpreter.
        let rest = match args.as_slice() {
            [program, rest @ ..] if name(program) == Some("claude") => rest,
            [interpreter, program, rest @ ..]
                if matches!(name(interpreter), Some("node" | "bun"))
                    && name(program) == Some("claude") =>
            {
                rest
            }
            _ => return None,
        };
        if rest.first() != Some(&"attach") || rest.get(1) != Some(&job) {
            return None;
        }
        select_pane_for_process_ancestry(live_panes, &parents, pid)
    }))
}

/// The one distinct value of `values`.
fn only(mut values: impl Iterator<Item = String>) -> Option<String> {
    let first = values.next()?;
    values.all(|value| value == first).then_some(first)
}

/// A job file this young may belong to a hook whose agent is not stored yet.
const JOB_FILE_GRACE: std::time::Duration = std::time::Duration::from_secs(60);

/// Keep the session of the job whose status has just been written, and forget
/// the jobs no stored agent belongs to any more.
pub(super) fn remember_session(mux: &dyn Multiplexer, hook: Option<&HookInput>) {
    if let Some(job) = detached_job(mux)
        && let Some(session_id) = hook.and_then(HookInput::session_id)
        && let Some(dir) = jobs_dir()
        && let Err(error) = remember_in(&dir, &job, session_id, || {
            StateStore::new()?.list_all_agents()
        })
    {
        warn!(%error, %job, "failed to remember the session of a background job");
    }
}

fn remember_in(
    dir: &Path,
    job: &str,
    session_id: &str,
    agents: impl FnOnce() -> Result<Vec<AgentState>>,
) -> Result<()> {
    let path = dir.join(job);
    if std::fs::read_to_string(&path).is_ok_and(|known| known == session_id) {
        return Ok(());
    }
    std::fs::create_dir_all(dir)?;
    let agents = agents()?;
    for entry in std::fs::read_dir(dir)?.flatten() {
        // Dot files are another hook's unfinished writes.
        if entry.file_name().as_encoded_bytes().starts_with(b".") || is_young(&entry) {
            continue;
        }
        let held = std::fs::read_to_string(entry.path()).is_ok_and(|session| {
            agents
                .iter()
                .any(|agent| agent.agent_session_id.as_deref() == Some(&session))
        });
        if !held {
            let _ = std::fs::remove_file(entry.path());
        }
    }
    crate::util::write_atomic(&path, session_id.as_bytes())
}

fn is_young(entry: &std::fs::DirEntry) -> bool {
    entry
        .metadata()
        .and_then(|metadata| metadata.modified())
        .ok()
        .and_then(|modified| modified.elapsed().ok())
        .is_none_or(|age| age < JOB_FILE_GRACE)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::command::set_window_status::tests::{agent_state, live_pane};

    fn hook(json: &str) -> HookInput {
        parse_hook_input(json).unwrap()
    }

    fn status_after_done(json: &str) -> &'static str {
        match effective_status(SetWindowStatusCommand::Done, Some(&hook(json))) {
            SetWindowStatusCommand::Working => "working",
            SetWindowStatusCommand::Done => "done",
            _ => "other",
        }
    }

    #[test]
    fn done_is_working_while_subagents_or_workflows_run() {
        for (tasks, expected) in [
            (r#"[{"type":"subagent","status":"running"}]"#, "working"),
            (r#"[{"type":"workflow","status":"running"}]"#, "working"),
            (
                r#"[{"type":"shell","status":"running"},{"type":"subagent","status":"running"}]"#,
                "working",
            ),
            (r#"[{"type":"subagent","status":"completed"}]"#, "done"),
            (r#"[{"type":"shell","status":"running"}]"#, "done"),
            (r#"[{"type":"monitor","status":"running"}]"#, "done"),
            (r#"[{"type":"teammate","status":"running"}]"#, "done"),
            ("[]", "done"),
            ("null", "done"),
            (r#"{"type":"subagent","status":"running"}"#, "done"),
            (r#"[1, "subagent", null]"#, "done"),
        ] {
            let json = format!(r#"{{"session_id":"s","background_tasks":{tasks}}}"#);
            assert_eq!(status_after_done(&json), expected, "{tasks}");
        }
        assert_eq!(status_after_done(r#"{"session_id":"s"}"#), "done");
    }

    #[test]
    fn only_done_depends_on_background_work() {
        let hook = hook(r#"{"background_tasks":[{"type":"subagent","status":"running"}]}"#);
        assert!(matches!(
            effective_status(SetWindowStatusCommand::Waiting, Some(&hook)),
            SetWindowStatusCommand::Waiting
        ));
        assert!(matches!(
            effective_status(SetWindowStatusCommand::Clear, Some(&hook)),
            SetWindowStatusCommand::Clear
        ));
        assert!(matches!(
            effective_status(SetWindowStatusCommand::Done, None),
            SetWindowStatusCommand::Done
        ));
    }

    #[test]
    fn message_is_the_one_that_belongs_to_the_status() {
        let extra = hook(r#"{"message":"asks","last_assistant_message":"answers"}"#).extra;
        assert_eq!(extra.message(Some(AgentStatus::Done)), Some("answers"));
        assert_eq!(extra.message(Some(AgentStatus::Waiting)), Some("asks"));
        assert_eq!(extra.message(Some(AgentStatus::Working)), None);
        assert_eq!(extra.message(None), None);
        let malformed = hook(r#"{"message":1,"last_assistant_message":{}}"#).extra;
        assert_eq!(malformed.message(Some(AgentStatus::Done)), None);
    }

    #[test]
    fn job_name_is_a_plain_directory_name() {
        assert_eq!(
            job_name(Path::new("/home/me/.claude/jobs/25ecd2fc")).as_deref(),
            Some("25ecd2fc")
        );
        for dir in ["", "/", "/jobs/..", "/jobs/.hidden", "/jobs/a b"] {
            assert_eq!(job_name(Path::new(dir)), None, "{dir:?}");
        }
    }

    #[test]
    fn attached_pane_is_the_only_one_running_claude_attach() {
        let panes = HashMap::from([
            ("%1".to_string(), live_pane(100, "claude")),
            ("%2".to_string(), live_pane(200, "claude")),
        ]);
        let shells = "  100     1 -zsh\n  200     1 -zsh\n";
        let select = |rest: &str| select_attached_pane(&panes, &format!("{shells}{rest}"), "job1");

        assert_eq!(
            select("  101   100 claude attach job1\n"),
            Some("%1".to_string())
        );
        assert_eq!(
            select("  201   200 sh -c x\n  202   201 /opt/bin/claude attach job1 --x\n"),
            Some("%2".to_string())
        );
        assert_eq!(
            select("  101   100 node /usr/local/bin/claude attach job1\n"),
            Some("%1".to_string())
        );
        assert_eq!(select("  101   100 vim claude attach job1\n"), None);
        // Another job, other commands and a process outside every pane.
        assert_eq!(select("  101   100 claude attach job2\n"), None);
        assert_eq!(select("  101   100 claude\n  102 100 vim claude\n"), None);
        assert_eq!(select("  301     1 claude attach job1\n"), None);
        // Two panes show the job, so neither is the one.
        assert_eq!(
            select("  101   100 claude attach job1\n  201   200 claude attach job1\n"),
            None
        );
    }

    #[test]
    fn remembering_a_session_forgets_jobs_without_an_agent() {
        let dir = tempfile::tempdir().unwrap();
        let jobs = dir.path().join("claude-jobs");
        let agents = || {
            Ok(vec![
                agent_state("%1", 100, "held"),
                agent_state("%2", 200, "new"),
            ])
        };
        let read = |job: &str| std::fs::read_to_string(jobs.join(job)).ok();

        let age = |job: &str| {
            let old = std::time::SystemTime::now() - JOB_FILE_GRACE * 2;
            let file = std::fs::File::options()
                .write(true)
                .open(jobs.join(job))
                .unwrap();
            file.set_modified(old).unwrap();
        };

        remember_in(&jobs, "young", "lost", agents).unwrap();
        remember_in(&jobs, "gone", "lost", agents).unwrap();
        age("gone");
        remember_in(&jobs, "kept", "held", agents).unwrap();
        age("kept");
        // Another hook may not have stored its agent yet.
        assert_eq!(read("young").as_deref(), Some("lost"));
        assert_eq!(read("gone"), None);
        remember_in(&jobs, "job", "old", agents).unwrap();
        remember_in(&jobs, "job", "new", agents).unwrap();

        assert_eq!(read("kept").as_deref(), Some("held"));
        assert_eq!(read("job").as_deref(), Some("new"));
        // A known session needs neither the agents nor a write.
        remember_in(&jobs, "job", "new", || anyhow::bail!("not read")).unwrap();
    }
}
