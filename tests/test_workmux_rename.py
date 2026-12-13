import json
import shlex
import shutil
import subprocess
from pathlib import Path

import pytest

from .conftest import (
    DEFAULT_WINDOW_PREFIX,
    MuxEnvironment,
    TmuxEnvironment,
    get_window_name,
    get_worktree_path,
    run_workmux_add,
    run_workmux_command,
    write_workmux_config,
)


def _git(repo: Path, *args: str) -> str:
    out = subprocess.run(
        ["git", *args], cwd=str(repo), capture_output=True, text=True, check=True
    )
    return out.stdout.strip()


def test_rename_renames_worktree_dir_and_tmux_window(
    mux_server: MuxEnvironment, workmux_exe_path: Path, mux_repo_path: Path
):
    """Basic rename: worktree directory and tmux window are renamed, branch untouched."""
    env = mux_server
    branch = "feature-old"
    old_handle = branch
    new_handle = "feature-new"

    write_workmux_config(mux_repo_path)
    run_workmux_add(env, workmux_exe_path, mux_repo_path, branch)

    # Sanity: old dir + old window exist.
    old_path = get_worktree_path(mux_repo_path, old_handle)
    new_path = old_path.parent / new_handle
    assert old_path.exists()
    assert get_window_name(old_handle) in env.list_windows()
    assert new_handle not in [p.name for p in old_path.parent.iterdir()]

    run_workmux_command(
        env, workmux_exe_path, mux_repo_path, f"rename {old_handle} {new_handle}"
    )

    # Worktree dir renamed.
    assert not old_path.exists()
    assert new_path.exists()

    # tmux window renamed.
    windows = env.list_windows()
    assert get_window_name(old_handle) not in windows
    assert f"{DEFAULT_WINDOW_PREFIX}{new_handle}" in windows

    # Branch unchanged (we didn't pass --branch).
    branches = _git(mux_repo_path, "branch", "--list")
    assert branch in branches
    assert new_handle not in branches.replace(branch, "")


def test_rename_with_branch_also_renames_branch(
    mux_server: MuxEnvironment, workmux_exe_path: Path, mux_repo_path: Path
):
    """`--branch` also renames the underlying git branch."""
    env = mux_server
    branch = "feature-rename-branch"
    new_handle = "feature-shiny"

    write_workmux_config(mux_repo_path)
    run_workmux_add(env, workmux_exe_path, mux_repo_path, branch)

    run_workmux_command(
        env,
        workmux_exe_path,
        mux_repo_path,
        f"rename {branch} {new_handle} --branch",
    )

    branches = _git(mux_repo_path, "branch", "--list")
    assert branch not in branches.split()
    assert new_handle in branches

    # The worktree path checkout is the new branch.
    checkout = _git(
        mux_repo_path.parent / f"{mux_repo_path.name}__worktrees" / new_handle,
        "rev-parse",
        "--abbrev-ref",
        "HEAD",
    )
    assert checkout == new_handle


def test_rename_rejects_existing_target_path(
    mux_server: MuxEnvironment, workmux_exe_path: Path, mux_repo_path: Path
):
    """Rename fails when the new path already belongs to another worktree."""
    env = mux_server

    write_workmux_config(mux_repo_path)
    run_workmux_add(env, workmux_exe_path, mux_repo_path, "feat-a")
    run_workmux_add(env, workmux_exe_path, mux_repo_path, "feat-b")

    result = run_workmux_command(
        env,
        workmux_exe_path,
        mux_repo_path,
        "rename feat-a feat-b",
        expect_fail=True,
    )
    assert "already exists" in result.stderr or "already exists" in result.stdout


def test_rename_rejects_main_worktree(
    mux_server: MuxEnvironment, workmux_exe_path: Path, mux_repo_path: Path
):
    """Rename fails when trying to rename the main worktree."""
    env = mux_server

    write_workmux_config(mux_repo_path)
    # mux_repo_path is the main worktree; its handle is the dir basename.
    main_handle = mux_repo_path.name

    result = run_workmux_command(
        env,
        workmux_exe_path,
        mux_repo_path,
        f"rename {main_handle} whatever",
        expect_fail=True,
    )
    # Could fail with either "main worktree" or "not found" depending on
    # how the main worktree is registered vs lookup.
    stderr = result.stderr + result.stdout
    assert "main worktree" in stderr or "not found" in stderr


def test_rename_preserves_uncommitted_changes(
    mux_server: MuxEnvironment, workmux_exe_path: Path, mux_repo_path: Path
):
    """Rename is non-destructive: uncommitted changes survive the rename."""
    env = mux_server
    branch = "feature-dirty"
    new_handle = "feature-dirty-renamed"

    write_workmux_config(mux_repo_path)
    run_workmux_add(env, workmux_exe_path, mux_repo_path, branch)

    old_path = get_worktree_path(mux_repo_path, branch)
    dirty_file = old_path / "dirty.txt"
    dirty_file.write_text("work in progress")

    run_workmux_command(
        env, workmux_exe_path, mux_repo_path, f"rename {branch} {new_handle}"
    )

    new_path = old_path.parent / new_handle
    moved_dirty = new_path / "dirty.txt"
    assert moved_dirty.exists()
    assert moved_dirty.read_text() == "work in progress"


def test_rename_accepts_branch_name_as_target(
    mux_server: MuxEnvironment, workmux_exe_path: Path, mux_repo_path: Path
):
    """Rename accepts either the handle or the branch as the source target.

    When the user passes a branch that differs from the handle (e.g. because
    of `worktree_prefix` or slugification), the workflow must still derive
    the true handle from the worktree directory basename so per-handle
    state migrates correctly.
    """
    env = mux_server
    branch = "feature/with-slash"
    # With default naming (Full), handle slugifies to "feature-with-slash".
    old_handle = "feature-with-slash"
    new_handle = "feature-renamed"

    write_workmux_config(mux_repo_path)
    run_workmux_add(env, workmux_exe_path, mux_repo_path, branch)

    # Verify the handle-keyed metadata exists before rename.
    old_mode = _git(
        mux_repo_path,
        "config",
        "--local",
        "--get",
        f"workmux.worktree.{old_handle}.mode",
    )
    assert old_mode in ("window", "session")

    # Pass the BRANCH name (not the handle) as the rename target.
    run_workmux_command(
        env, workmux_exe_path, mux_repo_path, f"rename {branch} {new_handle}"
    )

    # Metadata should have migrated to the new handle-keyed section.
    new_mode = _git(
        mux_repo_path,
        "config",
        "--local",
        "--get",
        f"workmux.worktree.{new_handle}.mode",
    )
    assert new_mode == old_mode

    # Old metadata section is gone.
    probe = subprocess.run(
        [
            "git",
            "config",
            "--local",
            "--get",
            f"workmux.worktree.{old_handle}.mode",
        ],
        cwd=str(mux_repo_path),
        capture_output=True,
        text=True,
    )
    assert probe.returncode != 0


def test_rename_migrates_worktree_metadata(
    mux_server: MuxEnvironment, workmux_exe_path: Path, mux_repo_path: Path
):
    """`workmux.worktree.<old>.mode` migrates to `workmux.worktree.<new>.mode`."""
    env = mux_server
    branch = "feature-meta"
    new_handle = "feature-meta-new"

    write_workmux_config(mux_repo_path)
    run_workmux_add(env, workmux_exe_path, mux_repo_path, branch)

    # Old metadata should exist.
    old_mode = _git(
        mux_repo_path,
        "config",
        "--local",
        "--get",
        f"workmux.worktree.{branch}.mode",
    )
    assert old_mode in ("window", "session")

    run_workmux_command(
        env, workmux_exe_path, mux_repo_path, f"rename {branch} {new_handle}"
    )

    # New metadata exists, old metadata is gone.
    new_mode = _git(
        mux_repo_path,
        "config",
        "--local",
        "--get",
        f"workmux.worktree.{new_handle}.mode",
    )
    assert new_mode == old_mode

    # Old key should no longer exist (git config exits 1 if unset).
    probe = subprocess.run(
        [
            "git",
            "config",
            "--local",
            "--get",
            f"workmux.worktree.{branch}.mode",
        ],
        cwd=str(mux_repo_path),
        capture_output=True,
        text=True,
    )
    assert probe.returncode != 0, "Old worktree metadata key should be removed"


# --- Fixes: windows by token, branch before the move, finishing a rename ---


def _require_tmux(env: MuxEnvironment) -> TmuxEnvironment:
    if isinstance(env, TmuxEnvironment):
        return env
    pytest.skip("windows are found by token on tmux only")


def _windows(env: TmuxEnvironment) -> dict[str, str]:
    """Window name by id, in every session."""
    out = env.tmux(["list-windows", "-a", "-F", "#{window_id} #{window_name}"]).stdout
    return dict(line.split(" ", 1) for line in out.splitlines() if line)


def _rename(env, exe, repo, args: str, expect_fail: bool = False, **kwargs):
    return run_workmux_command(
        env, exe, repo, f"rename {args}", expect_fail=expect_fail, **kwargs
    )


def test_rename_leaves_the_window_of_a_similarly_named_worktree(
    mux_server: MuxEnvironment, workmux_exe_path: Path, mux_repo_path: Path
):
    """Renaming `foo` keeps the window of worktree `foo-2`, `wm-foo-2`."""
    env = _require_tmux(mux_server)
    write_workmux_config(mux_repo_path)
    run_workmux_add(env, workmux_exe_path, mux_repo_path, "foo")
    run_workmux_add(env, workmux_exe_path, mux_repo_path, "foo-2")

    _rename(env, workmux_exe_path, mux_repo_path, "foo bar")

    names = set(_windows(env).values())
    assert get_window_name("bar") in names
    assert get_window_name("foo-2") in names
    assert get_window_name("bar-2") not in names


def test_rename_finds_a_window_in_another_session(
    mux_server: MuxEnvironment, workmux_exe_path: Path, mux_repo_path: Path
):
    env = _require_tmux(mux_server)
    write_workmux_config(mux_repo_path)
    env.new_session("other")
    run_workmux_command(
        env, workmux_exe_path, mux_repo_path, "add baz -b --parent-session other"
    )

    _rename(env, workmux_exe_path, mux_repo_path, "baz qux")

    assert get_window_name("qux") in env.list_windows_in_session("other")


def test_rename_from_run_shell_with_several_sessions(
    mux_server: MuxEnvironment, workmux_exe_path: Path, mux_repo_path: Path
):
    """A tmux key binding runs commands without TMUX_PANE, and tmux then takes
    the newest session for the current one; the window must still be found."""
    env = _require_tmux(mux_server)
    write_workmux_config(mux_repo_path)
    run_workmux_add(env, workmux_exe_path, mux_repo_path, "r1")
    env.new_session("newest")

    out = env.tmp_path / "run-shell.out"
    script = env.tmp_path / "run-shell.sh"
    script.write_text(
        f"cd {shlex.quote(str(mux_repo_path))}\n"
        f"{shlex.quote(str(workmux_exe_path))} rename r1 r2 > {shlex.quote(str(out))} 2>&1\n"
        f"echo exit=$? >> {shlex.quote(str(out))}\n"
    )
    env.tmux(["run-shell", "-t", "test:", f"/bin/sh {shlex.quote(str(script))}"])

    assert "exit=0" in out.read_text(), out.read_text()
    names = set(_windows(env).values())
    assert get_window_name("r2") in names
    assert get_window_name("r1") not in names


def test_rename_refuses_a_branch_whose_namespace_is_taken(
    mux_server: MuxEnvironment, workmux_exe_path: Path, mux_repo_path: Path
):
    """`x/y` keeps a branch `x` from being created: refused before the move."""
    env = mux_server
    write_workmux_config(mux_repo_path)
    run_workmux_add(env, workmux_exe_path, mux_repo_path, "d3")
    _git(mux_repo_path, "branch", "x/y")

    result = _rename(
        env, workmux_exe_path, mux_repo_path, "d3 x --branch", expect_fail=True
    )

    assert result.exit_code == 1
    assert "'x/y' exists" in result.stderr
    assert get_worktree_path(mux_repo_path, "d3").exists()
    assert _git(mux_repo_path, "branch", "--list", "d3")


def test_rename_branch_is_not_blocked_by_a_tag(
    mux_server: MuxEnvironment, workmux_exe_path: Path, mux_repo_path: Path
):
    env = mux_server
    write_workmux_config(mux_repo_path)
    run_workmux_add(env, workmux_exe_path, mux_repo_path, "d4")
    _git(mux_repo_path, "tag", "tg")

    _rename(env, workmux_exe_path, mux_repo_path, "d4 tg --branch")

    assert _git(mux_repo_path, "branch", "--list", "tg")


def test_rename_to_the_worktrees_own_branch_name(
    mux_server: MuxEnvironment, workmux_exe_path: Path, mux_repo_path: Path
):
    """`feat-auth` on branch `auth` may become `auth`: the worktree found by
    that branch is the one being renamed."""
    env = mux_server
    write_workmux_config(mux_repo_path)
    run_workmux_command(
        env, workmux_exe_path, mux_repo_path, "add auth --name feat-auth"
    )

    _rename(env, workmux_exe_path, mux_repo_path, "feat-auth auth")

    assert (
        get_worktree_path(mux_repo_path, "feat-auth").parent.joinpath("auth").exists()
    )


def test_rename_takes_the_branch_back_when_the_move_fails(
    mux_server: MuxEnvironment, workmux_exe_path: Path, mux_repo_path: Path
):
    env = mux_server
    write_workmux_config(mux_repo_path)
    run_workmux_add(env, workmux_exe_path, mux_repo_path, "l1")
    parent = get_worktree_path(mux_repo_path, "l1").parent

    parent.chmod(0o555)
    try:
        result = _rename(
            env, workmux_exe_path, mux_repo_path, "l1 l2 --branch", expect_fail=True
        )
    finally:
        parent.chmod(0o755)

    assert result.exit_code == 1
    assert "Nothing was renamed" in result.stderr
    assert _git(mux_repo_path, "branch", "--list", "l1")
    assert not _git(mux_repo_path, "branch", "--list", "l2")
    assert _git(mux_repo_path, "config", "--local", "--get", "workmux.worktree.l1.mode")
    probe = subprocess.run(
        ["git", "config", "--local", "--get-regexp", r"^workmux\.worktree\.l2\."],
        cwd=str(mux_repo_path),
        capture_output=True,
        check=False,
    )
    assert probe.returncode != 0


def test_rename_dry_run_reports_without_changing(
    mux_server: MuxEnvironment, workmux_exe_path: Path, mux_repo_path: Path
):
    env = _require_tmux(mux_server)
    write_workmux_config(mux_repo_path)
    run_workmux_add(env, workmux_exe_path, mux_repo_path, "dr")

    result = _rename(
        env, workmux_exe_path, mux_repo_path, "dr feat/Dry_Run -b --dry-run --json"
    )

    plan = json.loads(result.stdout)
    assert plan["old"]["handle"] == "dr"
    assert plan["new"]["handle"] == "feat-dry-run"
    assert plan["new"]["branch"] == "feat/Dry_Run"
    assert plan["new"]["path"].endswith("/feat-dry-run")
    assert plan["resumed"] is False
    assert plan["problems"] == []
    [window] = plan["mux"]["windows"]
    assert window["name"] == get_window_name("dr")
    assert window["new_name"] == get_window_name("feat-dry-run")
    assert get_worktree_path(mux_repo_path, "dr").exists()
    assert get_window_name("dr") in _windows(env).values()


def test_rename_dry_run_lists_problems_and_fails(
    mux_server: MuxEnvironment, workmux_exe_path: Path, mux_repo_path: Path
):
    env = mux_server
    write_workmux_config(mux_repo_path)
    run_workmux_add(env, workmux_exe_path, mux_repo_path, "pa")
    run_workmux_add(env, workmux_exe_path, mux_repo_path, "pb")

    result = _rename(
        env,
        workmux_exe_path,
        mux_repo_path,
        "pa pb --dry-run --json",
        expect_fail=True,
    )

    assert result.exit_code == 1
    assert any("already exists" in p for p in json.loads(result.stdout)["problems"])


def test_rename_finishes_after_a_failed_hook(
    mux_server: MuxEnvironment, workmux_exe_path: Path, mux_repo_path: Path
):
    """A failed post_rename hook exits 10; the same rename run again runs the
    hooks again and succeeds."""
    env = mux_server
    log = env.tmp_path / "hook.log"
    fail = env.tmp_path / "hook-fail"
    write_workmux_config(
        mux_repo_path,
        post_rename=[
            (
                'echo "$WM_OLD_HANDLE $WM_HANDLE $WM_OLD_BRANCH $WM_BRANCH '
                f'$WM_OLD_WORKTREE_PATH $WM_WORKTREE_PATH" >> {shlex.quote(str(log))}'
            ),
            f"test ! -e {shlex.quote(str(fail))}",
        ],
    )
    run_workmux_add(env, workmux_exe_path, mux_repo_path, "h1")
    old_path = get_worktree_path(mux_repo_path, "h1").resolve()
    fail.touch()

    result = _rename(
        env, workmux_exe_path, mux_repo_path, "h1 h2 -b --json", expect_fail=True
    )

    assert result.exit_code == 10
    assert "rename_incomplete" in result.stderr
    steps = json.loads(result.stdout)["steps"]
    assert steps["worktree"]["status"] == "done"
    assert steps["branch"]["status"] == "done"
    assert steps["hook"]["status"] == "failed"

    fail.unlink()
    result = _rename(env, workmux_exe_path, mux_repo_path, "h1 h2 -b --json")

    report = json.loads(result.stdout)
    assert report["resumed"] is True
    assert report["steps"]["worktree"]["status"] == "already"
    assert report["steps"]["branch"]["status"] == "already"
    assert report["steps"]["hook"]["status"] == "done"
    new_path = old_path.parent / "h2"
    expected = f"h1 h2 h1 h2 {old_path} {new_path}"
    assert log.read_text().splitlines() == [expected, expected]


def test_rename_finishes_the_window_when_tmux_was_unreachable(
    mux_server: MuxEnvironment, workmux_exe_path: Path, mux_repo_path: Path
):
    env = _require_tmux(mux_server)
    write_workmux_config(mux_repo_path)
    run_workmux_add(env, workmux_exe_path, mux_repo_path, "u1")

    _rename(
        env,
        workmux_exe_path,
        mux_repo_path,
        "u1 u2",
        pre_run_env={"TMUX": f"{env.tmp_path}/no-such-socket,1,0"},
    )
    assert get_window_name("u1") in _windows(env).values()

    result = _rename(env, workmux_exe_path, mux_repo_path, "u1 u2")

    assert "Finishing the rename" in result.stdout
    names = set(_windows(env).values())
    assert get_window_name("u2") in names
    assert get_window_name("u1") not in names


def test_rename_does_not_take_an_unrelated_worktree_for_a_finished_one(
    mux_server: MuxEnvironment, workmux_exe_path: Path, mux_repo_path: Path
):
    """`rename gone existing`: `existing` was never called `gone`."""
    env = mux_server
    write_workmux_config(mux_repo_path)
    run_workmux_add(env, workmux_exe_path, mux_repo_path, "existing")

    result = _rename(
        env, workmux_exe_path, mux_repo_path, "gone existing -b", expect_fail=True
    )

    assert "not found" in result.stderr


def test_rename_refuses_a_window_name_taken_in_the_same_session_only(
    mux_server: MuxEnvironment, workmux_exe_path: Path, mux_repo_path: Path
):
    env = _require_tmux(mux_server)
    write_workmux_config(mux_repo_path)
    run_workmux_add(env, workmux_exe_path, mux_repo_path, "c1")
    session = env.tmux(
        ["display-message", "-p", "-t", get_window_name("c1"), "#{session_name}"]
    ).stdout.strip()
    env.tmux(["new-window", "-d", "-t", f"{session}:", "-n", get_window_name("c2")])
    env.new_session("elsewhere")
    env.tmux(["new-window", "-d", "-t", "elsewhere:", "-n", get_window_name("c3")])

    result = _rename(env, workmux_exe_path, mux_repo_path, "c1 c2", expect_fail=True)
    assert f"tmux window '{get_window_name('c2')}' already exists" in result.stderr

    _rename(env, workmux_exe_path, mux_repo_path, "c1 c3")
    assert get_window_name("c3") in env.list_windows_in_session(session)


PLAN_KEYS = {"old", "new", "resumed", "mux", "problems"}
REPORT_KEYS = PLAN_KEYS | {"steps", "tmux_renamed", "agents_migrated"}
STEP_KEYS = {"branch", "worktree", "mux", "agent_state", "hook"}


def test_rename_json_has_the_documented_shape(
    mux_server: MuxEnvironment, workmux_exe_path: Path, mux_repo_path: Path
):
    """What a script reads: the keys of the plan and of the report, which the
    stack rename's output repeats for the member that was named."""
    env = _require_tmux(mux_server)
    write_workmux_config(mux_repo_path)
    run_workmux_add(env, workmux_exe_path, mux_repo_path, "js")

    plan = json.loads(
        _rename(
            env, workmux_exe_path, mux_repo_path, "js jt -b --dry-run --json"
        ).stdout
    )
    report = json.loads(
        _rename(env, workmux_exe_path, mux_repo_path, "js jt -b --json").stdout
    )

    assert set(plan) == PLAN_KEYS
    assert set(report) == REPORT_KEYS
    for side in (plan["old"], plan["new"], report["old"], report["new"]):
        assert set(side) == {"handle", "path", "branch"}
    assert set(report["steps"]) == STEP_KEYS
    assert report["mux"]["mode"] == "window"
    [window] = report["mux"]["windows"]
    assert set(window) == {"id", "session", "name", "new_name"}
    assert report["steps"]["worktree"] == {"status": "done"}
    assert report["tmux_renamed"] == 1


def _session_of(env: TmuxEnvironment, window: str) -> str:
    return env.tmux(
        ["display-message", "-p", "-t", window, "#{session_name}"]
    ).stdout.strip()


def _drop_token(env: TmuxEnvironment, window_id: str) -> None:
    for option in ("@workmux_token", "@workmux_primary"):
        env.tmux(["set-option", "-wu", "-t", window_id, option])


def test_rename_takes_a_name_as_taken_in_the_windows_own_session(
    mux_server: MuxEnvironment, workmux_exe_path: Path, mux_repo_path: Path
):
    """A worktree with windows in two sessions: a name taken in one of them
    does not block the window in the other."""
    env = _require_tmux(mux_server)
    write_workmux_config(mux_repo_path)
    run_workmux_add(env, workmux_exe_path, mux_repo_path, "s1")
    run_workmux_command(env, workmux_exe_path, mux_repo_path, "open s1 --new")
    env.new_session("elsewhere")
    [second] = [
        window_id
        for window_id, name in _windows(env).items()
        if name == get_window_name("s1-2")
    ]
    env.tmux(["move-window", "-d", "-s", second, "-t", "elsewhere:9"])
    env.tmux(["new-window", "-d", "-t", "elsewhere:", "-n", get_window_name("s2")])

    _rename(env, workmux_exe_path, mux_repo_path, "s1 s2")

    elsewhere = env.list_windows_in_session("elsewhere")
    assert get_window_name("s2-2") in elsewhere
    assert get_window_name("s1-2") not in _windows(env).values()


def test_rename_takes_over_a_window_left_without_a_token(
    mux_server: MuxEnvironment, workmux_exe_path: Path, mux_repo_path: Path
):
    """One window of the worktree is marked and one is not, as after a run
    that marked the first and failed on the second: both are renamed."""
    env = _require_tmux(mux_server)
    write_workmux_config(mux_repo_path)
    run_workmux_add(env, workmux_exe_path, mux_repo_path, "l1")
    run_workmux_command(env, workmux_exe_path, mux_repo_path, "open l1 --new")
    [second] = [
        window_id
        for window_id, name in _windows(env).items()
        if name == get_window_name("l1-2")
    ]
    _drop_token(env, second)

    _rename(env, workmux_exe_path, mux_repo_path, "l1 l2")

    names = set(_windows(env).values())
    assert {get_window_name("l2"), get_window_name("l2-2")} <= names
    assert get_window_name("l1-2") not in names


def test_rename_refuses_two_unmarked_windows_of_one_name(
    mux_server: MuxEnvironment, workmux_exe_path: Path, mux_repo_path: Path
):
    """Two windows without a token go by the worktree's name: which one is
    its own cannot be told, and saying nothing renamed neither."""
    env = _require_tmux(mux_server)
    write_workmux_config(mux_repo_path)
    run_workmux_add(env, workmux_exe_path, mux_repo_path, "a1")
    path = get_worktree_path(mux_repo_path, "a1")
    for window_id in _windows(env):
        _drop_token(env, window_id)
    _git(mux_repo_path, "config", "--unset", "workmux.worktree.a1.window-token")
    env.new_session("elsewhere")
    env.tmux(
        [
            "new-window",
            "-d",
            "-t",
            "elsewhere:",
            "-n",
            get_window_name("a1"),
            "-c",
            str(path),
        ]
    )

    result = _rename(env, workmux_exe_path, mux_repo_path, "a1 a2", expect_fail=True)

    assert result.exit_code == 1
    assert f"several tmux windows are called '{get_window_name('a1')}'" in result.stderr
    assert path.exists()


def test_rename_json_tells_why_it_was_refused(
    mux_server: MuxEnvironment, workmux_exe_path: Path, mux_repo_path: Path
):
    """Without --dry-run too: a script reads the problems from stdout."""
    env = mux_server
    write_workmux_config(mux_repo_path)
    run_workmux_add(env, workmux_exe_path, mux_repo_path, "ja")
    run_workmux_add(env, workmux_exe_path, mux_repo_path, "jb")

    result = _rename(
        env, workmux_exe_path, mux_repo_path, "ja jb --json", expect_fail=True
    )

    assert result.exit_code == 1
    plan = json.loads(result.stdout)
    assert set(plan) == PLAN_KEYS
    assert any("already exists" in problem for problem in plan["problems"])


def _wezterm(env: MuxEnvironment, *tabs: str) -> dict[str, str]:
    """The environment of a run on the WezTerm backend, which knows a tab by
    its title only and cannot rename one: a `wezterm` on PATH that lists
    `tabs` and does nothing else."""
    directory = env.tmp_path / "fake-wezterm"
    directory.mkdir(exist_ok=True)
    panes = [
        {
            "window_id": 0,
            "tab_id": index,
            "pane_id": index,
            "workspace": "default",
            "title": "zsh",
            "tab_title": tab,
            "cwd": "file://localhost/",
            "tty_name": None,
            "is_active": index == 0,
            "is_zoomed": False,
            "cursor_x": 0,
            "cursor_y": 0,
        }
        for index, tab in enumerate(tabs)
    ]
    listing = directory / "panes.json"
    listing.write_text(json.dumps(panes))
    shim = directory / "wezterm"
    shim.write_text(
        f"""#!/bin/sh
if [ "$*" = "cli list --format json" ]; then cat {shlex.quote(str(listing))}; fi
"""
    )
    shim.chmod(0o755)
    return {
        "PATH": f"{directory}:{env.env['PATH']}",
        "WORKMUX_BACKEND": "wezterm",
    }


def test_rename_by_name_leaves_the_tab_of_a_similarly_named_worktree(
    mux_server: MuxEnvironment, workmux_exe_path: Path, mux_repo_path: Path
):
    """Where tabs are known by name, `wm-nt-2` could be a second tab of `nt`.
    It is the tab of the worktree `nt-2`, and is not in the way of `nt`."""
    env = mux_server
    write_workmux_config(mux_repo_path)
    run_workmux_add(env, workmux_exe_path, mux_repo_path, "nt")
    run_workmux_add(env, workmux_exe_path, mux_repo_path, "nt-2")
    wezterm = _wezterm(env, get_window_name("nt-2"))

    result = _rename(
        env, workmux_exe_path, mux_repo_path, "nt nu --json", pre_run_env=wezterm
    )

    assert json.loads(result.stdout)["mux"] == {"mode": "window", "windows": []}
    assert get_worktree_path(mux_repo_path, "nu").exists()
    assert get_worktree_path(mux_repo_path, "nt-2").exists()


def test_rename_by_name_refuses_an_open_tab_it_cannot_rename(
    mux_server: MuxEnvironment, workmux_exe_path: Path, mux_repo_path: Path
):
    env = mux_server
    write_workmux_config(mux_repo_path)
    run_workmux_add(env, workmux_exe_path, mux_repo_path, "ot")
    wezterm = _wezterm(env, get_window_name("ot"), f"{get_window_name('ot')}-2")

    result = _rename(
        env,
        workmux_exe_path,
        mux_repo_path,
        "ot ou --json",
        expect_fail=True,
        pre_run_env=wezterm,
    )

    assert result.exit_code == 1
    plan = json.loads(result.stdout)
    names = sorted(window["name"] for window in plan["mux"]["windows"])
    assert names == ["wm-ot", "wm-ot-2"]
    assert any("cannot rename it: close it first" in p for p in plan["problems"])
    assert get_worktree_path(mux_repo_path, "ot").exists()


def _failing_hook(env: MuxEnvironment, repo: Path) -> tuple[Path, Path]:
    """A `post_rename` hook that writes the names it was given to the first
    path and fails while the second exists."""
    log = env.tmp_path / "hook.log"
    fail = env.tmp_path / "hook-fail"
    write_workmux_config(
        repo,
        post_rename=[
            (
                'echo "$WM_OLD_HANDLE $WM_HANDLE $WM_OLD_BRANCH $WM_BRANCH" '
                f">> {shlex.quote(str(log))}"
            ),
            f"test ! -e {shlex.quote(str(fail))}",
        ],
    )
    fail.touch()
    return log, fail


def test_rename_to_a_name_that_only_its_own_branch_is_under(
    mux_server: MuxEnvironment, workmux_exe_path: Path, mux_repo_path: Path
):
    """`x/y` keeps a branch `x` from being created, unless `x/y` is the
    branch that is renamed: git moves it out of the way itself."""
    env = mux_server
    write_workmux_config(mux_repo_path)
    run_workmux_add(env, workmux_exe_path, mux_repo_path, "x/y")
    _git(mux_repo_path, "branch", "x/z")

    result = _rename(
        env, workmux_exe_path, mux_repo_path, "x-y x --branch", expect_fail=True
    )
    assert "'x/z' exists" in result.stderr
    assert "'x/y' exists" not in result.stderr

    _git(mux_repo_path, "branch", "-D", "x/z")
    _rename(env, workmux_exe_path, mux_repo_path, "x-y x --branch")

    assert _git(mux_repo_path, "branch", "--list", "x")
    assert not _git(mux_repo_path, "branch", "--list", "x/y")
    assert get_worktree_path(mux_repo_path, "x").exists()


@pytest.mark.parametrize("flags", ["", " --branch"])
def test_rename_named_by_the_branch_is_finished_by_the_same_command(
    mux_server: MuxEnvironment, workmux_exe_path: Path, mux_repo_path: Path, flags: str
):
    """The worktree `nb` is named by its branch `feat/a`. Once it has moved,
    the branch names the worktree under its new handle, or nothing."""
    env = mux_server
    log, fail = _failing_hook(env, mux_repo_path)
    run_workmux_command(env, workmux_exe_path, mux_repo_path, "add feat/a --name nb")

    result = _rename(
        env, workmux_exe_path, mux_repo_path, f"feat/a nc{flags}", expect_fail=True
    )
    assert result.exit_code == 10

    fail.unlink()
    result = _rename(env, workmux_exe_path, mux_repo_path, f"feat/a nc{flags} --json")

    report = json.loads(result.stdout)
    assert report["resumed"] is True
    assert report["old"]["handle"] == "nb"
    assert report["steps"]["worktree"]["status"] == "already"
    assert report["steps"]["hook"]["status"] == "done"
    names = "nb nc feat/a nc" if flags else "nb nc feat/a feat/a"
    assert log.read_text().splitlines() == [names, names]


def test_rename_of_the_branch_alone_is_finished_by_the_same_command(
    mux_server: MuxEnvironment, workmux_exe_path: Path, mux_repo_path: Path
):
    """Nothing moves, so nothing but a mark of its own tells the second run
    that the branch was renamed a moment ago and the hooks are left."""
    env = mux_server
    log, fail = _failing_hook(env, mux_repo_path)
    run_workmux_command(env, workmux_exe_path, mux_repo_path, "add bo-old --name bo")

    result = _rename(
        env, workmux_exe_path, mux_repo_path, "bo bo --branch", expect_fail=True
    )
    assert result.exit_code == 10
    assert "'workmux rename bo bo --branch' again" in result.stderr
    assert _git(mux_repo_path, "branch", "--list", "bo")

    fail.unlink()
    result = _rename(env, workmux_exe_path, mux_repo_path, "bo bo --branch --json")

    report = json.loads(result.stdout)
    assert report["resumed"] is True
    assert report["old"]["branch"] == "bo-old"
    assert report["steps"]["branch"]["status"] == "already"
    assert report["steps"]["hook"]["status"] == "done"
    assert log.read_text().splitlines() == ["bo bo bo-old bo"] * 2
    # Without --branch there is nothing to rename and nothing to finish.
    result = _rename(env, workmux_exe_path, mux_repo_path, "bo bo", expect_fail=True)
    assert "Nothing to rename" in result.stderr


def test_rename_from_inside_is_finished_by_the_same_command(
    mux_server: MuxEnvironment, workmux_exe_path: Path, mux_repo_path: Path
):
    """With one argument the old name is that of the current worktree, which
    has the new name once it has moved."""
    env = mux_server
    log, fail = _failing_hook(env, mux_repo_path)
    run_workmux_add(env, workmux_exe_path, mux_repo_path, "in1")
    old_path = get_worktree_path(mux_repo_path, "in1")
    new_path = old_path.parent / "in2"

    result = _rename(
        env,
        workmux_exe_path,
        mux_repo_path,
        "in2",
        expect_fail=True,
        working_dir=old_path,
    )
    assert result.exit_code == 10

    fail.unlink()
    result = _rename(
        env, workmux_exe_path, mux_repo_path, "in2 --json", working_dir=new_path
    )

    report = json.loads(result.stdout)
    assert report["resumed"] is True
    assert report["old"]["handle"] == "in1"
    assert report["steps"]["hook"]["status"] == "done"
    assert log.read_text().splitlines() == ["in1 in2 in1 in1"] * 2


def test_rename_does_not_finish_one_for_the_branch_of_another_worktree(
    mux_server: MuxEnvironment, workmux_exe_path: Path, mux_repo_path: Path
):
    """`ob` was renamed to `oc` long ago. Now `ob` is the branch of the
    worktree `od`, and that is what `rename ob oc` names."""
    env = mux_server
    write_workmux_config(mux_repo_path)
    run_workmux_command(env, workmux_exe_path, mux_repo_path, "add feat/o --name ob")
    _rename(env, workmux_exe_path, mux_repo_path, "ob oc")
    run_workmux_command(env, workmux_exe_path, mux_repo_path, "add ob --name od")

    result = _rename(
        env, workmux_exe_path, mux_repo_path, "ob oc --branch --json", expect_fail=True
    )

    assert result.exit_code == 1
    plan = json.loads(result.stdout)
    assert plan["resumed"] is False
    assert plan["old"]["handle"] == "od"
    assert any("already exists" in problem for problem in plan["problems"])
    assert _git(mux_repo_path, "branch", "--list", "feat/o")
    assert not _git(mux_repo_path, "branch", "--list", "oc")


def test_rename_goes_on_when_it_died_before_the_directory_moved(
    mux_server: MuxEnvironment, workmux_exe_path: Path, mux_repo_path: Path
):
    """Killed between the metadata and the directory, the worktree has its
    old path and its metadata the new handle. That metadata is its own."""
    env = _require_tmux(mux_server)
    write_workmux_config(mux_repo_path)
    run_workmux_add(env, workmux_exe_path, mux_repo_path, "km")
    old_path = get_worktree_path(mux_repo_path, "km")
    token = _git(mux_repo_path, "config", "workmux.worktree.km.window-token")
    directory = env.tmp_path / "git-dying-at-the-move"
    directory.mkdir()
    shim = directory / "git"
    shim.write_text(
        f"""#!/bin/sh
case " $* " in
  *" worktree move "*) kill -9 $PPID; exit 1 ;;
esac
exec {shlex.quote(str(shutil.which("git", path=env.env["PATH"])))} "$@"
"""
    )
    shim.chmod(0o755)

    result = _rename(
        env,
        workmux_exe_path,
        mux_repo_path,
        "km kn -b",
        expect_fail=True,
        pre_run_env={"PATH": f"{directory}:{env.env['PATH']}"},
    )
    assert result.exit_code == 137
    assert old_path.exists()
    assert _git(mux_repo_path, "config", "workmux.worktree.kn.window-token") == token

    result = _rename(env, workmux_exe_path, mux_repo_path, "km kn -b --json")

    report = json.loads(result.stdout)
    assert report["resumed"] is False
    assert report["old"]["branch"] == "km"
    assert report["steps"]["branch"]["status"] == "already"
    assert report["steps"]["worktree"]["status"] == "done"
    assert (old_path.parent / "kn").exists() and not old_path.exists()
    assert _git(mux_repo_path, "config", "workmux.worktree.kn.window-token") == token
    assert _git(mux_repo_path, "config", "workmux.worktree.kn.renamed-from-branch") == (
        "km"
    )
    assert get_window_name("kn") in _windows(env).values()


def test_rename_with_branch_names_the_branch_as_typed(
    mux_server: MuxEnvironment, workmux_exe_path: Path, mux_repo_path: Path
):
    """With `--branch` the branch gets the new name as it was typed. The
    directory and the window get its slug, as `add` names them."""
    env = mux_server
    write_workmux_config(mux_repo_path)
    run_workmux_add(env, workmux_exe_path, mux_repo_path, "ex")
    run_workmux_add(env, workmux_exe_path, mux_repo_path, "ey")

    _rename(env, workmux_exe_path, mux_repo_path, "ex fix/Test_1 -b")

    path = get_worktree_path(mux_repo_path, "fix-test-1")
    assert _git(path, "rev-parse", "--abbrev-ref", "HEAD") == "fix/Test_1"
    assert not _git(mux_repo_path, "branch", "--list", "ex", "fix-test-1")
    assert not get_worktree_path(mux_repo_path, "ex").exists()
    assert get_window_name("fix-test-1") in env.list_windows()

    # Without --branch the name is the handle's alone, and need not be one a
    # branch can have.
    _rename(env, workmux_exe_path, mux_repo_path, "ey 'fix/Test 2'")

    path = get_worktree_path(mux_repo_path, "fix-test-2")
    assert _git(path, "rev-parse", "--abbrev-ref", "HEAD") == "ey"


@pytest.mark.parametrize("name", ["bad name", "@{-1}", "a..b", "end.lock", "-b"])
def test_rename_refuses_a_name_no_branch_can_have(
    mux_server: MuxEnvironment, workmux_exe_path: Path, mux_repo_path: Path, name: str
):
    """The name is checked as a branch name before anything changes. `@{-1}`
    stands for the branch checked out before, which git would take it for."""
    env = mux_server
    write_workmux_config(mux_repo_path)
    run_workmux_add(env, workmux_exe_path, mux_repo_path, "iv")
    current = _git(mux_repo_path, "rev-parse", "--abbrev-ref", "HEAD")
    _git(mux_repo_path, "checkout", "-q", "-b", "side")
    _git(mux_repo_path, "checkout", "-q", current)
    # After `--`, so that a name with a dash in front is not taken for a flag.
    names = f"-b --json -- iv {shlex.quote(name)}"

    result = _rename(
        env, workmux_exe_path, mux_repo_path, f"--dry-run {names}", expect_fail=True
    )

    assert result.exit_code == 1
    [problem] = json.loads(result.stdout)["problems"]
    assert problem == f"'{name}' is not a valid branch name"

    result = _rename(env, workmux_exe_path, mux_repo_path, names, expect_fail=True)

    assert result.exit_code == 1
    assert "nothing was changed" in result.stderr
    path = get_worktree_path(mux_repo_path, "iv")
    assert _git(path, "rev-parse", "--abbrev-ref", "HEAD") == "iv"
    assert get_window_name("iv") in env.list_windows()


def test_rename_refuses_a_branch_name_that_is_taken_or_in_the_way(
    mux_server: MuxEnvironment, workmux_exe_path: Path, mux_repo_path: Path
):
    env = mux_server
    write_workmux_config(mux_repo_path)
    run_workmux_add(env, workmux_exe_path, mux_repo_path, "tk")
    for branch in ("taken/b", "ns", "deep/er/x"):
        _git(mux_repo_path, "branch", branch)

    for name, reason in (
        ("taken/b", "branch 'taken/b' already exists"),
        ("ns/x", "branch 'ns' exists, so 'ns/x' cannot be created"),
        ("deep/er", "branch 'deep/er/x' exists, so 'deep/er' cannot be created"),
    ):
        result = _rename(
            env,
            workmux_exe_path,
            mux_repo_path,
            f"tk {name} -b --dry-run --json",
            expect_fail=True,
        )
        assert result.exit_code == 1
        assert json.loads(result.stdout)["problems"] == [reason]

        result = _rename(
            env, workmux_exe_path, mux_repo_path, f"tk {name} -b", expect_fail=True
        )
        assert result.exit_code == 1

    path = get_worktree_path(mux_repo_path, "tk")
    assert _git(path, "rev-parse", "--abbrev-ref", "HEAD") == "tk"


def test_rename_of_the_branch_alone_goes_to_the_name_as_typed(
    mux_server: MuxEnvironment, workmux_exe_path: Path, mux_repo_path: Path
):
    """The worktree `fix-test-1` is on the branch `fix/test_1`. A name with
    the same slug renames the branch alone, to whatever was typed; the name
    the branch has renames nothing."""
    env = mux_server
    write_workmux_config(mux_repo_path)
    run_workmux_add(env, workmux_exe_path, mux_repo_path, "fix/test_1")
    path = get_worktree_path(mux_repo_path, "fix-test-1")

    def branch() -> str:
        return _git(path, "rev-parse", "--abbrev-ref", "HEAD")

    for old_name in ("fix-test-1", "fix/test_1"):
        result = _rename(
            env,
            workmux_exe_path,
            mux_repo_path,
            f"{old_name} fix/test_1 -b",
            expect_fail=True,
        )
        assert result.exit_code == 1
        assert "Nothing to rename" in result.stderr
        assert "'fix/test_1' already" in result.stderr
        assert branch() == "fix/test_1"

    result = _rename(
        env, workmux_exe_path, mux_repo_path, "fix-test-1 fix/test.1 -b --json"
    )

    report = json.loads(result.stdout)
    assert report["old"]["handle"] == report["new"]["handle"] == "fix-test-1"
    assert report["old"]["branch"] == "fix/test_1"
    assert report["new"]["branch"] == "fix/test.1"
    assert report["steps"]["branch"]["status"] == "done"
    assert report["steps"]["worktree"]["status"] == "skipped"
    assert branch() == "fix/test.1"
    assert path.exists()

    # The handle is a name like any other: typed, it is what the branch gets.
    _rename(env, workmux_exe_path, mux_repo_path, "fix-test-1 fix-test-1 -b")

    assert branch() == "fix-test-1"
    assert get_window_name("fix-test-1") in env.list_windows()


def test_rename_to_a_typed_branch_is_finished_by_the_command_it_names(
    mux_server: MuxEnvironment, workmux_exe_path: Path, mux_repo_path: Path
):
    """The command to run again has the name as it was typed: its slug would
    name another branch."""
    env = mux_server
    log, fail = _failing_hook(env, mux_repo_path)
    run_workmux_add(env, workmux_exe_path, mux_repo_path, "ty")

    result = _rename(
        env, workmux_exe_path, mux_repo_path, "ty fix/Typed_1 -b", expect_fail=True
    )

    assert result.exit_code == 10
    assert "'workmux rename ty fix/Typed_1 --branch' again" in result.stderr

    fail.unlink()
    result = _rename(env, workmux_exe_path, mux_repo_path, "ty fix/Typed_1 -b --json")

    report = json.loads(result.stdout)
    assert report["resumed"] is True
    assert report["old"]["branch"] == "ty"
    assert report["new"]["branch"] == "fix/Typed_1"
    assert report["steps"]["branch"]["status"] == "already"
    assert report["steps"]["hook"]["status"] == "done"
    assert log.read_text().splitlines() == ["ty fix-typed-1 ty fix/Typed_1"] * 2
    path = get_worktree_path(mux_repo_path, "fix-typed-1")
    assert _git(path, "rev-parse", "--abbrev-ref", "HEAD") == "fix/Typed_1"


def test_rename_from_inside_names_the_branch_as_typed(
    mux_server: MuxEnvironment, workmux_exe_path: Path, mux_repo_path: Path
):
    env = mux_server
    log, fail = _failing_hook(env, mux_repo_path)
    run_workmux_add(env, workmux_exe_path, mux_repo_path, "ins")
    old_path = get_worktree_path(mux_repo_path, "ins")
    new_path = old_path.parent / "fix-inside-1"

    result = _rename(
        env,
        workmux_exe_path,
        mux_repo_path,
        "fix/Inside_1 -b",
        expect_fail=True,
        working_dir=old_path,
    )
    assert result.exit_code == 10

    fail.unlink()
    result = _rename(
        env,
        workmux_exe_path,
        mux_repo_path,
        "fix/Inside_1 -b --json",
        working_dir=new_path,
    )

    report = json.loads(result.stdout)
    assert report["resumed"] is True
    assert report["old"]["handle"] == "ins"
    assert report["steps"]["branch"]["status"] == "already"
    assert _git(new_path, "rev-parse", "--abbrev-ref", "HEAD") == "fix/Inside_1"
    assert log.read_text().splitlines() == ["ins fix-inside-1 ins fix/Inside_1"] * 2


def test_rename_from_inside_a_renamed_worktree_renames_its_branch(
    mux_server: MuxEnvironment, workmux_exe_path: Path, mux_repo_path: Path
):
    """`ra` became `r-b` long ago, and the mark of that stays. A name with the
    slug `r-b`, typed inside `r-b`, is a new name for its branch and no rename
    of `ra` to finish."""
    env = mux_server
    log, fail = _failing_hook(env, mux_repo_path)
    fail.unlink()
    run_workmux_add(env, workmux_exe_path, mux_repo_path, "ra")
    _rename(env, workmux_exe_path, mux_repo_path, "ra r-b -b")
    path = get_worktree_path(mux_repo_path, "r-b")

    result = _rename(
        env, workmux_exe_path, mux_repo_path, "r/b -b --json", working_dir=path
    )

    report = json.loads(result.stdout)
    assert report["resumed"] is False
    assert report["old"]["handle"] == "r-b"
    assert report["old"]["branch"] == "r-b"
    assert report["new"]["branch"] == "r/b"
    assert log.read_text().splitlines() == ["ra r-b ra r-b", "r-b r-b r-b r/b"]

    # Another worktree is called `ra` by now.
    run_workmux_add(env, workmux_exe_path, mux_repo_path, "ra")
    other = get_worktree_path(mux_repo_path, "ra")

    _rename(env, workmux_exe_path, mux_repo_path, "r_b -b", working_dir=path)

    assert _git(path, "rev-parse", "--abbrev-ref", "HEAD") == "r_b"
    assert _git(other, "rev-parse", "--abbrev-ref", "HEAD") == "ra"


@pytest.mark.parametrize("flags", ["", " -b"])
def test_rename_from_inside_does_not_name_a_worktree_at_the_old_path(
    mux_server: MuxEnvironment, workmux_exe_path: Path, mux_repo_path: Path, flags: str
):
    """`sa` became `sb`, and another worktree is called `sa` by now. The name
    `sb`, typed inside `sb`, is nothing to rename it to; it does not name the
    new `sa`."""
    env = mux_server
    write_workmux_config(mux_repo_path)
    run_workmux_add(env, workmux_exe_path, mux_repo_path, "sa")
    _rename(env, workmux_exe_path, mux_repo_path, "sa sb -b")
    run_workmux_add(env, workmux_exe_path, mux_repo_path, "sa")
    path = get_worktree_path(mux_repo_path, "sb")

    result = _rename(
        env,
        workmux_exe_path,
        mux_repo_path,
        f"sb{flags}",
        expect_fail=True,
        working_dir=path,
    )

    assert "Nothing to rename" in result.stderr
    assert "Cannot rename 'sa'" not in result.stderr
    assert get_worktree_path(mux_repo_path, "sa").exists() and path.exists()


def _pending(repo: Path, handle: str) -> str:
    """The command the metadata of `handle` says would finish its rename."""
    out = subprocess.run(
        ["git", "config", f"workmux.worktree.{handle}.rename-pending"],
        cwd=str(repo),
        capture_output=True,
        text=True,
        check=False,
    )
    return out.stdout.strip()


def test_rename_marks_itself_as_pending_until_it_is_finished(
    mux_server: MuxEnvironment, workmux_exe_path: Path, mux_repo_path: Path
):
    env = mux_server
    _, fail = _failing_hook(env, mux_repo_path)
    run_workmux_add(env, workmux_exe_path, mux_repo_path, "pa")

    result = _rename(
        env, workmux_exe_path, mux_repo_path, "pa p/b -b", expect_fail=True
    )

    assert result.exit_code == 10
    assert _pending(mux_repo_path, "p-b") == "workmux rename pa p/b --branch"
    assert not _pending(mux_repo_path, "pa")

    fail.unlink()
    _rename(env, workmux_exe_path, mux_repo_path, "pa p/b -b")

    assert not _pending(mux_repo_path, "p-b")
    assert _git(mux_repo_path, "config", "workmux.worktree.p-b.renamed-from") == "pa"


@pytest.mark.parametrize(
    "first, inside, branch",
    [("ua u-b", "u-b -b", "u-b"), ("ua u/b -b", "u_b -b", "u_b")],
)
def test_rename_from_inside_goes_on_with_the_one_under_way(
    mux_server: MuxEnvironment,
    workmux_exe_path: Path,
    mux_repo_path: Path,
    first: str,
    inside: str,
    branch: str,
):
    """`ua` is renamed to `u-b` and the hooks are left. Inside `u-b`, a name
    with that slug goes on with it, whatever the branch is to be called: taken
    for a rename of the branch alone, it would leave the first one behind."""
    env = mux_server
    log, fail = _failing_hook(env, mux_repo_path)
    run_workmux_add(env, workmux_exe_path, mux_repo_path, "ua")
    result = _rename(env, workmux_exe_path, mux_repo_path, first, expect_fail=True)
    assert result.exit_code == 10
    path = get_worktree_path(mux_repo_path, "u-b")
    before = _git(path, "rev-parse", "--abbrev-ref", "HEAD")

    fail.unlink()
    result = _rename(
        env, workmux_exe_path, mux_repo_path, f"{inside} --json", working_dir=path
    )

    report = json.loads(result.stdout)
    assert report["resumed"] is True
    assert report["old"]["handle"] == "ua"
    assert report["steps"]["hook"]["status"] == "done"
    assert _git(path, "rev-parse", "--abbrev-ref", "HEAD") == branch
    assert log.read_text().splitlines() == [
        f"ua u-b ua {before}",
        f"ua u-b ua {branch}",
    ]
    assert not _pending(mux_repo_path, "u-b")


def test_rename_refuses_another_rename_of_a_worktree_with_one_under_way(
    mux_server: MuxEnvironment, workmux_exe_path: Path, mux_repo_path: Path
):
    """Another rename would take the mark of the first one, and what is left
    of it could not be found any more."""
    env = mux_server
    log, fail = _failing_hook(env, mux_repo_path)
    run_workmux_add(env, workmux_exe_path, mux_repo_path, "va")
    result = _rename(env, workmux_exe_path, mux_repo_path, "va v-b", expect_fail=True)
    assert result.exit_code == 10
    fail.unlink()
    path = get_worktree_path(mux_repo_path, "v-b")

    for another in ("v-b v_b -b", "v-b vc", "v-b vc -b"):
        result = _rename(
            env,
            workmux_exe_path,
            mux_repo_path,
            f"{another} --dry-run --json",
            expect_fail=True,
        )
        assert result.exit_code == 1
        [problem] = json.loads(result.stdout)["problems"]
        assert "an earlier rename of 'v-b' is not finished" in problem
        assert "run 'workmux rename va v-b' first" in problem

        result = _rename(
            env, workmux_exe_path, mux_repo_path, another, expect_fail=True
        )
        assert result.exit_code == 1
        assert "nothing was changed" in result.stderr

    assert path.exists()
    assert _git(path, "rev-parse", "--abbrev-ref", "HEAD") == "va"
    assert _git(mux_repo_path, "config", "workmux.worktree.v-b.renamed-from") == "va"

    _rename(env, workmux_exe_path, mux_repo_path, "va v-b")
    _rename(env, workmux_exe_path, mux_repo_path, "v-b vc -b")

    assert log.read_text().splitlines() == ["va v-b va va"] * 2 + ["v-b vc va vc"]


def test_rename_of_the_branch_alone_is_not_replaced_while_it_is_under_way(
    mux_server: MuxEnvironment, workmux_exe_path: Path, mux_repo_path: Path
):
    env = mux_server
    log, fail = _failing_hook(env, mux_repo_path)
    run_workmux_command(env, workmux_exe_path, mux_repo_path, "add w-old --name w-b")
    result = _rename(
        env, workmux_exe_path, mux_repo_path, "w-b w/b -b", expect_fail=True
    )
    assert result.exit_code == 10
    fail.unlink()

    result = _rename(
        env, workmux_exe_path, mux_repo_path, "w-b w_b -b", expect_fail=True
    )

    assert result.exit_code == 1
    assert "run 'workmux rename w-b w/b --branch' first" in result.stderr
    assert _git(mux_repo_path, "branch", "--list", "w/b")

    _rename(env, workmux_exe_path, mux_repo_path, "w-b w/b -b")
    _rename(env, workmux_exe_path, mux_repo_path, "w-b w_b -b")

    assert log.read_text().splitlines() == [
        "w-b w-b w-old w/b",
        "w-b w-b w-old w/b",
        "w-b w-b w/b w_b",
    ]


def test_rename_that_only_began_is_started_over_by_the_same_command(
    mux_server: MuxEnvironment, workmux_exe_path: Path, mux_repo_path: Path
):
    """Killed right after its marks were written, the rename has changed
    nothing else. Its own command is not what it waits for."""
    env = mux_server
    write_workmux_config(mux_repo_path)
    run_workmux_add(env, workmux_exe_path, mux_repo_path, "xa")
    _git(mux_repo_path, "config", "workmux.worktree.xa.renamed-from", "xa")
    _git(
        mux_repo_path,
        "config",
        "workmux.worktree.xa.rename-pending",
        "workmux rename xa x/b --branch",
    )

    result = _rename(env, workmux_exe_path, mux_repo_path, "xa xc", expect_fail=True)

    assert "run 'workmux rename xa x/b --branch' first" in result.stderr

    _rename(env, workmux_exe_path, mux_repo_path, "xa x/b -b")

    path = get_worktree_path(mux_repo_path, "x-b")
    assert _git(path, "rev-parse", "--abbrev-ref", "HEAD") == "x/b"
    assert not _pending(mux_repo_path, "x-b")


def test_rename_under_way_is_let_go_when_its_old_path_is_taken(
    mux_server: MuxEnvironment, workmux_exe_path: Path, mux_repo_path: Path
):
    """Another worktree is called `ya` by now: no command finishes the rename
    of the first `ya`, so it is not waited for."""
    env = mux_server
    _, fail = _failing_hook(env, mux_repo_path)
    run_workmux_add(env, workmux_exe_path, mux_repo_path, "ya")
    result = _rename(env, workmux_exe_path, mux_repo_path, "ya yb", expect_fail=True)
    assert result.exit_code == 10
    fail.unlink()
    run_workmux_command(env, workmux_exe_path, mux_repo_path, "add y2 --name ya")

    _rename(env, workmux_exe_path, mux_repo_path, "yb yc")

    assert get_worktree_path(mux_repo_path, "yc").exists()
    assert get_worktree_path(mux_repo_path, "ya").exists()
    assert not _pending(mux_repo_path, "yc")
