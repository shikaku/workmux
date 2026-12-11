use anyhow::{Context, Result, anyhow, bail};
use std::path::{Path, PathBuf};

use crate::cmd::Cmd;
use crate::config::MuxMode;

use super::WorktreeNotFound;
use super::branch::unset_branch_upstream_in;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WorktreeAttachment {
    Headless,
    Multiplexer,
    Legacy,
    Unknown,
}

impl WorktreeAttachment {
    pub fn manages_mux(self) -> bool {
        matches!(self, Self::Multiplexer | Self::Legacy)
    }
}

/// Check if a worktree already exists for a branch
#[allow(dead_code)]
pub fn worktree_exists(branch_name: &str) -> Result<bool> {
    worktree_exists_in(branch_name, None)
}

/// Check if a worktree already exists for a branch in a specific workdir
pub fn worktree_exists_in(branch_name: &str, workdir: Option<&Path>) -> Result<bool> {
    match get_worktree_path_in(branch_name, workdir) {
        Ok(_) => Ok(true),
        Err(e) => {
            // Check if this is a WorktreeNotFound error
            if e.is::<WorktreeNotFound>() {
                Ok(false)
            } else {
                Err(e)
            }
        }
    }
}

/// Create a new git worktree
#[allow(dead_code)]
pub fn create_worktree(
    worktree_path: &Path,
    branch_name: &str,
    create_branch: bool,
    base_branch: Option<&str>,
    track_upstream: bool,
) -> Result<()> {
    create_worktree_in(
        worktree_path,
        branch_name,
        create_branch,
        base_branch,
        track_upstream,
        None,
    )
}

/// Create a new git worktree from a specific workdir
pub fn create_worktree_in(
    worktree_path: &Path,
    branch_name: &str,
    create_branch: bool,
    base_branch: Option<&str>,
    track_upstream: bool,
    workdir: Option<&Path>,
) -> Result<()> {
    let path_str = worktree_path
        .to_str()
        .ok_or_else(|| anyhow!("Invalid worktree path"))?;

    let mut cmd = Cmd::new("git").arg("worktree").arg("add");
    if let Some(path) = workdir {
        cmd = cmd.workdir(path);
    }

    if create_branch {
        cmd = cmd.arg("-b").arg(branch_name).arg(path_str);
        if let Some(base) = base_branch {
            cmd = cmd.arg(base);
        }
    } else {
        cmd = cmd.arg(path_str).arg(branch_name);
    }

    cmd.run().context("Failed to create worktree")?;

    if create_branch && !track_upstream {
        unset_branch_upstream_in(branch_name, workdir)?;
    }

    Ok(())
}

/// Move a registered worktree to a new path using `git worktree move`.
///
/// Git updates the worktree admin dir's `gitdir` file and the worktree's
/// `.git` pointer. Note: the admin dir itself (`.git/worktrees/<basename>/`)
/// keeps its original basename; workmux does not rely on that path shape.
pub fn move_worktree(old_path: &Path, new_path: &Path) -> Result<()> {
    move_worktree_in(old_path, new_path, None)
}

/// `move_worktree` in the repository at `workdir`.
pub fn move_worktree_in(old_path: &Path, new_path: &Path, workdir: Option<&Path>) -> Result<()> {
    let old = old_path
        .to_str()
        .ok_or_else(|| anyhow!("Invalid old worktree path"))?;
    let new = new_path
        .to_str()
        .ok_or_else(|| anyhow!("Invalid new worktree path"))?;
    git_in(workdir)
        .args(&["worktree", "move", old, new])
        .run()
        .with_context(|| format!("Failed to move worktree {} -> {}", old, new))?;
    Ok(())
}

fn git_in(workdir: Option<&Path>) -> Cmd<'_> {
    match workdir {
        Some(path) => Cmd::new("git").workdir(path),
        None => Cmd::new("git"),
    }
}

/// The `workmux.worktree.<handle>.*` entries of git config, as key suffix and
/// value. A config that cannot be read is an error; a handle without entries
/// is not.
fn worktree_meta_entries(handle: &str, workdir: Option<&Path>) -> Result<Vec<(String, String)>> {
    let section = format!("workmux.worktree.{handle}.");
    // `--get-regexp` fails the same way for "nothing matches" and for a config
    // it cannot read; the whole list does not.
    let output = git_in(workdir)
        .args(&["config", "--local", "--list", "-z"])
        .run()
        .context("Failed to read worktree metadata")?;
    let output = String::from_utf8_lossy(&output.stdout);
    Ok(output
        .split('\0')
        .filter_map(|entry| {
            let (key, value) = entry.split_once('\n').unwrap_or((entry, ""));
            let suffix = key.strip_prefix(&section)?;
            // A longer handle that starts with this one and a dot.
            (!suffix.contains('.')).then(|| (suffix.to_string(), value.to_string()))
        })
        .collect())
}

/// Migrate all `workmux.worktree.<old_handle>.*` config entries to
/// `workmux.worktree.<new_handle>.*`, then remove the old section.
pub fn migrate_worktree_meta(old_handle: &str, new_handle: &str) -> Result<()> {
    migrate_worktree_meta_in(old_handle, new_handle, None)
}

/// `migrate_worktree_meta` in the repository at `workdir`. Running it again
/// after it stopped halfway finishes it.
pub fn migrate_worktree_meta_in(
    old_handle: &str,
    new_handle: &str,
    workdir: Option<&Path>,
) -> Result<()> {
    if old_handle == new_handle {
        return Ok(());
    }
    let entries = worktree_meta_entries(old_handle, workdir)?;
    if entries.is_empty() {
        return Ok(());
    }
    for (suffix, value) in &entries {
        let new_key = format!("workmux.worktree.{new_handle}.{suffix}");
        git_in(workdir)
            .args(&["config", "--local", &new_key, value])
            .run()
            .with_context(|| format!("Failed to set {}", new_key))?;
    }
    let old_section = format!("workmux.worktree.{old_handle}");
    git_in(workdir)
        .args(&["config", "--local", "--remove-section", &old_section])
        .run()
        .with_context(|| format!("Failed to remove the metadata of '{old_handle}'"))?;
    Ok(())
}

/// Whether git config holds any `workmux.worktree.<handle>.*` entry.
pub fn worktree_meta_present(handle: &str) -> bool {
    worktree_meta_present_in(handle, None)
}

/// `worktree_meta_present` in the repository at `workdir`.
pub fn worktree_meta_present_in(handle: &str, workdir: Option<&Path>) -> bool {
    worktree_meta_entries(handle, workdir).is_ok_and(|entries| !entries.is_empty())
}

/// Remove one `workmux.worktree.<handle>.<key>` entry. A missing one is fine.
pub fn unset_worktree_meta_in(handle: &str, key: &str, workdir: Option<&Path>) -> Result<()> {
    let key = format!("workmux.worktree.{handle}.{key}");
    git_in(workdir)
        .args(&["config", "--local", "--unset-all", &key])
        .run_as_check()
        .map(|_| ())
}

/// Why `git worktree move` would refuse to move the worktree at `path`, if it
/// would: a lock, or submodules.
pub fn worktree_move_blocker(path: &Path) -> Result<Option<String>> {
    worktree_move_blocker_in(path, None)
}

/// `worktree_move_blocker` in the repository at `workdir`. git may spell the
/// path differently (a symlink on the way), so paths are compared resolved;
/// a worktree git does not list is an error, not "no lock".
pub fn worktree_move_blocker_in(path: &Path, workdir: Option<&Path>) -> Result<Option<String>> {
    let output = git_in(workdir)
        .args(&["worktree", "list", "--porcelain"])
        .run_and_capture_stdout()?;
    let wanted = crate::util::canon_or_self(path);
    let mut listed = false;
    for block in output.trim().split("\n\n") {
        let mut lines = block.lines();
        let Some(registered) = lines.next().and_then(|line| line.strip_prefix("worktree ")) else {
            continue;
        };
        if crate::util::canon_or_self(Path::new(registered)) != wanted {
            continue;
        }
        listed = true;
        if let Some(line) = lines.find(|line| *line == "locked" || line.starts_with("locked ")) {
            let reason = line["locked".len()..].trim();
            return Ok(Some(if reason.is_empty() {
                "the worktree is locked".to_string()
            } else {
                format!("the worktree is locked: {reason}")
            }));
        }
    }
    if !listed {
        bail!("git does not list a worktree at '{}'", path.display());
    }
    let staged = Cmd::new("git")
        .workdir(path)
        .args(&["ls-files", "--stage"])
        .run_and_capture_stdout()?;
    if staged.lines().any(|line| line.starts_with("160000 ")) {
        return Ok(Some(
            "the worktree contains submodules, which git cannot move".to_string(),
        ));
    }
    Ok(None)
}

/// Locate a linked-worktree registration for an exact registered path.
pub fn linked_worktree_registration_in(
    worktree_path: &Path,
    git_common_dir: &Path,
) -> Result<Option<PathBuf>> {
    let registered = list_worktrees_in(Some(git_common_dir))?
        .into_iter()
        .any(|(path, _)| path == worktree_path);
    if !registered {
        return Ok(None);
    }

    let registrations_dir = git_common_dir.join("worktrees");
    let registrations_dir = registrations_dir
        .canonicalize()
        .context("Failed to resolve linked-worktree registrations directory")?;
    let expected_gitdir = worktree_path.join(".git");
    let mut matching = Vec::new();
    for entry in std::fs::read_dir(&registrations_dir)
        .context("Failed to inspect linked-worktree registrations")?
    {
        let entry = entry.context("Failed to inspect linked-worktree registration")?;
        let metadata = entry
            .file_type()
            .context("Failed to inspect linked-worktree registration type")?;
        if !metadata.is_dir() || metadata.is_symlink() {
            continue;
        }
        let admin_dir = entry
            .path()
            .canonicalize()
            .context("Failed to resolve linked-worktree registration")?;
        if admin_dir.parent() != Some(registrations_dir.as_path()) {
            continue;
        }
        // With `worktree.useRelativePaths` (which jj uses), the backlink is
        // relative to the admin directory.
        let backlink = match std::fs::read_to_string(admin_dir.join("gitdir")) {
            Ok(backlink) => crate::util::normalize_path(&admin_dir.join(backlink.trim())),
            Err(_) => continue,
        };
        if backlink == expected_gitdir {
            matching.push(admin_dir);
        }
    }

    match matching.len() {
        1 => Ok(matching.pop()),
        0 => Err(anyhow!(
            "Registered worktree '{}' has no matching admin directory",
            worktree_path.display()
        )),
        _ => Err(anyhow!(
            "Registered worktree '{}' has multiple admin directories",
            worktree_path.display()
        )),
    }
}

pub fn worktree_registration_exists_in(
    worktree_path: &Path,
    git_common_dir: &Path,
) -> Result<bool> {
    Ok(list_worktrees_in(Some(git_common_dir))?
        .into_iter()
        .any(|(path, _)| path == worktree_path))
}

/// Prune stale worktree metadata.
pub fn prune_worktrees_in(git_common_dir: &Path) -> Result<()> {
    Cmd::new("git")
        .workdir(git_common_dir)
        .args(&["worktree", "prune"])
        .run()
        .context("Failed to prune worktrees")?;
    Ok(())
}

/// Parse the output of `git worktree list --porcelain`
pub(super) fn parse_worktree_list_porcelain(output: &str) -> Result<Vec<(PathBuf, String)>> {
    Ok(parse_worktree_branches(output)
        .into_iter()
        .map(|(path, branch)| (path, branch.unwrap_or_else(|| "(detached)".to_string())))
        .collect())
}

/// Resolve the checked-out branch without conflating detached HEAD with a branch name.
/// Registration is used so this also works when the worktree directory is absent.
pub fn worktree_branch_in(worktree_path: &Path, workdir: &Path) -> Result<Option<String>> {
    let output = Cmd::new("git")
        .workdir(workdir)
        .args(&["worktree", "list", "--porcelain"])
        .run_and_capture_stdout()?;
    parse_worktree_branches(&output)
        .into_iter()
        .find(|(path, _)| path == worktree_path)
        .map(|(_, branch)| branch)
        .ok_or_else(|| anyhow!("Worktree '{}' is not registered", worktree_path.display()))
}

fn parse_worktree_branches(output: &str) -> Vec<(PathBuf, Option<String>)> {
    let mut worktrees = Vec::new();
    for block in output.trim().split("\n\n") {
        let mut path: Option<PathBuf> = None;
        let mut branch: Option<String> = None;
        let mut detached = false;

        for line in block.lines() {
            if let Some(p) = line.strip_prefix("worktree ") {
                path = Some(PathBuf::from(p));
            } else if let Some(b) = line.strip_prefix("branch refs/heads/") {
                branch = Some(b.to_string());
            } else if line.trim() == "detached" || line.starts_with("branch ") {
                // HEAD symbolically referencing something other than a local
                // branch (e.g. `refs/jj/root`) has no branch either.
                detached = true;
            }
        }

        if let Some(path) = path
            && (branch.is_some() || detached)
        {
            worktrees.push((path, branch));
        }
    }
    worktrees
}

/// Get the path to a worktree for a given branch
pub fn get_worktree_path(branch_name: &str) -> Result<PathBuf> {
    get_worktree_path_in(branch_name, None)
}

/// Get the path to a worktree for a given branch in a specific workdir
pub fn get_worktree_path_in(branch_name: &str, workdir: Option<&Path>) -> Result<PathBuf> {
    let worktrees = list_worktrees_in(workdir)?;

    for (path, branch) in worktrees {
        if branch == branch_name {
            return Ok(path);
        }
    }

    Err(WorktreeNotFound(branch_name.to_string()).into())
}

/// Find a worktree by handle (directory name) or branch name.
/// Tries handle first, then falls back to branch lookup.
/// Returns both the path and the branch name checked out in that worktree.
pub fn find_worktree(name: &str) -> Result<(PathBuf, String)> {
    find_worktree_in(name, None)
}

/// Find a worktree by handle or branch name in a specific workdir.
pub fn find_worktree_in(name: &str, workdir: Option<&Path>) -> Result<(PathBuf, String)> {
    let worktrees = list_worktrees_in(workdir)?;

    // First: try to match by handle (directory name)
    for (path, branch) in &worktrees {
        if let Some(dir_name) = path.file_name()
            && dir_name.to_string_lossy() == name
        {
            return Ok((path.clone(), branch.clone()));
        }
    }

    // Fallback: try to match by branch name
    for (path, branch) in worktrees {
        if branch == name {
            return Ok((path, branch));
        }
    }

    Err(WorktreeNotFound(name.to_string()).into())
}

/// List all worktrees with their branches
pub fn list_worktrees() -> Result<Vec<(PathBuf, String)>> {
    list_worktrees_in(None)
}

/// List all worktrees with their branches, optionally in a specific workdir
pub fn list_worktrees_in(workdir: Option<&Path>) -> Result<Vec<(PathBuf, String)>> {
    Ok(list_worktrees_with_main_in(workdir)?.worktrees)
}

/// Worktree rows and the primary entry, including a bare repository anchor.
pub struct WorktreeListing {
    pub main_path: PathBuf,
    pub worktrees: Vec<(PathBuf, String)>,
}

impl WorktreeListing {
    /// Canonical roots for assigning agents to their deepest containing worktree.
    pub fn canonical_paths(&self) -> Vec<PathBuf> {
        self.worktrees
            .iter()
            .map(|(path, _)| crate::util::canon_or_self(path))
            .collect()
    }
}

fn parse_worktree_listing(output: &str) -> Result<WorktreeListing> {
    let main_path = output
        .lines()
        .next()
        .and_then(|line| line.strip_prefix("worktree "))
        .map(PathBuf::from)
        .ok_or_else(|| anyhow!("No main repository entry in worktree list"))?;
    Ok(WorktreeListing {
        main_path,
        worktrees: parse_worktree_list_porcelain(output)?,
    })
}

/// List worktrees without losing the identity of the primary porcelain entry.
pub fn list_worktrees_with_main_in(workdir: Option<&Path>) -> Result<WorktreeListing> {
    let cmd = Cmd::new("git").args(&["worktree", "list", "--porcelain"]);
    let cmd = match workdir {
        Some(path) => cmd.workdir(path),
        None => cmd,
    };
    let list = cmd
        .run_and_capture_stdout()
        .context("Failed to list worktrees")?;
    let mut listing = parse_worktree_listing(&list)?;
    resolve_workspace_bookmarks(&listing.main_path, &mut listing.worktrees, workdir);
    Ok(listing)
}

/// Report the bookmark of each jj workspace in place of its detached HEAD.
fn resolve_workspace_bookmarks(
    main_path: &Path,
    worktrees: &mut [(PathBuf, String)],
    workdir: Option<&Path>,
) {
    if !worktrees.iter().any(|(_, branch)| branch == "(detached)") {
        return;
    }
    let bookmarks = get_all_worktree_meta_key_in(workdir, crate::jj::BOOKMARK_META_KEY);
    for (path, branch) in worktrees.iter_mut() {
        if branch == "(detached)"
            && path != main_path
            && let Some(bookmark) = path
                .file_name()
                .and_then(|name| bookmarks.get(name.to_string_lossy().as_ref()))
        {
            *branch = bookmark.clone();
        }
    }
}

/// Store per-worktree metadata in git config.
#[allow(dead_code)]
pub fn set_worktree_meta(handle: &str, key: &str, value: &str) -> Result<()> {
    set_worktree_meta_in(handle, key, value, None)
}

/// Store per-worktree metadata in git config in a specific workdir.
pub fn set_worktree_meta_in(
    handle: &str,
    key: &str,
    value: &str,
    workdir: Option<&Path>,
) -> Result<()> {
    let config_key = format!("workmux.worktree.{}.{}", handle, key);
    let cmd = Cmd::new("git").args(&["config", "--local", &config_key, value]);
    let cmd = match workdir {
        Some(path) => cmd.workdir(path),
        None => cmd,
    };
    cmd.run()
        .with_context(|| format!("Failed to set worktree metadata {}.{}", handle, key))?;
    Ok(())
}

/// Retrieve per-worktree metadata from git config.
/// Returns None if the key doesn't exist.
#[allow(dead_code)]
pub fn get_worktree_meta(handle: &str, key: &str) -> Option<String> {
    get_worktree_meta_in(handle, key, None)
}

/// Retrieve per-worktree metadata from git config in a specific workdir.
pub fn get_worktree_meta_in(handle: &str, key: &str, workdir: Option<&Path>) -> Option<String> {
    let config_key = format!("workmux.worktree.{}.{}", handle, key);
    let cmd = Cmd::new("git").args(&["config", "--local", "--get", &config_key]);
    let cmd = match workdir {
        Some(path) => cmd.workdir(path),
        None => cmd,
    };
    cmd.run_and_capture_stdout().ok().filter(|s| !s.is_empty())
}

pub fn get_worktree_attachment(handle: &str) -> WorktreeAttachment {
    get_worktree_attachment_in(handle, None)
}

pub fn get_worktree_attachment_in(handle: &str, workdir: Option<&Path>) -> WorktreeAttachment {
    match get_worktree_meta_in(handle, "attachment", workdir).as_deref() {
        Some("headless") => WorktreeAttachment::Headless,
        Some("multiplexer") => WorktreeAttachment::Multiplexer,
        Some(_) => WorktreeAttachment::Unknown,
        None => WorktreeAttachment::Legacy,
    }
}

pub fn set_worktree_attachment_in(
    handle: &str,
    attachment: WorktreeAttachment,
    workdir: Option<&Path>,
) -> Result<()> {
    let value = match attachment {
        WorktreeAttachment::Headless => "headless",
        WorktreeAttachment::Multiplexer => "multiplexer",
        WorktreeAttachment::Legacy | WorktreeAttachment::Unknown => {
            return Err(anyhow!("Only explicit attachment state can be persisted"));
        }
    };
    set_worktree_meta_in(handle, "attachment", value, workdir)
}

pub fn get_worktree_window_token(handle: &str) -> Option<String> {
    get_worktree_meta_in(handle, "window-token", None)
}

pub fn get_worktree_window_token_in(handle: &str, workdir: Option<&Path>) -> Option<String> {
    get_worktree_meta_in(handle, "window-token", workdir)
}

pub fn ensure_worktree_window_token_in(handle: &str, workdir: Option<&Path>) -> Result<String> {
    if let Some(token) = get_worktree_window_token_in(handle, workdir) {
        return Ok(token);
    }

    let mut bytes = [0_u8; 16];
    getrandom::fill(&mut bytes).context("Failed to generate worktree window token")?;
    let token: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
    set_worktree_meta_in(handle, "window-token", &token, workdir)?;
    Ok(token)
}

pub fn get_worktree_target_window(handle: &str) -> Option<String> {
    get_worktree_target_window_in(handle, None)
}

pub fn get_worktree_target_window_in(handle: &str, workdir: Option<&Path>) -> Option<String> {
    get_worktree_meta_in(handle, "target-window", workdir)
}

pub fn get_worktree_target_session(handle: &str) -> Option<String> {
    get_worktree_target_session_in(handle, None)
}

pub fn get_worktree_target_session_in(handle: &str, workdir: Option<&Path>) -> Option<String> {
    get_worktree_meta_in(handle, "target-session", workdir)
}

pub fn get_worktree_window_session(handle: &str) -> Option<String> {
    get_worktree_window_session_in(handle, None)
}

pub fn get_worktree_window_session_in(handle: &str, workdir: Option<&Path>) -> Option<String> {
    get_worktree_meta_in(handle, "window-session", workdir)
}

/// Determine the tmux mode for a worktree from git metadata.
/// Returns None if no metadata is found (legacy worktree).
pub fn get_worktree_mode_opt(handle: &str) -> Option<MuxMode> {
    get_worktree_mode_opt_in(handle, None)
}

/// Determine the tmux mode for a worktree from git metadata in a specific workdir.
pub fn get_worktree_mode_opt_in(handle: &str, workdir: Option<&Path>) -> Option<MuxMode> {
    match get_worktree_meta_in(handle, "mode", workdir) {
        Some(mode) if mode == "session" => Some(MuxMode::Session),
        Some(mode) if mode == "window" => Some(MuxMode::Window),
        _ => None,
    }
}

/// Determine the tmux mode for a worktree from git metadata.
/// Falls back to Window mode if no metadata is found (backward compatibility).
pub fn get_worktree_mode(handle: &str) -> MuxMode {
    get_worktree_mode_opt(handle).unwrap_or(MuxMode::Window)
}

pub fn get_all_worktree_meta_key_in(
    workdir: Option<&Path>,
    key_name: &str,
) -> std::collections::HashMap<String, String> {
    let pattern = format!(r"^workmux\.worktree\..*\.{}$", regex::escape(key_name));
    let cmd = Cmd::new("git").args(&["config", "--local", "--get-regexp", &pattern]);
    let cmd = match workdir {
        Some(path) => cmd.workdir(path),
        None => cmd,
    };
    let output = cmd.run_and_capture_stdout().unwrap_or_default();

    let mut values = std::collections::HashMap::new();
    let suffix = format!(".{}", key_name);
    for line in output.lines() {
        let parts: Vec<&str> = line.splitn(2, ' ').collect();
        if parts.len() == 2 {
            let key = parts[0];
            let value = parts[1].trim();
            if let Some(rest) = key.strip_prefix("workmux.worktree.")
                && let Some(handle) = rest.strip_suffix(&suffix)
            {
                values.insert(handle.to_string(), value.to_string());
            }
        }
    }
    values
}

/// Batch-load all worktree modes, optionally in a specific workdir.
pub fn get_all_worktree_modes_in(
    workdir: Option<&Path>,
) -> std::collections::HashMap<String, MuxMode> {
    let cmd = Cmd::new("git").args(&[
        "config",
        "--local",
        "--get-regexp",
        r"^workmux\.worktree\..*\.mode$",
    ]);
    let cmd = match workdir {
        Some(path) => cmd.workdir(path),
        None => cmd,
    };
    let output = cmd.run_and_capture_stdout().unwrap_or_default();

    let mut modes = std::collections::HashMap::new();
    for line in output.lines() {
        // Format: "workmux.worktree.<handle>.mode <value>"
        let parts: Vec<&str> = line.splitn(2, ' ').collect();
        if parts.len() == 2 {
            let key = parts[0];
            let value = parts[1].trim();
            // Extract handle from "workmux.worktree.<handle>.mode"
            if let Some(rest) = key.strip_prefix("workmux.worktree.")
                && let Some(handle) = rest.strip_suffix(".mode")
            {
                let mode = if value == "session" {
                    MuxMode::Session
                } else {
                    MuxMode::Window
                };
                modes.insert(handle.to_string(), mode);
            }
        }
    }
    modes
}

/// Remove worktree metadata using an explicitly identified repository.
pub fn remove_worktree_meta_at(handle: &str, git_common_dir: &Path) -> Result<()> {
    let section = format!("workmux.worktree.{handle}");
    let key_pattern = format!(r"^{}\.", regex::escape(&section));
    let mut probe = super::unattended_git(Some(git_common_dir))?;
    let probe_output = probe
        .args([
            "config",
            "--local",
            "--name-only",
            "--get-regexp",
            &key_pattern,
        ])
        .output()
        .context("Failed to inspect Workmux metadata")?;
    if !probe_output.status.success() {
        if probe_output.status.code() == Some(1) {
            return Ok(());
        }
        return Err(anyhow!(
            "Failed to inspect Workmux metadata: {}",
            String::from_utf8_lossy(&probe_output.stderr).trim()
        ));
    }

    let mut remove = super::unattended_git(Some(git_common_dir))?;
    let remove_output = remove
        .args(["config", "--local", "--remove-section", &section])
        .output()
        .context("Failed to remove Workmux metadata")?;
    if !remove_output.status.success() {
        return Err(anyhow!(
            "Failed to remove Workmux metadata: {}",
            String::from_utf8_lossy(&remove_output.stderr).trim()
        ));
    }
    Ok(())
}

/// Main repository name and path used by agent selectors and status JSON.
pub fn project_identity(path: &Path) -> (Option<String>, Option<PathBuf>) {
    let Ok(root) = get_main_worktree_root_in(Some(path)) else {
        return (None, None);
    };
    let name = root
        .file_name()
        .map(|name| name.to_string_lossy().into_owned());
    (name, Some(root))
}

/// Get the main worktree root directory (not a linked worktree)
///
/// For bare repositories with linked worktrees, this returns the bare repo path.
/// For regular repositories, this returns the first worktree that exists on disk.
pub fn get_main_worktree_root() -> Result<PathBuf> {
    get_main_worktree_root_in(None)
}

/// Get the main worktree root directory from a specific workdir
pub fn get_main_worktree_root_in(workdir: Option<&Path>) -> Result<PathBuf> {
    main_worktree_info_in(workdir).map(|(path, _)| path)
}

/// Resolve the configuration `{project}` name without changing repository paths.
pub fn config_project_name_in(workdir: Option<&Path>) -> Result<String> {
    let (root, bare) = main_worktree_info_in(workdir)?;
    let directory = if bare {
        // Porcelain reports a bare `.git` directory as its parent. Naming must
        // inspect the actual directory so the parent's name is used verbatim.
        super::get_git_common_dir_in(workdir)?
    } else {
        root
    };
    config_project_name(&directory, bare)
}

fn config_project_name(directory: &Path, bare: bool) -> Result<String> {
    let name = directory
        .file_name()
        .ok_or_else(|| {
            anyhow!(
                "Could not determine project name from path: {}",
                directory.display()
            )
        })?
        .to_string_lossy();
    if bare && name.starts_with('.') {
        return directory
            .parent()
            .and_then(Path::file_name)
            .map(|name| name.to_string_lossy().into_owned())
            .ok_or_else(|| {
                anyhow!(
                    "Could not determine project name from parent of: {}",
                    directory.display()
                )
            });
    }
    Ok(if bare {
        name.strip_suffix(".git").unwrap_or(&name).to_string()
    } else {
        name.into_owned()
    })
}

fn main_worktree_info_in(workdir: Option<&Path>) -> Result<(PathBuf, bool)> {
    let cmd = Cmd::new("git").args(&["worktree", "list", "--porcelain"]);
    let cmd = match workdir {
        Some(path) => cmd.workdir(path),
        None => cmd,
    };
    let list_str = cmd
        .run_and_capture_stdout()
        .context("Failed to list worktrees while locating main worktree")?;

    // Check if this is a bare repo setup.
    // The first entry in `git worktree list` is always the main worktree or bare repo.
    // For bare repos, it looks like:
    //   worktree /path/to/.bare
    //   bare
    if let Some(first_block) = list_str.trim().split("\n\n").next() {
        let mut path: Option<PathBuf> = None;
        let mut is_bare = false;

        for line in first_block.lines() {
            if let Some(p) = line.strip_prefix("worktree ") {
                path = Some(PathBuf::from(p));
            } else if line.trim() == "bare" {
                is_bare = true;
            }
        }

        // If this is a bare repo, return its path immediately.
        // Git commands like `git worktree prune` work correctly from bare repo directories.
        if is_bare && let Some(p) = path {
            return Ok((p, true));
        }
    }

    // Not a bare repo - find the first worktree that exists on disk.
    // This handles edge cases where a worktree was deleted but not yet pruned.
    let worktrees = parse_worktree_list_porcelain(&list_str)?;

    for (path, _) in &worktrees {
        if path.exists() {
            return Ok((path.clone(), false));
        }
    }

    // Fallback: return the first worktree even if it doesn't exist
    if let Some((path, _)) = worktrees.first() {
        Ok((path.clone(), false))
    } else {
        Err(anyhow!("No main worktree found"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support;
    use std::path::PathBuf;
    use std::process::Command;

    #[test]
    fn config_project_names_preserve_regular_names_and_normalize_bare_names() {
        for (path, bare, expected) in [
            ("/repos/northwind", false, "northwind"),
            ("/repos/.northwind", false, ".northwind"),
            ("/repos/northwind.git", false, "northwind.git"),
            ("/repos/northwind", true, "northwind"),
            ("/repos/northwind/.bare", true, "northwind"),
            ("/repos/northwind/.anything", true, "northwind"),
            ("/repos/northwind/.git", true, "northwind"),
            ("/repos/northwind.git", true, "northwind"),
            ("/repos/northwind.git.git", true, "northwind.git"),
            ("/repos/northwind.git/.git", true, "northwind.git"),
            ("/repos/.northwind/.git", true, ".northwind"),
        ] {
            assert_eq!(
                config_project_name(Path::new(path), bare).unwrap(),
                expected,
                "{path}"
            );
        }
        assert!(config_project_name(Path::new("/"), false).is_err());
        assert!(config_project_name(Path::new("/.bare"), true).is_err());
    }

    #[test]
    fn listing_preserves_bare_anchor_when_first_linked_worktree_changes() {
        for first in ["branch-1", "branch-2"] {
            let output = format!(
                "worktree /project\nbare\n\nworktree /project/worktrees/{first}\nHEAD abc\nbranch refs/heads/{first}\n\nworktree /project/worktrees/dev\nHEAD abc\nbranch refs/heads/dev\n"
            );
            let listing = parse_worktree_listing(&output).unwrap();
            assert_eq!(listing.main_path, PathBuf::from("/project"));
            assert_eq!(listing.worktrees.len(), 2);
            assert!(
                listing
                    .worktrees
                    .iter()
                    .all(|(path, _)| *path != listing.main_path)
            );
        }
    }

    #[test]
    fn worktree_branches_distinguish_detached_head_from_named_branch() {
        let branches = parse_worktree_branches(
            "worktree /detached\nHEAD abc\ndetached\n\nworktree /named\nHEAD abc\nbranch refs/heads/(detached)\n",
        );
        assert_eq!(
            branches,
            vec![
                (PathBuf::from("/detached"), None),
                (PathBuf::from("/named"), Some("(detached)".to_string())),
            ]
        );
    }

    #[test]
    fn listing_preserves_primary_checkout_even_if_its_path_is_missing() {
        let listing = parse_worktree_listing(
            "worktree /missing-primary\nHEAD abc\nbranch refs/heads/feature\n\nworktree /linked\nHEAD abc\nbranch refs/heads/main\n\nworktree /detached\nHEAD abc\ndetached\n",
        ).unwrap();
        assert_eq!(listing.main_path, PathBuf::from("/missing-primary"));
        assert_eq!(listing.worktrees[0].1, "feature");
        assert_eq!(listing.worktrees[1].1, "main");
        assert_eq!(listing.worktrees[2].1, "(detached)");
    }

    #[test]
    fn listing_treats_non_branch_symbolic_head_as_detached() {
        let listing = parse_worktree_listing(
            "worktree /repo\nHEAD 0000000000000000000000000000000000000000\nbranch refs/jj/root\n",
        )
        .unwrap();
        assert_eq!(listing.main_path, PathBuf::from("/repo"));
        assert_eq!(
            listing.worktrees,
            vec![(PathBuf::from("/repo"), "(detached)".to_string())]
        );
    }

    #[test]
    fn create_worktree_in_uses_explicit_repo_not_process_cwd() {
        const TEST_NAME: &str =
            "git::worktree::tests::create_worktree_in_uses_explicit_repo_not_process_cwd";
        if !test_support::is_isolated_child(TEST_NAME) {
            let temp = tempfile::tempdir().unwrap();
            let repo_a = temp.path().join("repo-a");
            let repo_b = temp.path().join("repo-b");
            std::fs::create_dir_all(&repo_a).unwrap();
            std::fs::create_dir_all(&repo_b).unwrap();
            test_support::init_repo(&repo_a);
            test_support::init_repo(&repo_b);

            test_support::run_isolated_test(TEST_NAME, &repo_a, &[("WM_TEST_TEMP", temp.path())]);
            return;
        }

        println!("{}", test_support::ISOLATED_TEST_CANARY);
        let temp = std::env::var_os("WM_TEST_TEMP").map(PathBuf::from).unwrap();
        let repo_a = temp.join("repo-a");
        let repo_b = temp.join("repo-b");
        assert_eq!(
            std::env::current_dir().unwrap(),
            repo_a.canonicalize().unwrap()
        );

        let worktree_path = temp.join("repo-b__worktrees").join("feature");
        create_worktree_in(
            &worktree_path,
            "feature",
            true,
            Some("main"),
            false,
            Some(&repo_b),
        )
        .unwrap();
        set_worktree_meta_in("feature", "mode", "window", Some(&repo_b)).unwrap();

        let repo_b_worktrees = Command::new("git")
            .current_dir(&repo_b)
            .args(["worktree", "list", "--porcelain"])
            .output()
            .unwrap();
        assert!(repo_b_worktrees.status.success());
        let repo_b_list = String::from_utf8(repo_b_worktrees.stdout).unwrap();
        assert!(repo_b_list.contains("branch refs/heads/feature"));
        assert_eq!(
            get_worktree_meta_in("feature", "mode", Some(&repo_b)).as_deref(),
            Some("window")
        );

        let repo_a_has_branch = Command::new("git")
            .current_dir(&repo_a)
            .args(["rev-parse", "--verify", "--quiet", "feature"])
            .status()
            .unwrap()
            .success();
        assert!(!repo_a_has_branch);
    }
}
