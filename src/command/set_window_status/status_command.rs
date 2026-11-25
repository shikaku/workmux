//! Fork: `status_command`, the user's command run on every status update.

use std::process::{Command, Stdio};
use tracing::warn;

use crate::config::Config;
use crate::multiplexer::{AgentStatus, Multiplexer};
use crate::state::{PaneKey, StateStore};

/// The environment has a size limit, and the text can be a whole answer.
const MAX_MESSAGE_CHARS: usize = 4000;

/// Run `status_command` for the status just written to `pane_id` (`None`: it
/// was cleared) and do not wait for it. `message` is the question the agent
/// asks or the answer it finished with.
pub(crate) fn run(
    config: &Config,
    mux: &dyn Multiplexer,
    pane_id: &str,
    status: Option<AgentStatus>,
    message: Option<&str>,
) {
    let Some(script) = config
        .status_command
        .as_deref()
        .filter(|script| !script.trim().is_empty())
    else {
        return;
    };
    let agent = StateStore::new()
        .and_then(|store| {
            store.get_agent(&PaneKey {
                backend: mux.name().to_string(),
                instance: mux.instance_id(),
                pane_id: pane_id.to_string(),
            })
        })
        .ok()
        .flatten()
        .and_then(|agent| agent.agent_kind);

    let mut command = Command::new("sh");
    command
        .arg("-c")
        .arg(script)
        .env("WORKMUX_STATUS", status.map_or("clear", AgentStatus::name))
        .env("WORKMUX_PANE", pane_id)
        .env("WORKMUX_AGENT", agent.unwrap_or_default())
        .env("WORKMUX_MESSAGE", message.map(bounded).unwrap_or_default())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // Agents kill the process group of a hook that takes too long.
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
    match command.spawn() {
        // Reaps the child in a long-lived process, dies with a hook.
        Ok(mut child) => drop(std::thread::spawn(move || child.wait())),
        Err(error) => warn!(%error, "failed to run status_command"),
    }
}

/// An environment value cannot hold NUL.
fn bounded(message: &str) -> String {
    message
        .chars()
        .filter(|c| *c != '\0')
        .take(MAX_MESSAGE_CHARS)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn message_fits_the_environment() {
        assert_eq!(bounded("a\0b\nc"), "ab\nc");
        assert_eq!(bounded(&"ы".repeat(5000)).chars().count(), 4000);
    }
}
