//! Closing the windows of a whole stack.

use anyhow::{Result, bail};

use super::record::StackRecord;
use super::scope;
use crate::command::close::{NotOpen, close_worktree};

/// Close the windows that are open, the one the command runs in last.
pub fn run(record: &StackRecord, quiet: bool) -> Result<()> {
    let mut members = Vec::new();
    for member in record.live_members() {
        let context = member.context(None, None)?;
        let is_current = scope::is_current(&context, &member.handle, &member.worktree)?;
        members.push((is_current, member, context));
    }
    members.sort_by_key(|(is_current, ..)| *is_current);

    let mut closed = 0;
    let mut errors = Vec::new();
    for (is_current, member, context) in members {
        // Its window shows the errors.
        if is_current && !errors.is_empty() {
            break;
        }
        match close_worktree(
            &member.handle,
            &member.worktree,
            &context.config,
            !is_current,
        ) {
            Ok(message) => {
                closed += 1;
                if let Some(message) = message.filter(|_| !quiet) {
                    println!("{message}");
                }
            }
            Err(error) if error.is::<NotOpen>() => {}
            Err(error) => errors.push(format!("{}: {error:#}", member.name)),
        }
    }
    if !errors.is_empty() {
        bail!("Failed to close stack members:\n  {}", errors.join("\n  "));
    }
    // The dashboard is silent then, as upstream's is for one worktree.
    if closed == 0 && !quiet {
        bail!("No window of the stack '{}' is open", record.feature);
    }
    Ok(())
}
