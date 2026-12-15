//! Restoring whole stacks after a crash: a stack that lost a window with an
//! agent in it is opened as one.

use anyhow::{Context, Result};

use super::open::{has_conversation, open_member};
use super::record::{StackMemberRecord, StackRecord};
use super::scope::{find, handle_of, same_path};
use crate::git;
use crate::multiplexer::Multiplexer;
use crate::multiplexer::types::ResumeMode;
use crate::state::StateStore;
use crate::workflow::resurrect::{self, ResurrectAction, ResurrectCandidate};
use crate::workflow::{SetupOptions, WorkflowContext};

pub struct LostStack {
    record: StackRecord,
    members: Vec<LostMember>,
}

struct LostMember {
    member: StackMemberRecord,
    context: WorkflowContext,
    is_open: bool,
    /// The agents that ran in it.
    candidate: Option<ResurrectCandidate>,
}

/// Take the worktrees of stacks that are to be restored out of `candidates`,
/// which are those of the repository the command runs in.
pub fn plan(
    candidates: &mut Vec<ResurrectCandidate>,
    store: &StateStore,
    mux: &dyn Multiplexer,
) -> Result<Vec<LostStack>> {
    let cwd = std::env::current_dir().context("Failed to get current directory")?;
    let mut records: Vec<StackRecord> = Vec::new();
    for candidate in candidates.iter() {
        match find(&candidate.handle, &cwd) {
            Ok(Some((record, _))) if !records.contains(&record) => records.push(record),
            Ok(_) => {}
            Err(error) => eprintln!("  Stack of '{}' skipped: {error:#}", candidate.handle),
        }
    }

    let here = git::get_git_common_dir_in(Some(&cwd))?;
    let mut stacks = Vec::new();
    for record in records {
        // One broken member must not keep the rest of the repository down:
        // its worktrees are then restored on their own.
        let members = match plan_members(&record, candidates, &here, &cwd, store, mux) {
            Ok(members) => members,
            Err(error) => {
                eprintln!("  Stack '{}' skipped: {error:#}", record.feature);
                std::env::set_current_dir(&cwd).context("Failed to return to the directory")?;
                continue;
            }
        };
        let is_lost = members.iter().any(LostMember::is_lost);
        if is_lost {
            stacks.push(LostStack { record, members });
        } else {
            candidates.extend(members.into_iter().filter_map(|member| {
                same_path(&member.context.git_common_dir, &here)
                    .then_some(member.candidate)
                    .flatten()
            }));
        }
    }
    candidates.sort_by(|a, b| a.handle.cmp(&b.handle));
    Ok(stacks)
}

/// The members of `record`, with the agents they lost. `candidates` gives up
/// the worktrees of this repository only when every member could be read.
fn plan_members(
    record: &StackRecord,
    candidates: &mut Vec<ResurrectCandidate>,
    here: &std::path::Path,
    cwd: &std::path::Path,
    store: &StateStore,
    mux: &dyn Multiplexer,
) -> Result<Vec<LostMember>> {
    let mut read = Vec::new();
    for member in record.live_members() {
        let context = member
            .context(None, None)
            .with_context(|| format!("worktree '{}'", member.worktree.display()))?;
        let is_open = member.is_open(&context)?;
        let elsewhere = if same_path(&context.git_common_dir, here) {
            None
        } else {
            let found = plan_in(&member.worktree, store, mux);
            std::env::set_current_dir(cwd).context("Failed to return to the directory")?;
            Some(take(&mut found?, &member.handle))
        };
        read.push((member, context, is_open, elsewhere));
    }
    Ok(read
        .into_iter()
        .map(|(member, context, is_open, elsewhere)| LostMember {
            candidate: elsewhere.unwrap_or_else(|| take(candidates, &member.handle)),
            member: member.clone(),
            context,
            is_open,
        })
        .collect())
}

/// What there is to restore in the repository of `worktree`.
fn plan_in(
    worktree: &std::path::Path,
    store: &StateStore,
    mux: &dyn Multiplexer,
) -> Result<Vec<ResurrectCandidate>> {
    std::env::set_current_dir(worktree)
        .with_context(|| format!("Could not change directory to '{}'", worktree.display()))?;
    Ok(resurrect::plan(store, mux)?.candidates)
}

fn take(candidates: &mut Vec<ResurrectCandidate>, handle: &str) -> Option<ResurrectCandidate> {
    let index = candidates
        .iter()
        .position(|candidate| candidate.handle == handle)?;
    Some(candidates.remove(index))
}

impl LostStack {
    /// The worktrees whose windows are to be opened.
    pub fn count(&self) -> usize {
        self.members.iter().filter(|member| !member.is_open).count()
    }

    pub fn print(&self) {
        for member in &self.members {
            println!(
                "  {:<20} -> {} (stack '{}')",
                member.label(),
                if member.is_open {
                    "skipping (already open)"
                } else {
                    "restoring"
                },
                self.record.feature
            );
        }
    }

    /// Open the windows that are closed.
    pub fn restore(
        &self,
        store: &StateStore,
        restored: &mut Vec<String>,
        failed: &mut Vec<String>,
    ) {
        for member in self.members.iter().filter(|member| !member.is_open) {
            match member.open(&self.record) {
                Ok(()) => {
                    if let Some(candidate) = &member.candidate
                        && let Err(error) = store.consume_agent_sources(&candidate.stale_sources)
                    {
                        tracing::warn!(%error, "resurrect:exec failed to consume stale state");
                    }
                    restored.push(member.label());
                }
                Err(error) => {
                    eprintln!("  Failed to restore '{}': {error:#}", member.label());
                    failed.push(member.label());
                }
            }
        }
    }
}

impl LostMember {
    fn is_lost(&self) -> bool {
        !self.is_open
            && self
                .candidate
                .as_ref()
                .is_some_and(|candidate| matches!(candidate.action, ResurrectAction::Restore))
    }

    fn label(&self) -> String {
        let repo = handle_of(&self.context.main_worktree_root).unwrap_or_default();
        format!("{repo}/{}", self.member.handle)
    }

    fn open(&self, record: &StackRecord) -> Result<()> {
        let mut options = SetupOptions::new(false, false, true);
        options.mode = self.context.config.mode();
        options.focus_window = false;
        let mut agent = None;
        if let Some(candidate) = &self.candidate {
            options.mode = candidate.mode;
            options.resume_mode = candidate.resume_mode();
            agent = candidate.agent.as_deref();
        } else if has_conversation(&self.member, &self.context) {
            options.resume_mode = ResumeMode::Continue;
        }
        open_member(
            record,
            &self.member,
            &self.context,
            options,
            false,
            None,
            None,
            false,
            agent,
        )?;
        Ok(())
    }
}
