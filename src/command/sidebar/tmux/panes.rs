//! Sidebar pane creation, destruction, and lifecycle management.

use anyhow::{Result, anyhow};
use tracing::debug;

use crate::config::SidebarPosition;

use super::super::app::HostIdentity;
use super::super::daemon_ctrl::kill_daemon;
use super::super::hint::HintReturn;
use super::super::host::TmuxHost;
use super::super::read_sidebar_position;
use super::hooks::remove_hooks;
use super::layout_tree::{layout_after_sidebar_remove, reflow_after_sidebar_add};
use super::{SIDEBAR_ROLE_VALUE, SidebarScope};

const PENDING_SELECTION_OPTION: &str = "@workmux_sidebar_pending_selection";
/// Fork: the pane `workmux sidebar hint` focused the sidebar from.
const HINT_RETURN_OPTION: &str = "@workmux_sidebar_hint_return";
/// Marks a way back to a pane the window was zoomed on.
const HINT_RETURN_ZOOMED: &str = "zoomed";

fn parse_window_panes(output: &str) -> (Option<&str>, Option<&str>) {
    let mut sidebar_pane_id = None;
    let mut first_pane_id = None;
    for line in output.lines() {
        let (pane_id, role) = line.split_once('\t').unwrap_or((line, ""));
        let pane_id = pane_id.trim();
        if first_pane_id.is_none() && !pane_id.is_empty() {
            first_pane_id = Some(pane_id);
        }
        if role.trim() == SIDEBAR_ROLE_VALUE {
            sidebar_pane_id = Some(pane_id);
        }
    }
    (sidebar_pane_id, first_pane_id)
}

fn query_window_panes(tmux: &TmuxHost, window_id: &str) -> Result<String> {
    tmux.cmd()
        .args(&[
            "list-panes",
            "-t",
            window_id,
            "-F",
            "#{pane_id}\t#{@workmux_role}",
        ])
        .run_and_capture_stdout()
}

/// Find the sidebar pane in a window, if one exists.
pub(crate) fn find_sidebar_pane_in_window(
    tmux: &TmuxHost,
    window_id: &str,
) -> Result<Option<String>> {
    let output = query_window_panes(tmux, window_id)?;
    Ok(parse_window_panes(&output).0.map(str::to_string))
}

/// Check if a window already has a sidebar pane.
pub(crate) fn find_sidebar_in_window(tmux: &TmuxHost, window_id: &str) -> Result<bool> {
    Ok(find_sidebar_pane_in_window(tmux, window_id)?.is_some())
}

/// Whether a `#{pane_active}\t#{@workmux_role}\t#{window_active_clients}`
/// listing shows a window that no client is viewing, with a sidebar as its
/// active pane.
fn unseen_window_focuses_sidebar(output: &str) -> bool {
    output.lines().any(|line| {
        let mut fields = line.split('\t');
        fields.next() == Some("1")
            && fields.next().map(str::trim) == Some(SIDEBAR_ROLE_VALUE)
            && fields.next().map(str::trim) == Some("0")
    })
}

/// Fork: give a window's focus back from its sidebar to the pane focused
/// before it, once no client views the window. A click on a sidebar tile
/// selects the sidebar pane (tmux's MouseDown1Pane does `select-pane -t =`
/// first) before the sidebar switches the client away, and the window kept
/// it, so coming back to the window landed in the sidebar.
///
/// Called after the client has left: while a client still shows the window,
/// `last-pane` fires the pane's focus-in, which clears a done or waiting
/// status the user never saw, and moves the focus of any other client on
/// the window. A window still in view (the target was in it, or another
/// client shows it) is left alone.
pub(crate) fn release_sidebar_focus(tmux: &TmuxHost, window_id: &str) {
    // An empty target would mean the caller's current window
    if window_id.is_empty() {
        return;
    }
    let Ok(output) = tmux
        .cmd()
        .args(&[
            "list-panes",
            "-t",
            window_id,
            "-F",
            "#{pane_active}\t#{@workmux_role}\t#{window_active_clients}",
        ])
        .run_and_capture_stdout()
    else {
        return;
    };
    if unseen_window_focuses_sidebar(&output) {
        // A window whose only focused pane was the sidebar has no last pane
        let _ = tmux.cmd().args(&["last-pane", "-t", window_id]).run();
    }
}

/// Leave an agent selection for a sidebar process before switching to it.
pub(crate) fn set_pending_selection(
    tmux: &TmuxHost,
    sidebar_pane_id: &str,
    agent_pane_id: &str,
) -> Result<()> {
    tmux.cmd()
        .args(&[
            "set-option",
            "-p",
            "-t",
            sidebar_pane_id,
            PENDING_SELECTION_OPTION,
            agent_pane_id,
        ])
        .run()
        .map(|_| ())
}

pub(crate) fn clear_pending_selection(tmux: &TmuxHost, sidebar_pane_id: &str) {
    let _ = tmux
        .cmd()
        .args(&[
            "set-option",
            "-pu",
            "-t",
            sidebar_pane_id,
            PENDING_SELECTION_OPTION,
        ])
        .run();
}

/// Take the selection handed off by another sidebar process.
pub(crate) fn take_pending_selection(tmux: &TmuxHost, sidebar_pane_id: &str) -> Option<String> {
    let selection = tmux
        .cmd()
        .args(&[
            "show-option",
            "-pqv",
            "-t",
            sidebar_pane_id,
            PENDING_SELECTION_OPTION,
        ])
        .run_and_capture_stdout()
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty());
    clear_pending_selection(tmux, sidebar_pane_id);
    selection
}

/// Fork: show jump labels in the sidebar of the caller's window. The sidebar
/// takes the focus, so it gets the keys, and learns which pane to give it
/// back to; `;` turns the labels on there. A window without a sidebar gets a
/// message instead.
pub(crate) fn start_hint(tmux: &TmuxHost) -> Result<()> {
    let window_id = super::current_window(tmux)?;
    let caller = std::env::var("TMUX_PANE").ok();
    let caller_state = tmux
        .cmd()
        .args(&[
            "display-message",
            "-p",
            "-t",
            caller.as_deref().unwrap_or(&window_id),
            "#{pane_id} #{window_zoomed_flag}",
        ])
        .run_and_capture_stdout()?;
    let mut caller_state = caller_state.split_whitespace();
    let current_pane = caller_state.next().unwrap_or_default().to_string();
    // Focusing the sidebar unzooms the window; the way back zooms it again.
    let zoomed = caller_state.next() == Some("1");
    let Some(sidebar_pane_id) = find_sidebar_pane_in_window(tmux, &window_id)? else {
        tmux.cmd()
            .args(&["display-message", "workmux: no sidebar in this window"])
            .run()?;
        return Ok(());
    };
    if current_pane != sidebar_pane_id {
        let way_back = if zoomed {
            format!("{current_pane} {HINT_RETURN_ZOOMED}")
        } else {
            current_pane.clone()
        };
        tmux.cmd()
            .args(&[
                "set-option",
                "-p",
                "-t",
                &sidebar_pane_id,
                HINT_RETURN_OPTION,
                &way_back,
            ])
            .run()?;
        tmux.cmd()
            .args(&["select-pane", "-t", &sidebar_pane_id])
            .run()?;
    }
    // A bare `;` would end the tmux command.
    tmux.cmd()
        .args(&["send-keys", "-t", &sidebar_pane_id, "\\;"])
        .run()?;
    Ok(())
}

/// Fork: take the pane `start_hint` left on a sidebar.
pub(crate) fn take_hint_return(tmux: &TmuxHost, sidebar_pane_id: &str) -> Option<HintReturn> {
    let way_back = tmux
        .cmd()
        .args(&[
            "show-option",
            "-pqv",
            "-t",
            sidebar_pane_id,
            HINT_RETURN_OPTION,
        ])
        .run_and_capture_stdout()
        .ok()
        .and_then(|value| {
            let mut parts = value.split_whitespace();
            Some(HintReturn {
                pane_id: parts.next()?.to_string(),
                zoomed: parts.next() == Some(HINT_RETURN_ZOOMED),
            })
        });
    let _ = tmux
        .cmd()
        .args(&[
            "set-option",
            "-pu",
            "-t",
            sidebar_pane_id,
            HINT_RETURN_OPTION,
        ])
        .run();
    way_back
}

/// Create a sidebar pane in a specific window (idempotent).
pub(crate) fn create_sidebar_in_window(
    tmux: &TmuxHost,
    window_id: &str,
    position: SidebarPosition,
    size: u16,
) -> Result<()> {
    let panes =
        query_window_panes(tmux, window_id).or_else(|_| query_window_panes(tmux, window_id))?;
    let target_pane = match parse_window_panes(&panes) {
        (Some(_), _) => {
            debug!(
                window_id,
                "create_sidebar_in_window: already exists, skipping"
            );
            return Ok(());
        }
        (None, Some(target_pane)) => target_pane.to_string(),
        (None, None) => return Ok(()),
    };
    if target_pane.is_empty() {
        return Ok(());
    }

    let exe = std::env::current_exe()?;
    let exe_str = exe.to_str().ok_or_else(|| anyhow!("exe path not UTF-8"))?;
    let size_str = size.to_string();

    debug!(window_id, position = ?position, size, "create_sidebar_in_window: creating");

    let split_flag = match position {
        SidebarPosition::Left => "-hbf",
        SidebarPosition::Top => "-vbf",
    };

    let new_pane_id = tmux
        .cmd()
        .args(&[
            "split-window",
            split_flag,
            "-l",
            &size_str,
            "-t",
            &target_pane,
            "-d",
            "-P",
            "-F",
            "#{pane_id}",
            exe_str,
            "_sidebar-run",
        ])
        .run_and_capture_stdout()?
        .trim()
        .to_string();

    if let Err(error) = tmux
        .cmd()
        .args(&[
            "set-option",
            "-p",
            "-t",
            &new_pane_id,
            "@workmux_role",
            SIDEBAR_ROLE_VALUE,
        ])
        .run()
    {
        let _ = tmux.cmd().args(&["kill-pane", "-t", &new_pane_id]).run();
        return Err(anyhow!(
            "failed to mark sidebar pane {new_pane_id} in window {window_id}: {error}"
        ));
    }

    reflow_after_sidebar_add(tmux, window_id, &new_pane_id, position, size);

    debug!(
        window_id,
        pane_id = new_pane_id.as_str(),
        requested_size = size,
        "create_sidebar_in_window: done"
    );

    Ok(())
}

enum SidebarWindowScope<'a> {
    All,
    Session(&'a str),
}

fn sidebar_window_extent_format(position: SidebarPosition) -> &'static str {
    match position {
        SidebarPosition::Left => "#{window_id} #{window_width}",
        SidebarPosition::Top => "#{window_id} #{window_height}",
    }
}

fn list_windows_for_sidebars(
    tmux: &TmuxHost,
    scope: SidebarWindowScope<'_>,
    position: SidebarPosition,
) -> Result<String> {
    let format = sidebar_window_extent_format(position);
    match scope {
        SidebarWindowScope::All => tmux
            .cmd()
            .args(&["list-windows", "-a", "-F", format])
            .run_and_capture_stdout(),
        SidebarWindowScope::Session(session_id) => tmux
            .cmd()
            .args(&["list-windows", "-t", session_id, "-F", format])
            .run_and_capture_stdout(),
    }
}

/// Create sidebars in all existing tmux windows.
///
/// Computes width per-window from `#{window_width}` so each window gets a
/// sidebar proportional to its own dimensions. Unattached sessions may have
/// stale geometry, but `reflow()` corrects them on reattach.
pub(crate) fn create_sidebars_in_all_windows(
    tmux: &TmuxHost,
    config: &crate::config::Config,
) -> Result<()> {
    let position = read_sidebar_position(&tmux.host(), config);
    let output = list_windows_for_sidebars(tmux, SidebarWindowScope::All, position)?;

    debug!(position = ?position, "create_sidebars_in_all_windows: creating sidebars");
    create_sidebars_from_window_output(tmux, &output, config, position)
}

/// Create sidebars in all windows of a specific session (by session_id).
pub(crate) fn create_sidebars_in_session(
    tmux: &TmuxHost,
    session_id: &str,
    config: &crate::config::Config,
) -> Result<()> {
    let position = read_sidebar_position(&tmux.host(), config);
    let output =
        list_windows_for_sidebars(tmux, SidebarWindowScope::Session(session_id), position)?;

    debug!(session_id, position = ?position, "create_sidebars_in_session: creating sidebars");
    create_sidebars_from_window_output(tmux, &output, config, position)
}

fn create_sidebars_from_window_output(
    tmux: &TmuxHost,
    output: &str,
    config: &crate::config::Config,
    position: SidebarPosition,
) -> Result<()> {
    let mut errors = Vec::new();
    for line in output.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let (window_id, extent_str) = line.split_once(' ').unwrap_or((line, "0"));
        let window_extent: u16 = extent_str.parse().unwrap_or(0);
        let size = super::effective_size_for(tmux, config, position, window_extent);
        if let Err(error) = create_sidebar_in_window(tmux, window_id, position, size) {
            errors.push(format!("{window_id}: {error}"));
        }
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(anyhow!(
            "failed to create sidebars in {} window(s): {}",
            errors.len(),
            errors.join("; ")
        ))
    }
}

fn compute_sidebar_layouts(
    tmux: &TmuxHost,
    sidebars: &[(String, String)],
    position: SidebarPosition,
) -> Vec<Option<String>> {
    sidebars
        .iter()
        .map(|(window_id, pane_id)| layout_after_sidebar_remove(tmux, window_id, pane_id, position))
        .collect()
}

fn kill_panes_and_apply_layouts(
    tmux: &TmuxHost,
    sidebars: &[(String, String)],
    layouts: &[Option<String>],
) {
    for (_, pane_id) in sidebars {
        let _ = tmux.cmd().args(&["kill-pane", "-t", pane_id]).run();
    }
    for (i, (window_id, _)) in sidebars.iter().enumerate() {
        if let Some(layout) = &layouts[i] {
            let _ = tmux
                .cmd()
                .args(&["select-layout", "-t", window_id, layout])
                .run();
        }
    }
}

/// Kill sidebar panes only in a specific session (by session_id).
/// Handles layout restoration for killed panes.
pub(crate) fn kill_sidebars_in_session(tmux: &TmuxHost, session_id: &str) {
    let config = crate::config::Config::load(None).unwrap_or_default();
    let position = read_sidebar_position(&tmux.host(), &config);
    let output = tmux
        .cmd()
        .args(&[
            "list-panes",
            "-a",
            "-F",
            "#{session_id} #{window_id} #{pane_id} #{@workmux_role}",
        ])
        .run_and_capture_stdout()
        .unwrap_or_default();

    let session_sidebars: Vec<(String, String)> = output
        .lines()
        .filter_map(|line| {
            let mut parts = line.splitn(4, ' ');
            let sid = parts.next()?;
            let window_id = parts.next()?;
            let pane_id = parts.next()?;
            let role = parts.next()?.trim();
            (role == SIDEBAR_ROLE_VALUE && sid == session_id)
                .then(|| (window_id.to_string(), pane_id.to_string()))
        })
        .collect();

    let layouts = compute_sidebar_layouts(tmux, &session_sidebars, position);
    kill_panes_and_apply_layouts(tmux, &session_sidebars, &layouts);
}

/// Find all sidebar panes across all windows. Returns (window_id, pane_id) pairs.
pub(crate) fn list_sidebar_panes(tmux: &TmuxHost) -> Vec<(String, String)> {
    let output = tmux
        .cmd()
        .args(&[
            "list-panes",
            "-a",
            "-F",
            "#{window_id} #{pane_id} #{@workmux_role}",
        ])
        .run_and_capture_stdout()
        .unwrap_or_default();

    output
        .lines()
        .filter_map(|line| {
            let (window_id, rest) = line.split_once(' ')?;
            let (pane_id, role) = rest.split_once(' ')?;
            (role.trim() == SIDEBAR_ROLE_VALUE)
                .then(|| (window_id.to_string(), pane_id.to_string()))
        })
        .collect()
}

/// Kill all sidebar panes and reflow content to fill the window.
///
/// Computes the target layout from the live tree BEFORE killing panes,
/// then applies it after. This preserves pane arrangements the user
/// created while the sidebar was open.
pub(crate) fn kill_all_sidebars_and_restore_layouts(tmux: &TmuxHost) {
    let config = crate::config::Config::load(None).unwrap_or_default();
    let position = read_sidebar_position(&tmux.host(), &config);
    let sidebars = list_sidebar_panes(tmux);

    let layouts = compute_sidebar_layouts(tmux, &sidebars, position);
    kill_panes_and_apply_layouts(tmux, &sidebars, &layouts);
}

fn is_own_sidebar(pane_id: &str, own_pane_id: &str) -> bool {
    pane_id == own_pane_id
}

/// Shut down sidebars (called when any sidebar quits).
/// Kills other sidebar panes immediately, then defers our own window's
/// layout reflow so it fires after our process exits and the pane closes.
///
/// In session-scoped mode, only kills sidebars in our session and removes
/// our session from the scope set. Full cleanup (daemon, hooks) only happens
/// when no scoped sessions remain.
pub(crate) fn shutdown_all_sidebars(tmux: &TmuxHost, identity: &HostIdentity) {
    let config = crate::config::Config::load(None).unwrap_or_default();
    let position = read_sidebar_position(&tmux.host(), &config);
    let our_pane = identity.pane_id.as_str();
    let our_window = identity.window_id.as_str();
    let our_session_id = identity.session_id.as_str();

    let scope = super::current_scope(tmux);

    let sidebars = match &scope {
        SidebarScope::Sessions(ids) => {
            let our_sid = our_session_id;
            let output = tmux
                .cmd()
                .args(&[
                    "list-panes",
                    "-a",
                    "-F",
                    "#{session_id} #{window_id} #{pane_id} #{@workmux_role}",
                ])
                .run_and_capture_stdout()
                .unwrap_or_default();
            let sidebars: Vec<_> = output
                .lines()
                .filter_map(|line| {
                    let mut parts = line.splitn(4, ' ');
                    let sid = parts.next()?;
                    let wid = parts.next()?;
                    let pid = parts.next()?;
                    let role = parts.next()?.trim();
                    (role == SIDEBAR_ROLE_VALUE && sid == our_sid)
                        .then(|| (wid.to_string(), pid.to_string()))
                })
                .collect();

            // Update scope: remove our session from the set
            let mut remaining = ids.clone();
            remaining.remove(our_sid);
            if remaining.is_empty() {
                super::set_scope(tmux, &SidebarScope::Off);
            } else {
                super::set_scope(tmux, &SidebarScope::Sessions(remaining));
            }

            sidebars
        }
        _ => list_sidebar_panes(tmux),
    };

    let layouts = compute_sidebar_layouts(tmux, &sidebars, position);

    let other_sidebars: Vec<(String, String)> = sidebars
        .iter()
        .filter(|(_, pane_id)| !is_own_sidebar(pane_id, our_pane))
        .cloned()
        .collect();
    let other_layouts: Vec<Option<String>> = sidebars
        .iter()
        .enumerate()
        .filter(|(_, (_, pane_id))| !is_own_sidebar(pane_id, our_pane))
        .map(|(i, _)| layouts[i].clone())
        .collect();
    let our_layout = sidebars
        .iter()
        .enumerate()
        .find(|(_, (_, pane_id))| is_own_sidebar(pane_id, our_pane))
        .and_then(|(i, _)| layouts[i].clone());

    kill_panes_and_apply_layouts(tmux, &other_sidebars, &other_layouts);

    // Full cleanup only if no scoped sessions remain (or global mode)
    let remaining_scope = super::current_scope(tmux);
    let full_cleanup = !matches!(remaining_scope, SidebarScope::Sessions(_));

    if full_cleanup {
        kill_daemon(&tmux.host());
        remove_hooks(tmux);
        super::clear_sidebar_globals(tmux);
    }

    // Defer our own window's layout reflow until after our pane closes
    if let Some(layout) = our_layout {
        let cmd = format!("sleep 0.1; tmux select-layout -t {our_window} '{layout}' 2>/dev/null");
        let _ = tmux.cmd().args(&["run-shell", "-b", &cmd]).run();
    }
}

/// The sidebar's stable identity, from its `TMUX_PANE`.
pub(crate) fn host_identity(tmux: &TmuxHost) -> Option<HostIdentity> {
    let pane_id = std::env::var("TMUX_PANE")
        .ok()
        .filter(|pane_id| !pane_id.is_empty())?;
    let output = tmux
        .cmd()
        .args(&[
            "display-message",
            "-p",
            "-t",
            &pane_id,
            "#{session_name}\t#{session_id}\t#{window_id}\t#{pane_id}",
        ])
        .run_and_capture_stdout()
        .ok()?;

    let identity = parse_host_identity(&output)?;
    (identity.pane_id == pane_id).then_some(identity)
}

fn parse_host_identity(output: &str) -> Option<HostIdentity> {
    let mut parts = output.trim().split('\t');
    let identity = HostIdentity {
        session_name: parts.next()?.to_string(),
        session_id: parts.next()?.to_string(),
        window_id: parts.next()?.to_string(),
        pane_id: parts.next()?.to_string(),
    };
    if parts.next().is_some()
        || identity.session_name.is_empty()
        || identity.session_id.is_empty()
        || identity.window_id.is_empty()
        || identity.pane_id.is_empty()
    {
        return None;
    }

    Some(identity)
}

fn pane_kill_command(pane_id: &str) -> String {
    format!(
        "sleep 0.05; tmux kill-pane -t {} 2>/dev/null || true",
        crate::shell::shell_quote(pane_id)
    )
}

/// Close a sidebar pane shortly after its client exits.
pub(crate) fn close_pane_after_exit(tmux: &TmuxHost, pane_id: &str) {
    let cmd = pane_kill_command(pane_id);
    let _ = tmux.cmd().args(&["run-shell", "-b", &cmd]).run();
}

fn sole_pane_is_sidebar(output: &str, pane_id: &str) -> bool {
    let mut panes = output
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty());
    panes.next() == Some(pane_id) && panes.next().is_none()
}

/// Whether the sidebar pane is the only pane left in its window.
pub(crate) fn sidebar_is_only_pane(tmux: &TmuxHost, window_id: &str, pane_id: &str) -> bool {
    tmux.cmd()
        .args(&["list-panes", "-t", window_id, "-F", "#{pane_id}"])
        .run_and_capture_stdout()
        .is_ok_and(|output| sole_pane_is_sidebar(&output, pane_id))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_an_active_sidebar_in_a_window_out_of_view_is_released() {
        assert!(unseen_window_focuses_sidebar("0\t\t0\n1\tsidebar\t0\n"));
        // Another client, or the one that stayed, still shows the window
        assert!(!unseen_window_focuses_sidebar("0\t\t1\n1\tsidebar\t1\n"));
        assert!(!unseen_window_focuses_sidebar("1\t\t0\n0\tsidebar\t0\n"));
        assert!(!unseen_window_focuses_sidebar("1\tsidebar-other\t0\n"));
        assert!(!unseen_window_focuses_sidebar(""));
    }

    /// A tmux server on its own socket, killed when dropped.
    struct TestServer {
        _dir: tempfile::TempDir,
        socket: String,
    }

    impl TestServer {
        fn start() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let socket = dir.path().join("tmux").to_string_lossy().into_owned();
            let server = Self { _dir: dir, socket };
            server.tmux(&[
                "-f",
                "/dev/null",
                "new-session",
                "-d",
                "-x",
                "120",
                "-y",
                "40",
            ]);
            server
        }

        fn tmux(&self, args: &[&str]) -> String {
            let output = std::process::Command::new("tmux")
                .arg("-S")
                .arg(&self.socket)
                .args(args)
                .output()
                .unwrap();
            assert!(output.status.success(), "tmux {args:?}: {output:?}");
            String::from_utf8(output.stdout).unwrap().trim().to_string()
        }

        fn active_pane(&self, window_id: &str) -> String {
            self.tmux(&["display-message", "-p", "-t", window_id, "#{pane_id}"])
        }
    }

    impl Drop for TestServer {
        fn drop(&mut self) {
            let _ = std::process::Command::new("tmux")
                .args(["-S", &self.socket, "kill-server"])
                .output();
        }
    }

    #[test]
    fn leaving_a_window_gives_its_focus_back_from_the_sidebar() {
        if which::which("tmux").is_err() {
            return;
        }
        // No client attaches, so every window counts as out of view.
        let server = TestServer::start();
        let tmux = TmuxHost::for_socket(&server.socket);
        let ids = server.tmux(&["display-message", "-p", "#{window_id} #{pane_id}"]);
        let (window, agent) = ids.split_once(' ').unwrap();
        let sidebar = server.tmux(&[
            "split-window",
            "-d",
            "-h",
            "-b",
            "-t",
            agent,
            "-P",
            "-F",
            "#{pane_id}",
        ]);
        server.tmux(&[
            "set-option",
            "-p",
            "-t",
            &sidebar,
            "@workmux_role",
            "sidebar",
        ]);

        // A click on a tile: tmux selects the sidebar before the sidebar acts
        server.tmux(&["select-pane", "-t", &sidebar]);
        release_sidebar_focus(&tmux, window);
        assert_eq!(server.active_pane(window), agent);

        // Not focused: nothing to give back, and no flip back to the sidebar
        release_sidebar_focus(&tmux, window);
        assert_eq!(server.active_pane(window), agent);

        // A window whose sidebar is the only pane ever focused has no last
        // pane: the sidebar keeps the focus and nothing fails.
        let ids = server.tmux(&["new-window", "-d", "-P", "-F", "#{window_id} #{pane_id}"]);
        let (lone_window, lone_sidebar) = ids.split_once(' ').unwrap();
        server.tmux(&[
            "set-option",
            "-p",
            "-t",
            lone_sidebar,
            "@workmux_role",
            "sidebar",
        ]);
        release_sidebar_focus(&tmux, lone_window);
        assert_eq!(server.active_pane(lone_window), lone_sidebar);
    }

    #[test]
    fn parses_complete_host_identity() {
        let identity = parse_host_identity("main\t$1\t@42\t%94").unwrap();

        assert_eq!(identity.session_name, "main");
        assert_eq!(identity.session_id, "$1");
        assert_eq!(identity.window_id, "@42");
        assert_eq!(identity.pane_id, "%94");
    }

    #[test]
    fn rejects_incomplete_host_identity() {
        assert!(parse_host_identity("main\t$1\t@42").is_none());
        assert!(parse_host_identity("main\t\t@42\t%94").is_none());
    }

    #[test]
    fn pane_kill_command_targets_captured_sidebar_pane() {
        assert_eq!(
            pane_kill_command("%12"),
            "sleep 0.05; tmux kill-pane -t '%12' 2>/dev/null || true"
        );
    }

    #[test]
    fn sole_pane_confirmation_requires_sidebar_identity() {
        assert!(sole_pane_is_sidebar("%12\n", "%12"));
        assert!(!sole_pane_is_sidebar("%12\n%13\n", "%12"));
        assert!(!sole_pane_is_sidebar("%13\n", "%12"));
        assert!(!sole_pane_is_sidebar("", "%12"));
    }

    #[test]
    fn own_sidebar_matches_captured_pane_id() {
        assert!(is_own_sidebar("%12", "%12"));
        assert!(!is_own_sidebar("%13", "%12"));
    }

    #[test]
    fn window_pane_query_finds_sidebar_and_first_target() {
        let output = "%7\t\n%8\tsidebar\n";

        assert_eq!(parse_window_panes(output), (Some("%8"), Some("%7")));
    }

    #[test]
    fn window_pane_query_handles_missing_role_field() {
        assert_eq!(parse_window_panes("%7\n"), (None, Some("%7")));
        assert_eq!(parse_window_panes(""), (None, None));
    }
}
