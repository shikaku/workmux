"""Integration tests for stacks: worktrees of several repositories as one feature."""

import json
import re
import shlex
import shutil
import subprocess
from dataclasses import dataclass
from pathlib import Path
from typing import Any

import pytest
import yaml

from .conftest import (
    FakeAgentInstaller,
    MuxEnvironment,
    TmuxEnvironment,
    WorkmuxCommandResult,
    assert_window_exists,
    assert_window_not_exists,
    poll_until,
    run_workmux_command,
    setup_git_repo,
    wait_for_file,
    wait_for_window_ready,
    write_global_workmux_config,
)
from .support.agent_state import (
    get_agents_dir,
    list_agent_state_files,
    mark_agent_state,
    stabilize_tmux_pane,
)
from .support.codex import CODEX_SIMULATOR

pytestmark = pytest.mark.tmux_only

# Writes the member's "port" the way a post_create hook of its project would.
PORTAL_HOOK = "echo PORT=3900 > .env"
# Runs in the main worktree: reads the member's port and writes to the member.
MAIN_HOOK = (
    'if [ -n "$WM_STACK_DIR_PORTAL" ]; then '
    'cat "$WM_STACK_DIR_PORTAL/.env" > peer.env; '
    'echo MAIN=3300 >> "$WM_STACK_DIR_PORTAL/.env"; fi'
)


@dataclass
class Stack:
    env: MuxEnvironment
    exe: Path
    shop: Path
    portal: Path

    @property
    def cms(self) -> Path:
        """The main project, a package of the shop repository."""
        return self.shop / "packages" / "cms"

    def run(
        self, command: str, cwd: Path | None = None, expect_fail: bool = False, **kwargs
    ) -> WorkmuxCommandResult:
        return run_workmux_command(
            self.env,
            self.exe,
            self.shop,
            command,
            working_dir=cwd or self.cms,
            expect_fail=expect_fail,
            timeout=30.0,
            **kwargs,
        )

    def worktree(self, repo: Path, handle: str) -> Path:
        return repo.parent / f"{repo.name}__worktrees" / handle

    def git(self, cwd: Path, *args: str) -> str:
        return subprocess.run(
            ["git", *args],
            cwd=cwd,
            check=True,
            capture_output=True,
            text=True,
            env=self.env.env,
        ).stdout.strip()

    def branches(self, repo: Path) -> set[str]:
        out = self.git(repo, "for-each-ref", "--format=%(refname:short)", "refs/heads")
        return set(out.split())

    def record_path(self, repo: Path, handle: str) -> Path:
        stack_id = self.git(repo, "config", f"workmux.worktree.{handle}.stack")
        state = Path(self.env.env["XDG_STATE_HOME"]) / "workmux" / "stacks"
        return state / f"{stack_id}.json"

    def record(self, repo: Path, handle: str) -> dict[str, Any]:
        return json.loads(self.record_path(repo, handle).read_text())

    def configure(self, directory: Path, **config: Any) -> None:
        directory.mkdir(parents=True, exist_ok=True)
        config = {"nerdfont": False, "panes": [{"command": "sleep 300"}], **config}
        (directory / ".workmux.yaml").write_text(yaml.dump(config, sort_keys=False))

    def assert_gone(self, branch: str) -> None:
        for repo in (self.shop, self.portal):
            assert branch not in self.branches(repo)

    def assert_nothing_created(self, branch: str) -> None:
        for repo in (self.shop, self.portal):
            assert branch not in self.branches(repo)
            assert len(self.git(repo, "worktree", "list").splitlines()) == 1


@pytest.fixture
def stack(mux_server: MuxEnvironment, workmux_exe_path: Path) -> Stack:
    root = mux_server.tmp_path / "repos"
    stack = Stack(mux_server, workmux_exe_path, root / "shop", root / "portal")
    for repo in (stack.shop, stack.portal):
        repo.mkdir(parents=True)
        setup_git_repo(repo, mux_server.env)
    for package in ("cms", "ui"):
        directory = stack.shop / "packages" / package
        directory.mkdir(parents=True)
        (directory / "README").write_text(package)
    stack.git(stack.shop, "add", ".")
    stack.git(stack.shop, "commit", "-m", "packages")
    # Untracked configs and ignored env files, as in the repositories stacks
    # were made for.
    for repo in (stack.shop, stack.portal):
        with (repo / ".git" / "info" / "exclude").open("a") as exclude:
            exclude.write(".env\npeer.env\n.workmux.yaml\n")
    stack.configure(
        stack.cms,
        post_create=[MAIN_HOOK],
        stack={"portal": "../../../portal"},
    )
    stack.configure(stack.portal, post_create=[PORTAL_HOOK])
    return stack


class TestStackAdd:
    def test_creates_every_worktree_on_one_branch(self, stack: Stack):
        result = stack.run("add feat/x")

        shop = stack.worktree(stack.shop, "feat-x")
        portal = stack.worktree(stack.portal, "feat-x")
        for worktree in (shop, portal):
            assert stack.git(worktree, "branch", "--show-current") == "feat/x"
        assert_window_exists(stack.env, "wm-feat-x")
        assert_window_exists(stack.env, "wm-feat-x-portal")
        assert stack.env.get_current_window() == "wm-feat-x"
        assert "stack member 'portal'" in result.stdout

    def test_main_hook_sees_members_before_windows_open(self, stack: Stack):
        stack.configure(
            stack.portal,
            post_create=[PORTAL_HOOK],
            panes=[{"command": "cat .env > seen-by-pane; sleep 300"}],
        )
        stack.run("add feat/x")

        cms = stack.worktree(stack.shop, "feat-x") / "packages" / "cms"
        portal = stack.worktree(stack.portal, "feat-x")
        assert (cms / "peer.env").read_text() == "PORT=3900\n"
        wait_for_file(stack.env, portal / "seen-by-pane", timeout=5)
        assert poll_until(
            lambda: (portal / "seen-by-pane").read_text() == "PORT=3900\nMAIN=3300\n"
        )

    def test_records_the_stack(self, stack: Stack):
        stack.run("add feat/x")

        record = stack.record(stack.shop, "feat-x")
        assert record == stack.record(stack.portal, "feat-x")
        assert record["project"] == "cms"
        assert record["feature"] == "feat/x"
        assert [member["name"] for member in record["members"]] == ["cms", "portal"]
        main = record["members"][0]
        assert Path(main["dir"]) == Path(main["worktree"]) / "packages" / "cms"

    def test_only_creates_one_worktree(self, stack: Stack):
        stack.run("add feat/x --only")

        assert stack.worktree(stack.shop, "feat-x").exists()
        assert "feat/x" not in stack.branches(stack.portal)
        assert not (
            stack.worktree(stack.shop, "feat-x") / "packages/cms/peer.env"
        ).exists()

    def test_other_projects_are_not_stacks(self, stack: Stack):
        stack.run("add from-root -b", cwd=stack.shop)
        stack.run("add from-portal", cwd=stack.portal)

        assert "from-root" not in stack.branches(stack.portal)
        assert "from-portal" not in stack.branches(stack.shop)

    def test_works_from_a_linked_worktree(self, stack: Stack):
        stack.run("add one -b")
        cwd = stack.worktree(stack.shop, "one") / "packages" / "cms"
        stack.run("add two -b", cwd=cwd)

        assert stack.worktree(stack.portal, "two").exists()
        # The main worktree's base, as the member has that branch too.
        assert stack.git(stack.portal, "config", "branch.two.workmux-base") == "one"

    def test_suffix_allows_two_worktrees_of_one_repository(self, stack: Stack):
        stack.configure(
            stack.cms,
            stack={
                "portal": "../../../portal",
                "ui": {"path": "../ui", "suffix": "-ui"},
            },
        )
        stack.run("add feat/x")

        ui = stack.worktree(stack.shop, "feat-x-ui")
        assert stack.git(ui, "branch", "--show-current") == "feat/x-ui"
        assert_window_exists(stack.env, "wm-feat-x-ui")
        members = stack.record(stack.shop, "feat-x-ui")["members"]
        assert [member["name"] for member in members] == ["cms", "portal", "ui"]

    def test_name_goes_to_every_member(self, stack: Stack):
        stack.run("add feat/x --name short")

        assert stack.worktree(stack.shop, "short").exists()
        assert stack.worktree(stack.portal, "short").exists()
        assert_window_exists(stack.env, "wm-short-portal")

    def test_parent_session_holds_every_window(self, stack: Stack):
        stack.run("add feat/x -b --parent-session feature")

        assert isinstance(stack.env, TmuxEnvironment)
        windows = stack.env.list_windows_in_session("feature")
        assert set(windows) == {"wm-feat-x", "wm-feat-x-portal"}

    def test_session_mode_gives_each_member_a_session(self, stack: Stack):
        stack.run("add feat/x -b --session")

        assert {"wm-feat-x", "wm-feat-x-portal"} <= set(stack.env.list_sessions())

    def test_background_keeps_focus(self, stack: Stack):
        assert isinstance(stack.env, TmuxEnvironment)
        # By id: the shell renames its window as it runs commands.
        window = ["display-message", "-p", "#{window_id}"]
        before = stack.env.tmux(window).stdout
        stack.run("add feat/x -b")

        assert stack.env.tmux(window).stdout == before

    def test_layout_goes_to_members_that_have_it(self, stack: Stack):
        layouts = {"server": {"panes": [{"command": "touch server; sleep 300"}]}}
        stack.configure(
            stack.cms,
            layouts={**layouts, "solo": layouts["server"]},
            stack={"portal": "../../../portal"},
        )
        stack.configure(stack.portal, layouts=layouts)

        stack.run("add one -b -l server")
        result = stack.run("add two -b -l solo")

        wait_for_file(
            stack.env, stack.worktree(stack.portal, "one") / "server", timeout=5
        )
        assert "has no layout 'solo'" in result.stdout
        assert not (stack.worktree(stack.portal, "two") / "server").exists()

    def test_base_goes_to_members_that_have_it(self, stack: Stack):
        for repo in (stack.shop, stack.portal):
            stack.git(repo, "branch", "both")
        stack.git(stack.shop, "branch", "shop-only")

        stack.run("add one -b --base both")
        stack.run("add two -b --base shop-only")

        def base(branch: str) -> str:
            return stack.git(stack.portal, "config", f"branch.{branch}.workmux-base")

        assert base("one") == "both"
        assert base("two") == "main"

    def test_member_base_branch_config_wins_over_the_main_base(self, stack: Stack):
        stack.git(stack.portal, "branch", "develop")
        stack.configure(stack.portal, base_branch="develop")
        stack.run("add feat/x")

        out = stack.git(stack.portal, "config", "branch.feat/x.workmux-base")
        assert out == "develop"

    def test_existing_branch_of_a_member_is_checked_out(self, stack: Stack):
        stack.git(stack.portal, "branch", "feat/x")
        stack.run("add feat/x")

        portal = stack.worktree(stack.portal, "feat-x")
        assert stack.git(portal, "branch", "--show-current") == "feat/x"

    def test_prompts_go_to_their_agents(
        self, stack: Stack, fake_agent_installer: FakeAgentInstaller, tmp_path: Path
    ):
        fake_agent_installer.install(
            "claude", '#!/bin/sh\nprintf "%s" "$*" > prompt-seen\nsleep 300\n'
        )
        agent = {"agent": "claude", "panes": [{"command": "<agent>"}]}
        stack.configure(stack.cms, **agent, stack={"portal": "../../../portal"})
        stack.configure(stack.portal, **agent)
        prompt = tmp_path / "portal-task.md"
        prompt.write_text("for portal")

        stack.run(f"add feat/x -p for-main --member-prompt-file portal={prompt}")

        cms = stack.worktree(stack.shop, "feat-x") / "packages" / "cms"
        portal = stack.worktree(stack.portal, "feat-x")
        for worktree, text in ((cms, "for-main"), (portal, "for portal")):
            seen = worktree / "prompt-seen"
            wait_for_file(stack.env, seen, timeout=5)
            assert poll_until(lambda seen=seen, text=text: text in seen.read_text())

    def test_open_if_exists_opens_the_whole_stack(self, stack: Stack):
        stack.run("add feat/x -b")
        for window in ("wm-feat-x", "wm-feat-x-portal"):
            stack.env.kill_window(window)
            assert_window_not_exists(stack.env, window)

        stack.run("add feat/x -o -b")

        assert_window_exists(stack.env, "wm-feat-x")
        assert_window_exists(stack.env, "wm-feat-x-portal")

    def test_dry_run_shows_members_and_creates_nothing(self, stack: Stack):
        result = stack.run("add feat/x --dry-run")

        assert "Member:   portal" in result.stdout
        assert str(stack.worktree(stack.portal, "feat-x")) in result.stdout
        stack.assert_nothing_created("feat/x")


class TestStackAddRefusals:
    def test_reports_every_problem_and_creates_nothing(self, stack: Stack):
        stack.configure(
            stack.cms,
            stack={"gone": "../../../gone", "ui": "../ui", "portal": "../../../portal"},
        )
        stack.git(stack.portal, "worktree", "add", "-b", "feat/x", "../elsewhere")

        result = stack.run(
            "add feat/x --member-prompt nobody=hi --member-prompt ui=hi",
            expect_fail=True,
        )

        for problem in (
            "gone: no such directory",
            "ui: shares the repository 'shop' with 'cms'",
            "portal: a worktree for branch 'feat/x' already exists",
            "no stack member 'nobody'",
            "--only",
        ):
            assert problem in result.stderr
        assert "feat/x" not in stack.branches(stack.shop)

    def test_refuses_a_member_named_after_the_project(self, stack: Stack):
        stack.configure(stack.cms, stack={"cms": "../../../portal"})

        result = stack.run("add feat/x", expect_fail=True)

        assert "cms: a stack member cannot have the name of the project" in (
            result.stderr
        )
        assert "feat/x" not in stack.branches(stack.shop)

    @pytest.mark.parametrize(
        "flags", ["-n 2", "--foreach 'p:a,b'", "--headless", "-a claude -a codex"]
    )
    def test_refuses_several_worktrees_and_headless(self, stack: Stack, flags: str):
        result = stack.run(f"add feat/x {flags}", expect_fail=True)

        assert "not supported in a project with a stack" in result.stderr
        stack.assert_nothing_created("feat/x")

    def test_only_lifts_the_refusal(self, stack: Stack):
        stack.run("add feat/x --only --headless")

        assert stack.worktree(stack.shop, "feat-x").exists()

    def test_member_prompt_needs_a_stack(self, stack: Stack):
        result = stack.run(
            "add feat/x --member-prompt portal=hi", cwd=stack.portal, expect_fail=True
        )

        assert "needs a project with a 'stack' section" in result.stderr

    def test_prompt_for_a_member_without_an_agent_pane(self, stack: Stack):
        result = stack.run("add feat/x --member-prompt portal=hi", expect_fail=True)

        assert "portal: Prompt provided" in result.stderr
        stack.assert_nothing_created("feat/x")


class TestStackAddFailures:
    def test_failed_member_takes_back_the_others(self, stack: Stack):
        stack.configure(
            stack.cms,
            stack={
                "portal": "../../../portal",
                "ui": {"path": "../ui", "suffix": "-ui"},
            },
        )
        stack.configure(stack.shop / "packages" / "ui", post_create=["exit 3"])

        result = stack.run("add feat/x", expect_fail=True)

        assert "Failed to create stack member 'ui'" in result.stderr
        stack.assert_nothing_created("feat/x")
        assert "feat/x-ui" not in stack.branches(stack.shop)
        assert_window_not_exists(stack.env, "wm-feat-x-portal")

    def test_rollback_keeps_a_branch_that_was_there(self, stack: Stack):
        stack.git(stack.portal, "branch", "feat/x")
        (stack.shop.parent / "shop__worktrees" / "feat-x" / ".git").mkdir(parents=True)

        stack.run("add feat/x", expect_fail=True)

        assert "feat/x" in stack.branches(stack.portal)
        assert not stack.worktree(stack.portal, "feat-x").exists()

    def test_failed_main_hook_keeps_the_stack(self, stack: Stack):
        stack.configure(
            stack.cms, post_create=["exit 3"], stack={"portal": "../../../portal"}
        )

        result = stack.run("add feat/x", expect_fail=True)

        assert "worktrees are kept" in result.stderr
        assert stack.worktree(stack.shop, "feat-x").exists()
        assert stack.worktree(stack.portal, "feat-x").exists()
        assert_window_not_exists(stack.env, "wm-feat-x-portal")
        assert len(stack.record(stack.portal, "feat-x")["members"]) == 2

    def test_unopened_member_does_not_keep_the_others_closed(self, stack: Stack):
        stack.configure(
            stack.cms,
            stack={
                "portal": "../../../portal",
                "ui": {"path": "../ui", "suffix": "-ui"},
            },
        )
        # A window the member's own one would be confused with.
        stack.env.new_window("wm-feat-x-portal", detached=True)

        result = stack.run("add feat/x", expect_fail=True)

        assert "portal: " in result.stderr
        assert_window_exists(stack.env, "wm-feat-x-ui")


def commit(stack: Stack, worktree: Path, name: str, text: str = "x") -> None:
    (worktree / name).write_text(text)
    stack.git(worktree, "add", name)
    stack.git(worktree, "commit", "-m", f"add {name}")


def run_in_window(stack: Stack, window: str, cwd: Path, command: str) -> None:
    """Run workmux in a pane of `window`, which the command may close."""
    assert isinstance(stack.env, TmuxEnvironment)
    stack.env.tmux(
        [
            "split-window",
            "-t",
            window,
            "-c",
            str(cwd),
            f"{stack.exe} {command} > {stack.env.tmp_path}/window-out 2>&1; sleep 300",
        ]
    )


def add_remotes(stack: Stack) -> None:
    for repo in (stack.shop, stack.portal):
        remote = repo.parent / f"{repo.name}.git"
        stack.git(repo, "init", "--bare", str(remote))
        stack.git(repo, "remote", "add", "origin", str(remote))
        stack.git(repo, "push", "-u", "origin", "main")


def push(stack: Stack, repo: Path, branch: str) -> None:
    stack.git(repo, "push", "-u", "origin", branch)


def delete_on_remote(stack: Stack, repo: Path, branch: str) -> None:
    remote = repo.parent / f"{repo.name}.git"
    stack.git(remote, "branch", "-D", branch)


class TestStackRemove:
    @pytest.mark.parametrize("repo", ["cms", "portal"])
    def test_removes_every_worktree_from_any_of_them(self, stack: Stack, repo: str):
        stack.run("add feat/x -b")

        result = stack.run("rm feat-x", cwd=getattr(stack, repo))

        assert "stack member 'portal'" in result.stdout
        stack.assert_nothing_created("feat/x")
        assert_window_not_exists(stack.env, "wm-feat-x")
        assert_window_not_exists(stack.env, "wm-feat-x-portal")

    def test_uncommitted_changes_anywhere_keep_everything(self, stack: Stack):
        stack.run("add feat/x -b")
        (stack.worktree(stack.portal, "feat-x") / "README.md").write_text("changed")

        result = stack.run("rm feat-x", expect_fail=True)

        assert "Nothing was removed" in result.stderr
        assert "portal/feat-x" in result.stderr
        assert stack.worktree(stack.shop, "feat-x").exists()
        assert stack.worktree(stack.portal, "feat-x").exists()
        assert_window_exists(stack.env, "wm-feat-x")

        stack.run("rm feat-x -f")
        stack.assert_nothing_created("feat/x")

    @pytest.mark.parametrize("answer", ["n", "y"])
    def test_asks_once_about_unmerged_commits(self, stack: Stack, answer: str):
        stack.run("add feat/x -b")
        for repo in (stack.shop, stack.portal):
            commit(stack, stack.worktree(repo, "feat-x"), "new")

        result = stack.run("rm feat-x", stdin_input=answer)

        assert result.stdout.count("[y/N]") == 1
        removed = answer == "y"
        for repo in (stack.shop, stack.portal):
            assert stack.worktree(repo, "feat-x").exists() != removed

    def test_keep_branch_keeps_every_branch(self, stack: Stack):
        stack.run("add feat/x -b")
        stack.run("rm feat-x -k")

        for repo in (stack.shop, stack.portal):
            assert not stack.worktree(repo, "feat-x").exists()
            assert "feat/x" in stack.branches(repo)

    def test_only_removes_one_and_leaves_a_smaller_stack(self, stack: Stack):
        stack.run("add feat/x -b")
        stack.run("rm feat-x --only")

        assert not stack.worktree(stack.shop, "feat-x").exists()
        assert stack.worktree(stack.portal, "feat-x").exists()

        stack.run("rm feat-x", cwd=stack.portal)
        stack.assert_nothing_created("feat/x")

    def test_ordinary_worktrees_can_go_along(self, stack: Stack):
        stack.run("add feat/x -b")
        stack.run("add other -b --only")

        stack.run("rm other feat-x")

        stack.assert_nothing_created("feat/x")
        assert "other" not in stack.branches(stack.shop)

    @pytest.mark.parametrize("window", ["wm-feat-x", "wm-feat-x-portal"])
    def test_from_a_window_of_the_stack(self, stack: Stack, window: str):
        stack.run("add feat/x -b")
        repo = stack.portal if window.endswith("portal") else stack.shop

        run_in_window(stack, window, stack.worktree(repo, "feat-x"), "rm")

        assert poll_until(
            lambda: (
                not any(
                    stack.worktree(r, "feat-x").exists()
                    for r in (stack.shop, stack.portal)
                )
            ),
            timeout=10,
        )
        assert poll_until(
            lambda: (
                "feat/x"
                not in stack.branches(stack.shop) | stack.branches(stack.portal)
            ),
            timeout=10,
        )
        assert_window_not_exists(stack.env, "wm-feat-x")
        assert_window_not_exists(stack.env, "wm-feat-x-portal")

    def test_current_window_stays_when_another_removal_fails(self, stack: Stack):
        stack.run("add feat/x -b")
        stack.configure(stack.portal, pre_remove=["exit 3"])

        run_in_window(stack, "wm-feat-x", stack.worktree(stack.shop, "feat-x"), "rm")

        out = stack.env.tmp_path / "window-out"
        assert poll_until(
            lambda: out.exists() and "kept" in out.read_text(), timeout=10
        )
        assert stack.worktree(stack.shop, "feat-x").exists()
        assert_window_exists(stack.env, "wm-feat-x")

    def test_next_add_forgets_removed_stacks(self, stack: Stack):
        stack.run("add one -b")
        stack.run("rm one")
        stack.run("add two -b")

        state = Path(stack.env.env["XDG_STATE_HOME"]) / "workmux" / "stacks"
        assert [path.name.split("-")[0] for path in state.iterdir()] == ["two"]


class TestStackRemoveBulk:
    def test_all_removes_stacks_whole(self, stack: Stack):
        stack.run("add feat/x -b")
        stack.run("add other -b --only")

        stack.run("rm --all -f")

        stack.assert_nothing_created("feat/x")
        assert "other" not in stack.branches(stack.shop)

    def test_all_skips_a_stack_with_something_to_lose(self, stack: Stack):
        stack.run("add feat/x -b")
        stack.run("add other -b")
        (stack.worktree(stack.portal, "feat-x") / "README.md").write_text("changed")

        result = stack.run("rm --all", stdin_input="y")

        assert "Keeping the stack 'feat/x'" in result.stdout
        assert stack.worktree(stack.shop, "feat-x").exists()
        assert stack.worktree(stack.portal, "feat-x").exists()
        stack.assert_gone("other")

    def test_all_only_leaves_other_repositories_alone(self, stack: Stack):
        stack.run("add feat/x -b")

        stack.run("rm --all --only -f")

        assert "feat/x" not in stack.branches(stack.shop)
        assert stack.worktree(stack.portal, "feat-x").exists()

    def test_gone_waits_for_every_pushed_branch(self, stack: Stack):
        add_remotes(stack)
        stack.run("add feat/x -b")
        for repo in (stack.shop, stack.portal):
            push(stack, repo, "feat/x")

        assert "No worktrees with gone" in stack.run("rm --gone -f").stdout

        delete_on_remote(stack, stack.shop, "feat/x")
        result = stack.run("rm --gone -f")
        assert "upstream branch of portal/feat-x" in result.stdout
        assert stack.worktree(stack.shop, "feat-x").exists()

        delete_on_remote(stack, stack.portal, "feat/x")
        stack.run("rm --gone -f")
        stack.assert_nothing_created("feat/x")

    @pytest.mark.parametrize("repo", ["cms", "portal"])
    def test_gone_takes_a_member_that_was_never_pushed(self, stack: Stack, repo: str):
        add_remotes(stack)
        stack.run("add feat/x -b")
        push(stack, stack.shop, "feat/x")
        delete_on_remote(stack, stack.shop, "feat/x")

        stack.run("rm --gone", cwd=getattr(stack, repo), stdin_input="y")

        stack.assert_nothing_created("feat/x")

    def test_gone_keeps_commits_that_were_never_pushed(self, stack: Stack):
        add_remotes(stack)
        stack.run("add feat/x -b")
        commit(stack, stack.worktree(stack.portal, "feat-x"), "new")
        push(stack, stack.shop, "feat/x")
        delete_on_remote(stack, stack.shop, "feat/x")

        result = stack.run("rm --gone -f")

        assert "commits not merged" in result.stdout
        assert stack.worktree(stack.shop, "feat-x").exists()
        assert stack.worktree(stack.portal, "feat-x").exists()


class TestStackOpenClose:
    def test_close_closes_every_window_that_is_open(self, stack: Stack):
        stack.run("add feat/x -b")
        stack.env.kill_window("wm-feat-x")

        stack.run("close feat-x")

        assert_window_not_exists(stack.env, "wm-feat-x-portal")
        assert stack.worktree(stack.portal, "feat-x").exists()
        result = stack.run("close feat-x", expect_fail=True)
        assert "No window of the stack" in result.stderr

    def test_close_only(self, stack: Stack):
        stack.run("add feat/x -b")
        stack.run("close feat-x --only", cwd=stack.portal)

        assert_window_exists(stack.env, "wm-feat-x")
        assert_window_not_exists(stack.env, "wm-feat-x-portal")

    def test_close_from_a_window_of_the_stack(self, stack: Stack):
        stack.run("add feat/x -b")

        run_in_window(stack, "wm-feat-x", stack.worktree(stack.shop, "feat-x"), "close")

        def open_windows() -> set[str]:
            assert isinstance(stack.env, TmuxEnvironment)
            out = stack.env.tmux(["list-windows", "-a", "-F", "#{window_name}"]).stdout
            return {w for w in out.split() if w.startswith("wm-")}

        assert poll_until(lambda: not open_windows(), timeout=10)

    @pytest.mark.parametrize(
        "repo, window", [("cms", "wm-feat-x"), ("portal", "wm-feat-x-portal")]
    )
    def test_open_opens_all_and_focuses_the_named(
        self, stack: Stack, repo: str, window: str
    ):
        stack.run("add feat/x -b")
        stack.run("close feat-x")

        stack.run("open feat-x", cwd=getattr(stack, repo))

        assert_window_exists(stack.env, "wm-feat-x")
        assert_window_exists(stack.env, "wm-feat-x-portal")
        assert stack.env.get_current_window() == window

    def test_open_only(self, stack: Stack):
        stack.run("add feat/x -b")
        stack.run("close feat-x")
        stack.run("open feat-x -b --only", cwd=stack.portal)

        assert_window_exists(stack.env, "wm-feat-x-portal")
        assert_window_not_exists(stack.env, "wm-feat-x")

    def test_open_new_duplicates_the_named_window_only(self, stack: Stack):
        stack.run("add feat/x -b")
        stack.run("open feat-x -b -n")

        assert_window_exists(stack.env, "wm-feat-x-2")
        assert_window_not_exists(stack.env, "wm-feat-x-portal-2")

    def test_open_session_mode(self, stack: Stack):
        stack.run("add feat/x -b --session")
        stack.run("close feat-x")
        stack.run("open feat-x -b")

        assert isinstance(stack.env, TmuxEnvironment)
        assert {"wm-feat-x", "wm-feat-x-portal"} <= set(stack.env.list_sessions())

    def test_open_uses_the_main_project_from_anywhere(self, stack: Stack):
        stack.configure(
            stack.cms,
            panes=[{"command": "touch cms-pane; sleep 300"}],
            stack={"portal": "../../../portal"},
        )
        stack.run("add feat/x -b")
        stack.run("close feat-x")
        pane = stack.worktree(stack.shop, "feat-x") / "packages/cms/cms-pane"
        assert poll_until(pane.exists)
        pane.unlink()

        stack.run("open feat-x -b", cwd=stack.shop)

        wait_for_file(stack.env, pane, timeout=5)

    def test_run_hooks_wires_the_members_together_again(self, stack: Stack):
        stack.configure(
            stack.portal,
            post_create=[PORTAL_HOOK],
            panes=[{"command": "cat .env > seen-by-pane; sleep 300"}],
        )
        stack.run("add feat/x -b")
        portal = stack.worktree(stack.portal, "feat-x")
        wait_for_file(stack.env, portal / "seen-by-pane", timeout=5)
        stack.run("close feat-x")
        peer = stack.worktree(stack.shop, "feat-x") / "packages/cms/peer.env"
        for path in (peer, portal / ".env", portal / "seen-by-pane"):
            path.unlink()

        # Named by the member: the order is the same.
        stack.run("open feat-x -b --run-hooks", cwd=stack.portal)

        assert peer.read_text() == "PORT=3900\n"
        wait_for_file(stack.env, portal / "seen-by-pane", timeout=5)
        assert poll_until(
            lambda: (portal / "seen-by-pane").read_text() == "PORT=3900\nMAIN=3300\n"
        )

    def test_failed_hook_opens_nothing(self, stack: Stack):
        stack.run("add feat/x -b")
        stack.run("close feat-x")
        stack.configure(
            stack.cms, post_create=["exit 3"], stack={"portal": "../../../portal"}
        )

        result = stack.run("open feat-x -b --run-hooks", expect_fail=True)

        assert "Nothing was opened" in result.stderr
        assert_window_not_exists(stack.env, "wm-feat-x")
        assert_window_not_exists(stack.env, "wm-feat-x-portal")

    def test_member_that_was_never_opened_gets_its_own_name(self, stack: Stack):
        stack.configure(
            stack.cms, post_create=["exit 3"], stack={"portal": "../../../portal"}
        )
        stack.run("add feat/x -b", expect_fail=True)

        stack.run("open feat-x -b", cwd=stack.portal)

        assert_window_exists(stack.env, "wm-feat-x")
        assert_window_exists(stack.env, "wm-feat-x-portal")

    def test_prompt_and_continue(
        self, stack: Stack, fake_agent_installer: FakeAgentInstaller
    ):
        fake_agent_installer.install(
            "claude", '#!/bin/sh\necho "args: $*" > args-seen\nsleep 300\n'
        )
        agent = {"agent": "claude", "panes": [{"command": "<agent>"}]}
        stack.configure(stack.cms, **agent, stack={"portal": "../../../portal"})
        stack.configure(stack.portal, **agent)
        stack.run("add feat/x -b")
        cms = stack.worktree(stack.shop, "feat-x") / "packages" / "cms"
        portal = stack.worktree(stack.portal, "feat-x")
        for worktree in (cms, portal):
            wait_for_file(stack.env, worktree / "args-seen", timeout=5)
        stack.run("close feat-x")
        for worktree in (cms, portal):
            (worktree / "args-seen").unlink()

        result = stack.run("open feat-x -b -c -p for-main")

        for worktree in (cms, portal):
            wait_for_file(stack.env, worktree / "args-seen", timeout=5)
        assert poll_until(lambda: "for-main" in (cms / "args-seen").read_text())
        assert "--continue" in (cms / "args-seen").read_text()
        assert poll_until(lambda: "args:" in (portal / "args-seen").read_text())
        # Nothing was said to the member's agent yet.
        assert "--continue" not in (portal / "args-seen").read_text()
        assert "for-main" not in (portal / "args-seen").read_text()
        assert "no conversation to continue" in result.stdout


def refusing_moves(
    stack: Stack, *worktrees: str, branches: tuple[str, ...] = ()
) -> dict[str, str]:
    """The environment of a run in which `git worktree move` fails for the
    worktrees whose paths end with one of `worktrees`: a failure that no check
    sees coming. `branches` are `git branch -m` calls that fail too, each as
    `<repository>:<from>:<to>`."""
    directory = stack.env.tmp_path / "git-refusing-moves"
    directory.mkdir(exist_ok=True)
    git = shutil.which("git", path=stack.env.env["PATH"])
    assert git
    shim = directory / "git"
    shim.write_text(
        f"""#!/bin/sh
previous=
moved=
for argument in "$@"; do
  if [ "$previous" = move ]; then moved=$argument; fi
  previous=$argument
done
for refused in $WM_TEST_REFUSED_MOVES; do
  case "$moved" in
    *"$refused")
      echo "fatal: the test refuses to move $moved" >&2
      exit 1
      ;;
  esac
done
for refused in $WM_TEST_REFUSED_BRANCHES; do
  names=${{refused#*:}}
  case "$PWD: $* " in
    *"/${{refused%%:*}}: "*" branch -m ${{names%%:*}} ${{names#*:}} ")
      echo "fatal: the test refuses to rename the branch ${{names%%:*}}" >&2
      exit 1
      ;;
  esac
done
exec {shlex.quote(git)} "$@"
"""
    )
    shim.chmod(0o755)
    return {
        "PATH": f"{directory}:{stack.env.env['PATH']}",
        "WM_TEST_REFUSED_MOVES": " ".join(worktrees),
        "WM_TEST_REFUSED_BRANCHES": " ".join(branches),
    }


def window_names(stack: Stack) -> dict[str, str]:
    """Window name by id, in every session."""
    assert isinstance(stack.env, TmuxEnvironment)
    out = stack.env.tmux(
        ["list-windows", "-a", "-F", "#{window_id} #{window_name}"]
    ).stdout
    return dict(line.split(" ", 1) for line in out.splitlines() if line)


def forget_tokens(stack: Stack, metadata: bool = True) -> None:
    """Make the windows look like those of a workmux that did not mark them.
    With `metadata` unset the worktrees still have a token to mark them with."""
    assert isinstance(stack.env, TmuxEnvironment)
    for window in window_names(stack):
        for option in ("@workmux_token", "@workmux_primary"):
            stack.env.tmux(["set-option", "-wu", "-t", window, option])
    for repo in (stack.shop, stack.portal) if metadata else ():
        # Fails when there is none, as in a repository without worktrees.
        keys = subprocess.run(
            ["git", "config", "--name-only", "--get-regexp", "window-token$"],
            cwd=repo,
            capture_output=True,
            text=True,
            env=stack.env.env,
        ).stdout
        for key in keys.split():
            stack.git(repo, "config", "--unset", key)


class TestStackRename:
    def assert_named(self, stack: Stack, handle: str, old: str) -> None:
        for repo in (stack.shop, stack.portal):
            assert stack.worktree(repo, handle).exists()
            assert not stack.worktree(repo, old).exists()
            record = stack.record(repo, handle)
            assert [member["handle"] for member in record["members"]] == [handle] * 2
        dirs = [Path(member["dir"]).resolve() for member in record["members"]]
        assert dirs == [
            (stack.worktree(stack.shop, handle) / "packages" / "cms").resolve(),
            stack.worktree(stack.portal, handle).resolve(),
        ]
        assert_window_exists(stack.env, f"wm-{handle}")
        assert_window_exists(stack.env, f"wm-{handle}-portal")
        assert_window_not_exists(stack.env, f"wm-{old}")
        assert_window_not_exists(stack.env, f"wm-{old}-portal")

    @pytest.mark.parametrize("repo", ["cms", "portal"])
    def test_renames_every_worktree_from_any_of_them(self, stack: Stack, repo: str):
        stack.run("add feat/x -b")

        result = stack.run("rename feat-x feat-y", cwd=getattr(stack, repo))

        assert "stack member 'portal'" in result.stdout
        self.assert_named(stack, "feat-y", "feat-x")
        assert "feat/x" in stack.branches(stack.portal)
        stack.run("rm feat-y")
        stack.assert_nothing_created("feat/x")
        assert_window_not_exists(stack.env, "wm-feat-y-portal")

    def test_branch_renames_every_branch(self, stack: Stack):
        stack.run("add feat/x -b")

        stack.run("rename feat-x feat-y --branch")

        self.assert_named(stack, "feat-y", "feat-x")
        stack.assert_gone("feat/x")
        for repo in (stack.shop, stack.portal):
            assert "feat-y" in stack.branches(repo)
        record = stack.record(stack.portal, "feat-y")
        assert record["feature"] == "feat-y"
        assert {member["branch"] for member in record["members"]} == {"feat-y"}

    def test_suffix_stays(self, stack: Stack):
        stack.configure(
            stack.cms,
            stack={
                "portal": "../../../portal",
                "ui": {"path": "../ui", "suffix": "-ui"},
            },
        )
        stack.run("add feat/x -b")

        # Named by one member, `feat-y` is what the main worktree is called.
        stack.run("rename feat-x-ui feat-y -b")
        stack.run("rename feat-y feat-z -b")

        assert stack.worktree(stack.shop, "feat-z").exists()
        assert stack.worktree(stack.shop, "feat-z-ui").exists()
        assert {"feat-z", "feat-z-ui"} <= stack.branches(stack.shop)
        for window in ("wm-feat-z", "wm-feat-z-ui", "wm-feat-z-portal"):
            assert_window_exists(stack.env, window)

    def test_branch_names_every_branch_as_typed(self, stack: Stack):
        """With `--branch` the branches get the name as it was typed, each
        with its member's suffix. The handles get the slug of that."""
        stack.configure(
            stack.cms,
            stack={
                "portal": "../../../portal",
                "ui": {"path": "../ui", "suffix": "-ui"},
            },
        )
        stack.run("add feat-x -b")

        result = stack.run("rename feat-x fix/Test_1 -b --dry-run --json")

        plan = json.loads(result.stdout)
        assert plan["new"]["handle"] == "fix-test-1"
        assert plan["new"]["branch"] == "fix/Test_1"
        assert {
            member["name"]: (member["new"]["handle"], member["new"]["branch"])
            for member in plan["members"]
        } == {
            "cms": ("fix-test-1", "fix/Test_1"),
            "portal": ("fix-test-1", "fix/Test_1"),
            "ui": ("fix-test-1-ui", "fix/Test_1-ui"),
        }

        stack.run("rename feat-x fix/Test_1 -b")

        assert stack.worktree(stack.shop, "fix-test-1").exists()
        assert stack.worktree(stack.shop, "fix-test-1-ui").exists()
        assert stack.branches(stack.shop) >= {"fix/Test_1", "fix/Test_1-ui"}
        assert "fix/Test_1" in stack.branches(stack.portal)
        for repo in (stack.shop, stack.portal):
            assert not {"feat-x", "fix-test-1"} & stack.branches(repo)
        record = stack.record(stack.portal, "fix-test-1")
        assert record["feature"] == "fix/Test_1"
        assert {member["name"]: member["branch"] for member in record["members"]} == {
            "cms": "fix/Test_1",
            "portal": "fix/Test_1",
            "ui": "fix/Test_1-ui",
        }
        for window in ("wm-fix-test-1", "wm-fix-test-1-ui", "wm-fix-test-1-portal"):
            assert_window_exists(stack.env, window)

    def test_a_name_no_branch_can_have_is_refused(self, stack: Stack):
        stack.run("add feat-x -b")

        result = stack.run("rename feat-x 'bad name' -b", expect_fail=True)

        assert result.exit_code == 1
        assert "nothing was renamed" in result.stderr
        for member in ("cms", "portal"):
            assert f"{member}: 'bad name' is not a valid branch name" in result.stderr
        assert stack.worktree(stack.shop, "feat-x").exists()
        assert "feat-x" in stack.branches(stack.portal)

        # Without --branch it names the handles alone.
        stack.run("rename feat-x 'bad name'")

        self.assert_named(stack, "bad-name", "feat-x")
        assert "feat-x" in stack.branches(stack.portal)

    def test_branches_alone_go_to_the_name_as_typed(self, stack: Stack):
        """The stack `feat-x` is on the branch `feat/x`: that name renames
        nothing, another one with the same slug renames the branches."""
        stack.run("add feat/x -b")

        result = stack.run("rename feat-x feat/x -b", expect_fail=True)

        assert "Nothing to rename" in result.stderr
        assert "feat/x" in stack.branches(stack.portal)

        stack.run("rename feat-x feat_x -b")

        for repo in (stack.shop, stack.portal):
            assert stack.worktree(repo, "feat-x").exists()
            assert "feat_x" in stack.branches(repo)
            assert "feat/x" not in stack.branches(repo)
        record = stack.record(stack.shop, "feat-x")
        assert record["feature"] == "feat_x"
        assert_window_exists(stack.env, "wm-feat-x")
        assert_window_exists(stack.env, "wm-feat-x-portal")

    def test_failure_takes_back_what_was_renamed(self, stack: Stack):
        stack.run("add feat/x -b")
        before = stack.record(stack.shop, "feat-x")

        # The checks pass; the second member's move fails.
        result = stack.run(
            "rename feat-x feat-y -b",
            expect_fail=True,
            pre_run_env=refusing_moves(stack, "portal__worktrees/feat-x"),
        )

        assert result.exit_code == 1
        assert "The stack was not renamed" in result.stderr
        assert stack.record(stack.portal, "feat-x") == before
        assert stack.worktree(stack.shop, "feat-x").exists()
        assert not stack.worktree(stack.shop, "feat-y").exists()
        assert "feat/x" in stack.branches(stack.shop)
        assert "feat-y" not in stack.branches(stack.shop)
        assert_window_exists(stack.env, "wm-feat-x")
        assert_window_exists(stack.env, "wm-feat-x-portal")
        meta = stack.git(stack.shop, "config", "--get-regexp", "^workmux\\.worktree")
        assert "feat-y" not in meta

        stack.run("rename feat-x feat-y")
        self.assert_named(stack, "feat-y", "feat-x")

    def test_reports_every_collision_and_renames_nothing(self, stack: Stack):
        stack.run("add feat/x -b")
        stack.worktree(stack.portal, "feat-y").mkdir()
        stack.worktree(stack.shop, "feat-y").mkdir()

        result = stack.run("rename feat-x feat-y", expect_fail=True)

        assert "nothing was renamed" in result.stderr
        assert "cms: " in result.stderr and "portal: " in result.stderr
        assert (stack.worktree(stack.shop, "feat-x") / ".git").exists()
        assert_window_exists(stack.env, "wm-feat-x")

    def test_same_name_is_refused(self, stack: Stack):
        stack.run("add feat/x -b")

        result = stack.run("rename feat-x feat-x", expect_fail=True)

        assert "Nothing to rename" in result.stderr

    def test_windows_of_another_session(self, stack: Stack):
        assert isinstance(stack.env, TmuxEnvironment)
        stack.run("add feat/x -b --parent-session feature")

        stack.run("rename feat-x feat-y")

        windows = stack.env.list_windows_in_session("feature")
        assert set(windows) == {"wm-feat-y", "wm-feat-y-portal"}
        stack.run("close feat-y")
        stack.run("open feat-y")
        windows = stack.env.list_windows_in_session("feature")
        assert set(windows) == {"wm-feat-y", "wm-feat-y-portal"}

    def test_session_mode(self, stack: Stack):
        stack.run("add feat/x -b --session")

        stack.run("rename feat-x feat-y")

        sessions = set(stack.env.list_sessions())
        assert {"wm-feat-y", "wm-feat-y-portal"} <= sessions
        assert not {"wm-feat-x", "wm-feat-x-portal"} & sessions

    def test_closed_windows_open_under_the_new_name(self, stack: Stack):
        stack.run("add feat/x -b")
        stack.run("close feat-x")

        stack.run("rename feat-x feat-y")
        stack.run("open feat-y")

        self.assert_named(stack, "feat-y", "feat-x")

    def test_window_with_a_name_of_its_own_keeps_it(self, stack: Stack):
        stack.run("add feat/x -b --target-name special")

        stack.run("rename feat-x feat-y")

        assert_window_exists(stack.env, "wm-special")
        assert_window_exists(stack.env, "wm-feat-y-portal")

    def test_stack_without_its_main_worktree(self, stack: Stack):
        stack.run("add feat/x -b")
        stack.run("rm feat-x --only")

        stack.run("rename feat-x feat-y", cwd=stack.portal)
        stack.run("rename feat-y feat-z", cwd=stack.portal)

        assert stack.worktree(stack.portal, "feat-z").exists()
        assert_window_exists(stack.env, "wm-feat-z-portal")

    def test_agents_are_still_reached(self, agents: Stack, tmp_path: Path):
        ready, submitted, raw = (tmp_path / n for n in ("ready", "submitted", "raw"))
        simulator = tmp_path / "simulator.py"
        simulator.write_text(CODEX_SIMULATOR)
        agents.env.send_keys(
            "wm-feat-x-portal",
            f"exec python3 {simulator} {agents.exe} {ready} {submitted} {raw}",
        )
        assert poll_until(ready.exists)

        agents.run("rename feat-x feat-y")

        workdirs = [
            json.loads(path.read_text())["workdir"]
            for path in list_agent_state_files(agents.env)
        ]
        assert workdirs
        assert not any("feat-x" in workdir for workdir in workdirs)
        agents.run(
            "stack send portal 'iodine day'", cwd=agents.worktree(agents.shop, "feat-y")
        )
        assert poll_until(submitted.exists)
        assert submitted.read_text() == "iodine day"


class TestStackMerge:
    @pytest.mark.parametrize("strategy", ["", "--rebase", "--squash"])
    def test_merges_every_branch_and_removes_the_stack(
        self, stack: Stack, strategy: str
    ):
        stack.run("add feat/x -b")
        for repo in (stack.shop, stack.portal):
            commit(stack, stack.worktree(repo, "feat-x"), f"from-{repo.name}")

        stack.run(f"merge feat-x {strategy}", pre_run_env={"GIT_EDITOR": "true"})

        assert (stack.shop / "from-shop").exists()
        assert (stack.portal / "from-portal").exists()
        stack.assert_nothing_created("feat/x")
        assert_window_not_exists(stack.env, "wm-feat-x")
        assert_window_not_exists(stack.env, "wm-feat-x-portal")

    @pytest.mark.parametrize("strategy", ["", "--rebase", "--squash"])
    def test_conflict_keeps_the_stack_until_the_rerun(
        self, stack: Stack, strategy: str
    ):
        stack.run("add feat/x -b")
        portal = stack.worktree(stack.portal, "feat-x")
        commit(stack, stack.worktree(stack.shop, "feat-x"), "from-shop")
        commit(stack, portal, "both", "feature")
        commit(stack, stack.portal, "both", "main")
        editor = {"GIT_EDITOR": "true"}

        result = stack.run(
            f"merge feat-x {strategy}", expect_fail=True, pre_run_env=editor
        )

        assert "cms: merged into 'main'" in result.stdout
        assert "Not merged: portal" in result.stderr
        assert (stack.shop / "from-shop").exists()
        assert stack.worktree(stack.shop, "feat-x").exists()
        assert portal.exists()
        assert (stack.portal / "both").read_text() == "main"

        # What a repeated squash would silently undo.
        stack.git(stack.shop, "rm", "from-shop")
        stack.git(stack.shop, "commit", "-m", "take it back")
        if strategy == "--rebase":
            (portal / "both").write_text("resolved")
            stack.git(portal, "add", "both")
            stack.git(portal, "-c", "core.editor=true", "rebase", "--continue")
        else:
            subprocess.run(
                ["git", "merge", "main"], cwd=portal, env=stack.env.env, check=False
            )
            (portal / "both").write_text("resolved")
            stack.git(portal, "add", "both")
            stack.git(portal, "commit", "-m", "resolve")

        stack.run(f"merge feat-x {strategy}", pre_run_env=editor)

        assert (stack.portal / "both").read_text() == "resolved"
        assert not (stack.shop / "from-shop").exists()
        stack.assert_nothing_created("feat/x")

    @pytest.mark.parametrize("strategy", ["", "--squash"])
    def test_member_without_commits_has_nothing_to_merge(
        self, stack: Stack, strategy: str
    ):
        stack.run("add feat/x -b")
        commit(stack, stack.worktree(stack.shop, "feat-x"), "from-shop")

        result = stack.run(
            f"merge feat-x {strategy}", pre_run_env={"GIT_EDITOR": "true"}
        )

        assert "portal: nothing to merge" in result.stdout
        stack.assert_nothing_created("feat/x")

    def test_squash_of_a_target_that_was_reset_is_repeated(self, stack: Stack):
        stack.run("add feat/x -b")
        commit(stack, stack.worktree(stack.portal, "feat-x"), "from-portal")
        editor = {"GIT_EDITOR": "true"}
        stack.run("merge feat-x --squash --keep", pre_run_env=editor)
        stack.git(stack.portal, "reset", "--hard", "HEAD~1")

        result = stack.run("merge feat-x --squash --keep", pre_run_env=editor)
        assert "portal: merged into" in result.stdout
        assert (stack.portal / "from-portal").exists()

        result = stack.run("merge feat-x --squash --keep", pre_run_env=editor)
        assert "portal: already merged into" in result.stdout

    def test_untracked_files_fail_their_member_alone(self, stack: Stack):
        stack.run("add feat/x -b")
        portal = stack.worktree(stack.portal, "feat-x")
        commit(stack, stack.worktree(stack.shop, "feat-x"), "from-shop")
        commit(stack, portal, "from-portal")
        (portal / "untracked").write_text("x")

        result = stack.run("merge feat-x", expect_fail=True)

        assert "untracked files" in result.stderr
        assert (stack.shop / "from-shop").exists()
        assert not (stack.portal / "from-portal").exists()
        assert (portal / "untracked").exists()
        assert stack.worktree(stack.shop, "feat-x").exists()

    def test_keep_keeps_everything(self, stack: Stack):
        stack.run("add feat/x -b")
        commit(stack, stack.worktree(stack.portal, "feat-x"), "from-portal")
        stack.run("merge feat-x --keep")

        assert (stack.portal / "from-portal").exists()
        assert stack.worktree(stack.portal, "feat-x").exists()
        assert_window_exists(stack.env, "wm-feat-x")

    def test_only_merges_one_and_keeps_it(self, stack: Stack):
        stack.run("add feat/x -b")
        for repo in (stack.shop, stack.portal):
            commit(stack, stack.worktree(repo, "feat-x"), f"from-{repo.name}")

        stack.run("merge feat-x --only", cwd=stack.portal)

        assert (stack.portal / "from-portal").exists()
        assert not (stack.shop / "from-shop").exists()
        assert stack.worktree(stack.portal, "feat-x").exists()

    def test_into_has_to_exist_everywhere(self, stack: Stack):
        stack.run("add feat/x -b")
        commit(stack, stack.worktree(stack.shop, "feat-x"), "from-shop")
        stack.git(stack.shop, "branch", "release")

        result = stack.run("merge feat-x --into release", expect_fail=True)

        assert "Nothing was merged" in result.stderr
        assert "portal" in result.stderr
        assert stack.git(stack.shop, "rev-list", "--count", "main..release") == "0"

        stack.git(stack.portal, "branch", "release")
        stack.run("merge feat-x --into release")
        assert stack.git(stack.shop, "rev-list", "--count", "main..release") != "0"

    def test_no_hooks_skips_pre_remove(self, stack: Stack):
        marker = stack.env.tmp_path / "removed"
        stack.run("add feat/x -b")
        stack.configure(stack.portal, pre_remove=[f"touch {marker}"])
        stack.run("merge feat-x --no-hooks")

        stack.assert_nothing_created("feat/x")
        assert not marker.exists()

    def test_from_a_window_of_the_stack(self, stack: Stack):
        stack.run("add feat/x -b")
        for repo in (stack.shop, stack.portal):
            commit(stack, stack.worktree(repo, "feat-x"), f"from-{repo.name}")

        run_in_window(stack, "wm-feat-x", stack.worktree(stack.shop, "feat-x"), "merge")

        assert poll_until(
            lambda: (
                not any(
                    stack.worktree(r, "feat-x").exists()
                    for r in (stack.shop, stack.portal)
                )
            ),
            timeout=15,
        )
        assert (stack.shop / "from-shop").exists()
        assert (stack.portal / "from-portal").exists()

    def test_squash_works_with_merge_ff_false(self, stack: Stack):
        stack.git(stack.shop, "config", "merge.ff", "false")
        stack.run("add alone -b --only")
        commit(stack, stack.worktree(stack.shop, "alone"), "from-shop")

        stack.run("merge alone --squash", pre_run_env={"GIT_EDITOR": "true"})

        assert (stack.shop / "from-shop").exists()


AGENT_WINDOWS = ("wm-feat-x", "wm-feat-x-portal")


@pytest.fixture
def agents(stack: Stack, workmux_exe_path: Path) -> Stack:
    """A stack whose windows have tracked agents."""
    panes = [{"focus": True}]
    # Codex takes prompts as a bracketed paste, which the simulator expects;
    # the global config covers a send from outside the projects.
    write_global_workmux_config(stack.env, agent="codex")
    stack.configure(
        stack.cms, panes=panes, agent="codex", stack={"portal": "../../../portal"}
    )
    stack.configure(stack.portal, panes=panes, agent="codex")
    stack.run("add feat/x -b")
    for count, window in enumerate(AGENT_WINDOWS, start=1):
        wait_for_window_ready(stack.env, window)
        mark_agent_state(stack.env, workmux_exe_path, window, "done")
        assert poll_until(
            lambda count=count: len(list_agent_state_files(stack.env)) == count
        )
    return stack


class TestStackInfo:
    def test_info_shows_the_members(self, stack: Stack):
        stack.run("add feat/x -b")
        cms = stack.worktree(stack.shop, "feat-x") / "packages" / "cms"

        result = stack.run("stack info", cwd=cms)
        lines = result.stdout.splitlines()
        assert lines[0] == "feat/x (cms)"
        assert lines[1].split() == ["MEMBER", "REPO", "BRANCH", "PATH"]
        assert lines[2].split()[:4] == ["cms", "*", "shop", "feat/x"]
        assert lines[3].split()[:3] == ["portal", "portal", "feat/x"]

        portal = json.loads(
            stack.run(
                "stack info --json", cwd=stack.worktree(stack.portal, "feat-x")
            ).stdout
        )
        assert [m["is_current"] for m in portal["members"]] == [False, True]
        assert [(m["name"], m["main"]) for m in portal["members"]] == [
            ("cms", True),
            ("portal", False),
        ]
        assert portal["members"][0]["dir"] == str(cms)

    @pytest.mark.parametrize("name", ["feat-x", "feat/x", "cms:feat/x"])
    def test_info_by_name_from_any_directory(self, stack: Stack, name: str):
        stack.run("add feat/x -b")

        result = stack.run(f"stack info {name}", cwd=stack.env.tmp_path)

        assert "feat/x (cms)" in result.stdout

    def test_info_outside_a_stack(self, stack: Stack):
        stack.run("add alone -b --only")

        result = stack.run(
            "stack info", cwd=stack.worktree(stack.shop, "alone"), expect_fail=True
        )
        assert "not part of a stack" in result.stderr
        result = stack.run("stack info nope", expect_fail=True)
        assert "No stack 'nope'" in result.stderr

    def test_ambiguous_feature_needs_the_project(self, stack: Stack):
        ui = stack.shop / "packages" / "ui"
        stack.configure(
            ui, stack={"portal": {"path": "../../../portal", "suffix": "-ui"}}
        )
        stack.run("add feat/x -b")
        # The same feature of another project.
        path = next(
            (Path(stack.env.env["XDG_STATE_HOME"]) / "workmux" / "stacks").iterdir()
        )
        record = json.loads(path.read_text())
        stack.run("add other -b", cwd=ui)
        for other in path.parent.iterdir():
            data = json.loads(other.read_text())
            if data["id"] != record["id"]:
                data["feature"] = "feat/x"
                other.write_text(json.dumps(data))

        cwd = stack.env.tmp_path
        result = stack.run("stack info feat/x", cwd=cwd, expect_fail=True)
        assert "cms:feat/x" in result.stderr
        assert "ui:feat/x" in result.stderr
        assert "(ui)" in stack.run("stack info ui:feat/x", cwd=cwd).stdout

    def test_ls_shows_live_stacks_of_all_projects(self, stack: Stack):
        assert "No stacks found" in stack.run("stack ls").stdout
        stack.run("add one -b")
        stack.run("add two -b")
        stack.run("rm one")

        result = stack.run("stack ls", cwd=stack.env.tmp_path)

        assert "cms, portal" in result.stdout
        assert "one" not in result.stdout.split()
        stacks = json.loads(stack.run("stack ls --json", cwd=stack.env.tmp_path).stdout)
        assert [s["feature"] for s in stacks] == ["two"]

    def test_list_shows_the_place_in_the_stack(self, stack: Stack):
        assert "STACK" not in stack.run("list").stdout
        stack.run("add feat/x -b")
        stack.run("add alone -b --only")

        assert "feat/x:portal" in stack.run("list", cwd=stack.portal).stdout
        out = stack.run("list").stdout
        assert "STACK" in out
        assert "feat/x:cms" in out

        entries = json.loads(stack.run("list --json").stdout)
        places = {e["handle"]: e.get("stack") for e in entries}
        assert places["alone"] is None
        assert places["feat-x"]["project"] == "cms"
        assert places["feat-x"]["member"] == "cms"


class TestStackAgents:
    @pytest.mark.parametrize(
        "command, cwd",
        [
            ("stack send portal", "cms"),
            ("stack send portal --stack cms:feat/x", "tmp"),
            ("send feat-x", "portal"),
        ],
    )
    def test_send_pastes_into_the_agent(
        self, agents: Stack, command: str, cwd: str, tmp_path: Path
    ):
        ready, submitted, raw = (tmp_path / n for n in ("ready", "submitted", "raw"))
        simulator = tmp_path / "simulator.py"
        # Submits only what arrives as a bracketed paste.
        simulator.write_text(CODEX_SIMULATOR)
        agents.env.send_keys(
            "wm-feat-x-portal",
            f"exec python3 {simulator} {agents.exe} {ready} {submitted} {raw}",
        )
        assert poll_until(ready.exists)
        directory = {
            "cms": agents.worktree(agents.shop, "feat-x") / "packages" / "cms",
            "portal": agents.portal,
            "tmp": agents.env.tmp_path,
        }[cwd]

        agents.run(f"{command} 'iodine day'", cwd=directory)

        assert poll_until(submitted.exists)
        assert submitted.read_text() == "iodine day"

    def test_send_to_itself_is_refused(self, agents: Stack):
        result = agents.run(
            "stack send cms hi",
            cwd=agents.worktree(agents.shop, "feat-x"),
            expect_fail=True,
        )
        assert "nothing sent" in result.stderr

    def test_an_old_stack_with_a_member_named_like_the_project_keeps_main(
        self, stack: Stack
    ):
        """Before the main worktree took the project's name, a member of the
        config could have it; such a stack keeps `main` for the main one."""
        stack.run("add feat/x -b")
        cwd = stack.worktree(stack.shop, "feat-x")
        stack_id = stack.git(stack.shop, "config", "workmux.worktree.feat-x.stack")
        path = (
            Path(stack.env.env["XDG_STATE_HOME"])
            / "workmux"
            / "stacks"
            / f"{stack_id}.json"
        )
        record = json.loads(path.read_text())
        for member, old_name in zip(record["members"], ["main", "cms"]):
            member.pop("main", None)
            member["name"] = old_name
        path.write_text(json.dumps(record))

        info = json.loads(stack.run("stack info --json", cwd=cwd).stdout)
        assert [(m["name"], m["main"]) for m in info["members"]] == [
            ("main", True),
            ("cms", False),
        ]
        result = stack.run("stack send cms hi", cwd=cwd, expect_fail=True)
        assert "No agent running in worktree 'cms'" in result.stderr
        result = stack.run("stack send main hi", cwd=cwd, expect_fail=True)
        assert "this command runs in" in result.stderr

        stack.run("rename feat-x feat-y")
        renamed = stack.record(stack.shop, "feat-y")["members"]
        assert [(m["name"], Path(m["worktree"]).name) for m in renamed] == [
            ("main", "feat-y"),
            ("cms", "feat-y"),
        ]
        assert [Path(m["worktree"]).parent.name for m in renamed] == [
            "shop__worktrees",
            "portal__worktrees",
        ]

    def test_unknown_member_and_missing_agent(self, stack: Stack):
        stack.run("add feat/x -b")
        cwd = stack.worktree(stack.shop, "feat-x")

        result = stack.run("stack send nobody hi", cwd=cwd, expect_fail=True)
        assert "no member 'nobody' (members: cms, portal)" in result.stderr
        result = stack.run("stack send main hi", cwd=cwd, expect_fail=True)
        assert "no member 'main' (members: cms, portal)" in result.stderr
        result = stack.run("stack send portal hi", cwd=cwd, expect_fail=True)
        assert result.exit_code == 5
        assert "No agent running in worktree 'portal'" in result.stderr

    def test_capture_reads_the_member(self, agents: Stack):
        assert isinstance(agents.env, TmuxEnvironment)
        agents.env.send_keys("wm-feat-x-portal", "echo from-$((40 + 2))-portal")
        stabilize_tmux_pane(agents.env, "wm-feat-x-portal")

        result = agents.run("stack capture portal --stack feat/x -n 20")

        assert "from-42-portal" in result.stdout

    def test_wait_reports_members_by_name(self, agents: Stack):
        assert isinstance(agents.env, TmuxEnvironment)
        for window in AGENT_WINDOWS:
            stabilize_tmux_pane(agents.env, window)
        result = agents.run(
            "stack wait cms portal portal --timeout 20",
            cwd=agents.worktree(agents.shop, "feat-x"),
        )
        assert "cms: done" in result.stderr
        assert "portal: done" in result.stderr

        result = agents.run(
            "stack wait portal --status working --timeout 1 --stack feat/x",
            expect_fail=True,
        )
        assert "Timeout waiting for: portal" in result.stderr


class TestStackResurrect:
    def crash(self, stack: Stack) -> None:
        stack.env.stop_server()
        stack.env.start_server()

    @pytest.mark.parametrize("repo", ["cms", "portal"])
    def test_restores_the_whole_stack(self, agents: Stack, repo: str):
        cwd = getattr(agents, repo)
        self.crash(agents)

        result = agents.run("resurrect --dry-run", cwd=cwd)
        assert "would restore 2 worktree(s)" in result.stdout
        assert_window_not_exists(agents.env, "wm-feat-x")

        agents.run("resurrect", cwd=cwd)

        assert isinstance(agents.env, TmuxEnvironment)
        for window in AGENT_WINDOWS:
            assert_window_exists(agents.env, window)
        out = agents.env.tmux(
            ["list-panes", "-a", "-F", "#{window_name} #{pane_start_path}"]
        ).stdout
        assert "feat-x/packages/cms" in out
        result = agents.run("resurrect", cwd=cwd)
        assert "othing to restore" in result.stdout

    def test_restores_recorded_conversation_in_another_repository(
        self, agents: Stack, fake_agent_installer: FakeAgentInstaller
    ):
        portal = agents.worktree(agents.portal, "feat-x").resolve()
        agents.configure(agents.portal, agent="claude", panes=[{"command": "<agent>"}])
        fake_agent_installer.install("claude", '#!/bin/sh\necho "$*" > args-seen\n')
        for path in list_agent_state_files(agents.env):
            state = json.loads(path.read_text())
            if Path(state["workdir"]).resolve() == portal:
                state.update(agent_kind="claude", agent_session_id="portal-session")
                path.write_text(json.dumps(state))
        encoded = re.sub(r"[^A-Za-z0-9-]", "-", str(portal))
        project = agents.env.home_path / ".claude" / "projects" / encoded
        project.mkdir(parents=True, exist_ok=True)
        (project / "portal-session.jsonl").write_text("{}\n")
        self.crash(agents)

        agents.run("resurrect", cwd=agents.cms)

        seen = portal / "args-seen"
        wait_for_file(agents.env, seen, timeout=5)
        assert poll_until(lambda: "--resume portal-session" in seen.read_text())

    def test_member_without_an_agent_comes_along(
        self, stack: Stack, workmux_exe_path: Path
    ):
        panes = [{"focus": True}]
        stack.configure(stack.portal, panes=panes, agent="claude")
        stack.run("add feat/x -b")
        wait_for_window_ready(stack.env, "wm-feat-x-portal")
        mark_agent_state(stack.env, workmux_exe_path, "wm-feat-x-portal", "done")
        assert poll_until(lambda: len(list_agent_state_files(stack.env)) == 1)
        self.crash(stack)

        stack.run("resurrect", cwd=stack.portal)

        assert_window_exists(stack.env, "wm-feat-x")
        assert_window_exists(stack.env, "wm-feat-x-portal")

    @pytest.mark.parametrize("repo", ["cms", "portal"])
    def test_open_windows_are_left_alone(self, agents: Stack, repo: str):
        self.crash(agents)
        agents.run("open feat-x --only -b")

        result = agents.run("resurrect", cwd=getattr(agents, repo))

        assert "skipping (already open)" in result.stdout
        assert "Restored 1 worktree(s): portal/feat-x" in result.stdout
        windows = agents.env.list_windows()
        assert [windows.count(window) for window in AGENT_WINDOWS] == [1, 1]

    def test_stack_that_is_open_is_left_alone(self, agents: Stack):
        result = agents.run("resurrect")

        assert "Nothing to restore" in result.stdout
        assert "feat-x" in result.stdout
        windows = agents.env.list_windows()
        assert [windows.count(window) for window in AGENT_WINDOWS] == [1, 1]

    def test_worktrees_outside_stacks_come_back_as_before(
        self, agents: Stack, workmux_exe_path: Path
    ):
        agents.run("add solo -b --only")
        wait_for_window_ready(agents.env, "wm-solo")
        mark_agent_state(agents.env, workmux_exe_path, "wm-solo", "done")
        assert poll_until(lambda: len(list_agent_state_files(agents.env)) == 3)
        self.crash(agents)

        result = agents.run("resurrect")

        assert "Restored 3 worktree(s)" in result.stdout
        assert_window_exists(agents.env, "wm-solo")

    def test_broken_member_keeps_the_rest_restorable(
        self, agents: Stack, workmux_exe_path: Path
    ):
        agents.run("add solo -b --only")
        wait_for_window_ready(agents.env, "wm-solo")
        mark_agent_state(agents.env, workmux_exe_path, "wm-solo", "done")
        assert poll_until(lambda: len(list_agent_state_files(agents.env)) == 3)
        broken = agents.worktree(agents.portal, "feat-x") / ".workmux.yaml"
        broken.write_text("panes: [\n")
        self.crash(agents)

        result = agents.run("resurrect")

        assert "Stack 'feat/x' skipped" in result.stderr
        assert "Restored 2 worktree(s)" in result.stdout
        assert_window_exists(agents.env, "wm-solo")
        assert_window_exists(agents.env, "wm-feat-x")


class TestStackRebase:
    def setup_stack(self, stack: Stack) -> tuple[Path, Path]:
        stack.run("add feat/x -b")
        shop = stack.worktree(stack.shop, "feat-x")
        portal = stack.worktree(stack.portal, "feat-x")
        for worktree, repo in ((shop, stack.shop), (portal, stack.portal)):
            commit(stack, worktree, f"feature-{repo.name}")
            commit(stack, repo, f"base-{repo.name}")
        return shop, portal

    def test_rebases_every_worktree(self, stack: Stack):
        shop, portal = self.setup_stack(stack)

        result = stack.run("rebase feat-x")

        assert (shop / "base-shop").exists()
        assert (portal / "base-portal").exists()
        assert "cms: rebased onto 'main'" in result.stdout
        assert "portal: rebased onto 'main'" in result.stdout
        result = stack.run("rebase feat-x", cwd=portal)
        assert "cms: already on 'main'" in result.stdout
        assert "portal: already on 'main'" in result.stdout

    def test_conflict_leaves_the_others_rebased_until_the_rerun(self, stack: Stack):
        shop, portal = self.setup_stack(stack)
        commit(stack, portal, "both", "feature")
        commit(stack, stack.portal, "both", "main")

        result = stack.run("rebase feat-x", expect_fail=True)

        assert (shop / "base-shop").exists()
        assert "cms: rebased onto 'main'" in result.stdout
        assert "Rebase stopped on a conflict" in result.stderr
        assert "Not rebased: portal" in result.stderr

        result = stack.run("rebase feat-x", expect_fail=True)
        assert "A rebase is in progress" in result.stderr
        (portal / "both").write_text("resolved")
        stack.git(portal, "add", "both")
        stack.git(portal, "-c", "core.editor=true", "rebase", "--continue")

        result = stack.run("rebase feat-x")
        assert "cms: already on 'main'" in result.stdout
        assert "portal: already on 'main'" in result.stdout
        assert (portal / "base-portal").exists()

    def test_uncommitted_changes_stop_only_their_worktree(self, stack: Stack):
        shop, portal = self.setup_stack(stack)
        (portal / "feature-portal").write_text("changed")

        result = stack.run("rebase feat-x", expect_fail=True)

        assert (shop / "base-shop").exists()
        assert not (portal / "base-portal").exists()
        assert "Not rebased: portal" in result.stderr

    def test_only_rebases_one(self, stack: Stack):
        shop, portal = self.setup_stack(stack)

        stack.run("rebase feat-x --only")

        assert (shop / "base-shop").exists()
        assert not (portal / "base-portal").exists()


class Dashboard:
    """The real dashboard, on the Worktrees tab, in a window of its own."""

    WINDOW = "dash"

    def __init__(self, stack: Stack, cwd: Path, tab: str = "worktrees"):
        assert isinstance(stack.env, TmuxEnvironment)
        self.env = stack.env
        # It takes the directory of the active pane, so it has to be in it, and
        # `stack.run` types into that pane: it is of no use from here on.
        command = f"{stack.exe} dashboard --tab {tab} 2> {self.env.tmp_path}/dash-err"
        self.env.tmux(["new-window", "-n", self.WINDOW, "-c", str(cwd), command])
        self.env.tmux(
            ["resize-window", "-t", self.WINDOW, "-x", "140", "-y", "40"], check=False
        )

    def screen(self) -> str:
        return self.env.capture_pane(self.WINDOW) or ""

    def wait(self, *texts: str) -> str:
        assert poll_until(
            lambda: all(text in self.screen() for text in texts), timeout=10
        ), self.screen()
        return self.screen()

    def press(self, *keys: str) -> None:
        for key in keys:
            self.env.tmux(["send-keys", "-t", self.WINDOW, key])

    def select(self, handle: str) -> None:
        """Move to the row of `handle`."""
        self.wait(handle)
        for _ in range(10):
            if any(
                line.startswith("▌") and f" {handle} " in line
                for line in self.screen().splitlines()
            ):
                return
            before = self.screen()
            self.press("j")
            poll_until(lambda before=before: self.screen() != before, timeout=1)
        raise AssertionError(self.screen())


@pytest.fixture
def open_dashboard(stack: Stack):
    def open_at(cwd: Path, tab: str = "worktrees") -> Dashboard:
        return Dashboard(stack, cwd, tab)

    return open_at


class TestStackDashboard:
    def test_details_name_the_stack(self, stack: Stack, open_dashboard):
        stack.run("add feat/x -b")
        stack.run("add solo -b --only")
        dashboard = open_dashboard(stack.cms)

        dashboard.select("feat-x")
        dashboard.wait("│Stack   cms, portal")
        dashboard.select("solo")
        assert poll_until(lambda: "│Stack   " not in dashboard.screen())

    def test_stack_column_names_feature_and_member(self, stack: Stack, open_dashboard):
        stack.run("add feat/x -b")
        stack.run("add solo -b --only")
        dashboard = open_dashboard(stack.portal)

        screen = dashboard.wait("feat-x", "feat/x:portal")
        header = next(line for line in screen.splitlines() if "#  Project" in line)
        assert "Stack" in header

    def test_stack_column_is_hidden_without_stacks(self, stack: Stack, open_dashboard):
        stack.run("add solo -b --only")
        dashboard = open_dashboard(stack.cms)

        dashboard.wait("solo")
        assert "Stack" not in dashboard.screen()

    def test_agents_tab_has_the_stack_column(self, stack: Stack, open_dashboard):
        # An agent that stays in the foreground, or the dashboard drops it.
        agent = stack.env.tmp_path / "fake-agent"
        agent.write_text(
            "#!/bin/bash\n"
            f"export XDG_STATE_HOME={shlex.quote(stack.env.env['XDG_STATE_HOME'])}\n"
            f"{shlex.quote(str(stack.exe))} set-window-status working </dev/null\n"
            "while :; do sleep 60; done\n"
        )
        agent.chmod(0o755)
        panes = [{"command": str(agent)}]
        stack.configure(stack.cms, panes=panes, stack={"portal": "../../../portal"})
        stack.configure(stack.portal, panes=panes)
        stack.run("add feat/x -b")
        stack.run("add solo -b --only")

        dashboard = open_dashboard(stack.cms, tab="agents")

        screen = dashboard.wait("feat/x:cms", "feat/x:portal", "solo")
        solo = next(line for line in screen.splitlines() if " solo " in line)
        assert "feat/x" not in solo

    def test_remove_takes_the_whole_stack(self, stack: Stack, open_dashboard):
        stack.run("add feat/x -b")
        stack.run("add solo -b --only")
        (stack.portal / ".workmux.yaml").write_text(
            yaml.dump({"pre_remove": ["echo NOISE; echo NOISE >&2"]})
        )
        dashboard = open_dashboard(stack.cms)

        dashboard.select("feat-x")
        dashboard.press("r")
        dashboard.wait("Remove stack feat/x?", "cms", "portal", "Branches will be")
        dashboard.press("y")

        assert poll_until(
            lambda: (
                not stack.worktree(stack.portal, "feat-x").exists()
                and not stack.worktree(stack.shop, "feat-x").exists()
            ),
            timeout=10,
        )
        assert poll_until(
            lambda: "feat/x" not in stack.branches(stack.portal), timeout=5
        )
        assert_window_not_exists(stack.env, "wm-feat-x-portal")
        assert poll_until(lambda: "feat-x" not in dashboard.screen())
        dashboard.wait("solo")
        assert "NOISE" not in dashboard.screen()
        assert (stack.env.tmp_path / "dash-err").read_text() == ""

    def test_remove_keeps_the_dashboards_project(self, stack: Stack, open_dashboard):
        stack.run("add feat/x -b")
        stack.run("add solo -b --only")
        stack.run("add portal-only -b", cwd=stack.portal)
        dashboard = open_dashboard(stack.cms)

        dashboard.select("feat-x")
        dashboard.press("r")
        dashboard.wait("Remove stack feat/x?")
        dashboard.press("y")
        assert poll_until(
            lambda: not stack.worktree(stack.portal, "feat-x").exists(), timeout=10
        )

        # The list is fetched again every 5 seconds: one that comes from the
        # last member's repository shows its worktrees instead.
        assert not poll_until(lambda: "portal-only" in dashboard.screen(), timeout=7)
        assert "solo" in dashboard.screen()

    def test_remove_of_the_dashboards_worktree_goes_to_its_repository(
        self, stack: Stack, open_dashboard
    ):
        stack.run("add feat/x -b")
        stack.run("add solo -b --only")
        stack.run("add portal-only -b", cwd=stack.portal)
        dashboard = open_dashboard(
            stack.worktree(stack.shop, "feat-x") / "packages" / "cms"
        )

        dashboard.select("feat-x")
        dashboard.press("r")
        dashboard.wait("Remove stack feat/x?")
        dashboard.press("y")
        assert poll_until(
            lambda: not stack.worktree(stack.shop, "feat-x").exists(), timeout=10
        )

        assert not poll_until(lambda: "portal-only" in dashboard.screen(), timeout=7)
        assert "solo" in dashboard.screen()

    def test_uncommitted_changes_of_any_member_need_force(
        self, stack: Stack, open_dashboard
    ):
        stack.run("add feat/x -b")
        (stack.worktree(stack.portal, "feat-x") / "README.md").write_text("changed")
        dashboard = open_dashboard(stack.cms)

        dashboard.select("feat-x")
        dashboard.press("r")
        dashboard.wait("uncommitted", "force")
        dashboard.press("y")
        dashboard.wait("Remove stack")
        assert stack.worktree(stack.shop, "feat-x").exists()

        dashboard.press("f")
        dashboard.wait("confirm force")
        dashboard.press("k")
        dashboard.wait("Branches will be kept")
        dashboard.press("y")
        assert poll_until(
            lambda: (
                not stack.worktree(stack.portal, "feat-x").exists()
                and not stack.worktree(stack.shop, "feat-x").exists()
            ),
            timeout=10,
        )
        for repo in (stack.shop, stack.portal):
            assert "feat/x" in stack.branches(repo)

    def test_changes_made_while_the_dialog_is_open_are_kept(
        self, stack: Stack, open_dashboard
    ):
        stack.run("add feat/x -b")
        dashboard = open_dashboard(stack.cms)
        dashboard.select("feat-x")
        dashboard.press("r")
        dashboard.wait("Remove stack")
        (stack.worktree(stack.portal, "feat-x") / "README.md").write_text("changed")

        dashboard.press("y")

        dashboard.wait("portal has uncommitted changes now")
        assert stack.worktree(stack.shop, "feat-x").exists()

    def test_failed_member_is_named(self, stack: Stack, open_dashboard):
        stack.run("add feat/x -b")
        stack.configure(stack.portal, pre_remove=["exit 3"])
        dashboard = open_dashboard(stack.cms)
        dashboard.select("feat-x")
        dashboard.press("r")
        dashboard.wait("Remove stack")

        dashboard.press("y")

        dashboard.wait("Failed to remove the stack", "portal/feat-x")
        assert stack.worktree(stack.portal, "feat-x").exists()

    def test_close_and_open_take_every_window(self, stack: Stack, open_dashboard):
        stack.run("add feat/x -b")
        # Main's window alone is closed, the selected worktree has none.
        stack.run("close feat-x --only")
        dashboard = open_dashboard(stack.cms)
        dashboard.select("feat-x")

        dashboard.press("c")
        assert poll_until(
            lambda: "wm-feat-x-portal" not in stack.env.list_windows(), timeout=10
        )
        dashboard.press("c")
        # Nothing is open: silence, as for a worktree outside stacks.
        assert not poll_until(lambda: "No window" in dashboard.screen(), timeout=2)

        dashboard.press("Enter")
        for window in ("wm-feat-x", "wm-feat-x-portal"):
            assert poll_until(
                lambda window=window: window in stack.env.list_windows(), timeout=10
            )
        assert isinstance(stack.env, TmuxEnvironment)
        out = stack.env.tmux(
            ["list-panes", "-s", "-F", "#{window_name} #{pane_start_path}"]
        ).stdout
        assert "feat-x/packages/cms" in out
        assert stack.env.get_current_window() == "wm-feat-x"

    def test_add_creates_the_whole_stack(self, stack: Stack, open_dashboard):
        stack.configure(
            stack.cms,
            post_create=[MAIN_HOOK, "echo NOISE; echo NOISE >&2"],
            stack={"portal": "../../../portal"},
        )
        dashboard = open_dashboard(stack.cms)
        dashboard.wait("main")
        dashboard.press("a")
        dashboard.wait("Add Worktree")
        dashboard.press("feat/x", "Enter")

        for window in ("wm-feat-x", "wm-feat-x-portal"):
            assert poll_until(
                lambda window=window: window in stack.env.list_windows(), timeout=15
            )
        cms = stack.worktree(stack.shop, "feat-x") / "packages" / "cms"
        assert "PORT=3900" in (cms / "peer.env").read_text()
        record = stack.record(stack.portal, "feat-x")
        assert [member["name"] for member in record["members"]] == ["cms", "portal"]
        dashboard.wait("Created worktree")
        assert "NOISE" not in dashboard.screen()
        assert (stack.env.tmp_path / "dash-err").read_text() == ""

    def test_add_reports_what_is_in_the_way(self, stack: Stack, open_dashboard):
        stack.run("add feat/x -b --only", cwd=stack.portal)
        dashboard = open_dashboard(stack.cms)
        dashboard.wait("main")
        dashboard.press("a")
        dashboard.wait("Add Worktree")
        dashboard.press("feat/x", "Enter")

        dashboard.wait("Failed to create worktree", "portal:")
        assert not stack.worktree(stack.shop, "feat-x").exists()

    def test_add_from_the_root_creates_one_worktree(self, stack: Stack, open_dashboard):
        stack.configure(stack.shop)
        dashboard = open_dashboard(stack.shop)
        dashboard.wait("main")
        dashboard.press("a")
        dashboard.wait("Add Worktree")
        dashboard.press("feat/x", "Enter")

        assert poll_until(lambda: "wm-feat-x" in stack.env.list_windows(), timeout=10)
        assert not stack.worktree(stack.portal, "feat-x").exists()

    def test_sweep_waits_for_every_member(self, stack: Stack, open_dashboard):
        stack.run("add feat/x -b")
        stack.run("add solo -b --only")
        commit(stack, stack.worktree(stack.portal, "feat-x"), "work")
        dashboard = open_dashboard(stack.cms)
        dashboard.wait("feat-x", "solo")

        dashboard.press("R")
        dashboard.wait("[ ] feat/x", "kept by portal: unmerged commits", "[x] solo")
        dashboard.press("Space")
        dashboard.press("Escape")

        stack.git(stack.portal, "merge", "feat/x")
        dashboard.press("R")
        screen = dashboard.wait("[x] feat/x (cms, portal)", "[x] solo")
        assert screen.count("[x]") == 2
        dashboard.press("Enter")

        for repo in (stack.shop, stack.portal):
            assert poll_until(
                lambda repo=repo: not stack.worktree(repo, "feat-x").exists(),
                timeout=10,
            )
        assert poll_until(
            lambda: not stack.worktree(stack.shop, "solo").exists(), timeout=10
        )

    def test_sweep_leaves_out_uncommitted_changes(self, stack: Stack, open_dashboard):
        stack.run("add feat/x -b")
        (stack.worktree(stack.portal, "feat-x") / "README.md").write_text("changed")
        dashboard = open_dashboard(stack.cms)
        dashboard.wait("feat-x")

        dashboard.press("R")

        dashboard.wait("[ ] feat/x", "kept by portal: uncommitted changes")


class TestStackSandbox:
    """What a sandboxed agent asks for runs on the host with a frozen config."""

    @pytest.fixture
    def frozen(self, stack: Stack) -> dict[str, str]:
        stack.run("add feat/x -b")
        path = stack.env.tmp_path / "frozen.json"
        config = {
            "nerdfont": False,
            "panes": [{"command": "sleep 300"}],
            "stack": {"portal": "../../../portal"},
        }
        path.write_text(json.dumps({"version": 1, "config": config}))
        path.chmod(0o600)
        return {"WORKMUX_FROZEN_CONFIG": str(path)}

    def test_close_acts_on_one_worktree(self, stack: Stack, frozen: dict[str, str]):
        stack.run("close -- feat-x", pre_run_env=frozen)

        assert_window_not_exists(stack.env, "wm-feat-x")
        assert_window_exists(stack.env, "wm-feat-x-portal")

    def test_merge_acts_on_one_worktree(self, stack: Stack, frozen: dict[str, str]):
        for repo in (stack.shop, stack.portal):
            commit(stack, stack.worktree(repo, "feat-x"), f"from-{repo.name}")

        stack.run("merge --no-verify --no-hooks -- feat-x", pre_run_env=frozen)

        assert (stack.shop / "from-shop").exists()
        assert not stack.worktree(stack.shop, "feat-x").exists()
        assert not (stack.portal / "from-portal").exists()
        assert stack.worktree(stack.portal, "feat-x").exists()

    def test_rebase_acts_on_one_worktree(self, stack: Stack, frozen: dict[str, str]):
        for repo in (stack.shop, stack.portal):
            commit(stack, repo, f"base-{repo.name}")

        stack.run("rebase -- feat-x", pre_run_env=frozen)

        assert (stack.worktree(stack.shop, "feat-x") / "base-shop").exists()
        assert not (stack.worktree(stack.portal, "feat-x") / "base-portal").exists()

    def test_add_creates_one_worktree(self, stack: Stack, frozen: dict[str, str]):
        stack.run("add other -b", pre_run_env=frozen)

        assert stack.worktree(stack.shop, "other").exists()
        assert "other" not in stack.branches(stack.portal)


AGENT = """
import subprocess, sys, time
subprocess.run([sys.argv[1], "set-window-status", "working"])
time.sleep(300)
"""


class TestStackSidebar:
    def test_members_stand_under_a_header(self, stack: Stack, tmp_path: Path):
        env = stack.env
        assert isinstance(env, TmuxEnvironment)
        # Unix sidebar sockets must fit macOS sockaddr_un, unlike pytest paths.
        env.env["TMPDIR"] = "/tmp"
        env.tmux(["set-environment", "-g", "TMPDIR", "/tmp"])
        config = env.home_path / ".config/workmux/config.yaml"
        config.parent.mkdir(parents=True, exist_ok=True)
        config.write_text(
            "sidebar:\n  git_status: false\n  sort: window\n  group_by: session\n"
            "  width: 40\n  templates:\n    grouped:\n      tiles: ['{primary}']\n"
        )
        script = tmp_path / "agent.py"
        script.write_text(AGENT)
        panes = [{"command": f"exec python3 {script} {stack.exe}"}]
        stack.configure(stack.cms, panes=panes, stack={"portal": "../../../portal"})
        stack.configure(stack.portal, panes=panes)
        stack.run("add feat/x -b")
        stack.run("add solo -b --only")

        env.env["TMUX"] = f"{env.socket_path},0,0"
        assert env.runner_pane_id is not None
        env.env["TMUX_PANE"] = env.runner_pane_id

        def cli(*args: str) -> None:
            env.run_command([str(stack.exe), "sidebar", *args], cwd=stack.cms)

        def shows(pattern: str) -> bool:
            screen = env.tmux(["capture-pane", "-p", "-t", sidebar]).stdout
            return re.search(pattern, screen, re.MULTILINE) is not None

        cli("on")
        try:
            panes_shown = env.tmux(
                ["list-panes", "-t", "test:", "-F", "#{pane_id}"]
            ).stdout.split()
            sidebar = next(pane for pane in panes_shown if pane != env.runner_pane_id)

            tile = r"^▌ \S+ +feat-x +2 *\n▌    \S.* cms *\n▌    \S.* portal *\n"
            assert poll_until(lambda: shows(tile), timeout=10)
            assert shows(r"^▌ \S.* solo *$")

            # Alone in the group, the main agent has its full name again.
            env.tmux(["kill-window", "-t", "wm-feat-x-portal"])
            assert poll_until(lambda: shows(r"^▌ \S.* feat-x *$"), timeout=10)
            assert not shows("cms")
        finally:
            cli("off")


def hook(log: Path, *then: str) -> list[str]:
    """`post_rename` commands that write down what the hook was given."""
    seen = (
        "$WM_STACK_MEMBER $WM_OLD_HANDLE $WM_HANDLE $PWD $WM_CONFIG_DIR "
        "${WM_STACK_DIR_PORTAL:-none}"
    )
    return [f'echo "{seen}" >> {shlex.quote(str(log))}', *then]


class TestStackRenameChecks:
    """What is in the way is found before anything is renamed, and only what
    is really in the way."""

    def assert_untouched(self, stack: Stack) -> None:
        for repo in (stack.shop, stack.portal):
            assert (stack.worktree(repo, "feat-x") / ".git").exists()
            assert not stack.worktree(repo, "feat-y").exists()
            assert "rename" not in stack.record(repo, "feat-x")
        assert_window_exists(stack.env, "wm-feat-x")
        assert_window_exists(stack.env, "wm-feat-x-portal")

    def test_a_locked_member_is_found_first(self, stack: Stack):
        stack.run("add feat-x -b")
        portal = stack.worktree(stack.portal, "feat-x")
        stack.git(stack.portal, "worktree", "lock", str(portal))

        result = stack.run("rename feat-x feat-y --json", expect_fail=True)

        assert result.exit_code == 1
        assert "nothing was renamed" in result.stderr
        plan = json.loads(result.stdout)
        assert plan["problems"] == ["portal: the worktree is locked"]
        assert [member["problems"] for member in plan["members"]] == [
            [],
            ["the worktree is locked"],
        ]
        self.assert_untouched(stack)

    def test_a_branch_in_the_namespace_is_found_first(self, stack: Stack):
        stack.run("add feat-x -b")
        stack.git(stack.portal, "branch", "feat-y/sub", "main")

        result = stack.run("rename feat-x feat-y -b", expect_fail=True)

        assert result.exit_code == 1
        assert "portal: branch 'feat-y/sub' exists" in result.stderr
        self.assert_untouched(stack)
        assert "feat-x" in stack.branches(stack.shop)

    def test_leftover_metadata_of_the_new_name_is_found_first(self, stack: Stack):
        stack.run("add feat-x -b")
        stack.git(stack.portal, "config", "workmux.worktree.feat-y.mode", "session")

        result = stack.run("rename feat-x feat-y", expect_fail=True)

        assert "portal: git config already holds workmux metadata" in result.stderr
        self.assert_untouched(stack)

    def test_the_window_of_a_worktree_named_alike_is_not_in_the_way(self, stack: Stack):
        """`wm-feat-y-2` is the window of the worktree `feat-y-2`, not a second
        window of `feat-y`."""
        stack.run("add feat-x -b")
        stack.run("add feat-y-2 -b", cwd=stack.portal)

        stack.run("rename feat-x feat-y")

        names = set(window_names(stack).values())
        assert {"wm-feat-y", "wm-feat-y-portal", "wm-feat-y-2"} <= names

    def test_a_name_is_taken_in_the_session_of_the_window(self, stack: Stack):
        assert isinstance(stack.env, TmuxEnvironment)
        stack.run("add feat-x -b")
        stack.env.new_session("elsewhere")
        stack.env.tmux(["new-window", "-d", "-t", "elsewhere:", "-n", "wm-feat-y"])
        [session] = [
            line.split()[0]
            for line in stack.env.tmux(
                ["list-windows", "-a", "-F", "#{session_name} #{window_name}"]
            ).stdout.splitlines()
            if line.endswith(" wm-feat-x")
        ]
        stack.env.tmux(["new-window", "-d", "-t", f"{session}:", "-n", "wm-feat-z"])

        # Taken where the windows of the stack are.
        result = stack.run("rename feat-x feat-z", expect_fail=True)
        assert "cms: tmux window 'wm-feat-z' already exists" in result.stderr
        assert "nothing was renamed" in result.stderr
        assert "wm-feat-x" in window_names(stack).values()

        # Taken in another session only.
        stack.run("rename feat-x feat-y")
        assert {"wm-feat-y", "wm-feat-y-portal"} <= set(
            stack.env.list_windows_in_session(session)
        )

    def test_a_member_keeping_its_name_holds_it(self, stack: Stack):
        """The main window was opened as `feat-y-portal` and keeps that name,
        which is what the member's window is to be called."""
        stack.run("add feat-x -b --target-name feat-y-portal")

        result = stack.run("rename feat-x feat-y", expect_fail=True)

        assert "portal: tmux window 'wm-feat-y-portal' already exists" in result.stderr
        assert stack.worktree(stack.shop, "feat-x").exists()

    def test_windows_without_a_token_are_told_by_their_directory(self, stack: Stack):
        """Windows of a workmux that did not mark them: `wm-feat-x-2` is in
        another worktree, and keeps its name."""
        stack.run("add feat-x -b")
        stack.run("add feat-x-2 -b", cwd=stack.portal)
        forget_tokens(stack)

        stack.run("rename feat-x feat-y")

        names = set(window_names(stack).values())
        assert {"wm-feat-y", "wm-feat-y-portal", "wm-feat-x-2"} <= names
        assert "wm-feat-y-2" not in names

    def test_windows_without_a_token_from_run_shell(self, stack: Stack):
        """A key binding runs the command without a pane of its own, and tmux
        takes the newest session for the current one."""
        assert isinstance(stack.env, TmuxEnvironment)
        stack.run("add feat-x -b")
        forget_tokens(stack)
        stack.env.new_session("newest")
        out = stack.env.tmp_path / "run-shell.out"
        script = stack.env.tmp_path / "run-shell.sh"
        script.write_text(
            f"cd {shlex.quote(str(stack.cms))}\n"
            f"{shlex.quote(str(stack.exe))} rename feat-x feat-y"
            f" > {shlex.quote(str(out))} 2>&1\n"
            f"echo exit=$? >> {shlex.quote(str(out))}\n"
        )

        stack.env.tmux(
            ["run-shell", "-t", "test:", f"/bin/sh {shlex.quote(str(script))}"]
        )

        assert "exit=0" in out.read_text(), out.read_text()
        names = set(window_names(stack).values())
        assert {"wm-feat-y", "wm-feat-y-portal"} <= names
        assert not {"wm-feat-x", "wm-feat-x-portal"} & names

    def test_a_refused_rename_marks_no_window(self, stack: Stack):
        assert isinstance(stack.env, TmuxEnvironment)
        stack.run("add feat-x -b")
        forget_tokens(stack, metadata=False)
        stack.worktree(stack.portal, "feat-y").mkdir()

        stack.run("rename feat-x feat-y", expect_fail=True)

        tokens = stack.env.tmux(
            ["list-windows", "-a", "-F", "#{@workmux_token}"]
        ).stdout.split()
        assert tokens == []

    def test_dry_run_shows_every_member_and_changes_nothing(self, stack: Stack):
        stack.run("add feat-x -b")

        result = stack.run("rename feat-x feat-y -b --dry-run --json", cwd=stack.portal)

        plan = json.loads(result.stdout)
        assert set(plan) == {
            "old",
            "new",
            "resumed",
            "mux",
            "problems",
            "stack",
            "members",
        }
        assert set(plan["stack"]) == {"id", "project", "feature"}
        assert plan["stack"]["project"] == "cms"
        assert [(m["name"], m["main"]) for m in plan["members"]] == [
            ("cms", True),
            ("portal", False),
        ]
        cms, portal = plan["members"]
        # First the member the command named, as a single rename tells it.
        assert plan["old"] == portal["old"] and plan["new"] == portal["new"]
        assert Path(plan["new"]["path"]).parent.name == "portal__worktrees"
        assert set(cms["old"]) == {"handle", "path", "dir", "branch"}
        assert cms["old"]["dir"].endswith("/feat-x/packages/cms")
        assert cms["new"]["dir"].endswith("/feat-y/packages/cms")
        assert cms["new"]["branch"] == "feat-y"
        [window] = portal["mux"]["windows"]
        assert (window["name"], window["new_name"]) == (
            "wm-feat-x-portal",
            "wm-feat-y-portal",
        )
        assert plan["problems"] == []
        text = stack.run("rename feat-x feat-y --dry-run").stdout
        assert "Stack member 'portal'" in text
        TestStackRenameChecks.assert_untouched(self, stack)

    def test_json_reports_every_member(self, stack: Stack):
        stack.run("add feat-x -b")

        result = stack.run("rename feat-x feat-y -b --json")

        report = json.loads(result.stdout)
        assert {"steps", "tmux_renamed", "agents_migrated", "stack"} <= set(report)
        assert report["new"]["path"].endswith("shop__worktrees/feat-y")
        for member in report["members"]:
            assert member["steps"]["worktree"] == {"status": "done"}
            assert member["steps"]["branch"] == {"status": "done"}
            assert member["steps"]["mux"] == {"status": "done"}
        assert report["stack"]["feature"] == "feat-y"
        assert "rename" not in stack.record(stack.shop, "feat-y")


class TestStackRenameRecovery:
    """A rename that stopped halfway says so, and the same command finishes
    it."""

    def assert_renamed(self, stack: Stack) -> None:
        for repo in (stack.shop, stack.portal):
            assert stack.worktree(repo, "feat-y").exists()
            assert not stack.worktree(repo, "feat-x").exists()
            record = stack.record(repo, "feat-y")
            assert "rename" not in record
            assert [member["handle"] for member in record["members"]] == ["feat-y"] * 2
        assert_window_exists(stack.env, "wm-feat-y")
        assert_window_exists(stack.env, "wm-feat-y-portal")

    def test_a_move_that_cannot_be_taken_back_is_finished_later(self, stack: Stack):
        stack.run("add feat-x -b")

        # The second member does not move, and the first does not move back.
        result = stack.run(
            "rename feat-x feat-y -b --json",
            expect_fail=True,
            pre_run_env=refusing_moves(
                stack, "portal__worktrees/feat-x", "shop__worktrees/feat-y"
            ),
        )

        assert result.exit_code == 10
        assert "rename_incomplete" in result.stderr
        cms, portal = json.loads(result.stdout)["members"]
        assert cms["steps"]["worktree"]["status"] == "done"
        assert portal["steps"]["worktree"]["status"] == "failed"
        assert stack.worktree(stack.shop, "feat-y").exists()
        assert stack.worktree(stack.portal, "feat-x").exists()
        record = stack.record(stack.shop, "feat-y")
        assert record["rename"]["new_name"] == "feat-y"
        assert [member["handle"] for member in record["members"]] == [
            "feat-y",
            "feat-x",
        ]
        # The whole stack is still one stack, whichever member is asked.
        info = stack.run(
            "stack info --json", cwd=stack.worktree(stack.portal, "feat-x")
        )
        assert len(json.loads(info.stdout)["members"]) == 2

        result = stack.run("rename feat-x feat-y -b --json", cwd=stack.portal)

        cms, portal = json.loads(result.stdout)["members"]
        assert cms["resumed"] and cms["steps"]["worktree"]["status"] == "already"
        assert portal["steps"]["worktree"]["status"] == "done"
        self.assert_renamed(stack)
        assert {"feat-y"} == {
            member["branch"] for member in stack.record(stack.shop, "feat-y")["members"]
        }

    def test_the_command_that_finishes_names_the_branch_as_typed(self, stack: Stack):
        """Another spelling of the name is another branch: the rename is
        finished by the name it was started with, which the record keeps."""
        stack.run("add feat-x -b")

        result = stack.run(
            "rename feat-x feat/Y -b",
            expect_fail=True,
            pre_run_env=refusing_moves(
                stack, "portal__worktrees/feat-x", "shop__worktrees/feat-y"
            ),
        )

        assert result.exit_code == 10
        assert "'workmux rename feat-x feat/Y --branch' again" in result.stderr
        pending = stack.record(stack.shop, "feat-y")["rename"]
        assert pending["new_name"] == "feat-y"
        assert pending["new_branch"] == "feat/Y"

        result = stack.run(
            "rename feat-x feat-y -b", cwd=stack.portal, expect_fail=True
        )

        assert "is not finished" in result.stderr
        assert "'workmux rename feat-x feat/Y --branch'" in result.stderr
        assert "feat-y" not in stack.branches(stack.shop)

        stack.run("rename feat-x feat/Y -b", cwd=stack.portal)

        self.assert_renamed(stack)
        record = stack.record(stack.shop, "feat-y")
        assert record["feature"] == "feat/Y"
        assert {"feat/Y"} == {member["branch"] for member in record["members"]}
        for repo in (stack.shop, stack.portal):
            assert "feat/Y" in stack.branches(repo)

    def test_a_rename_an_older_workmux_left_is_finished(self, stack: Stack):
        """Its record does not say what the branch is to be called: it called
        the branch what it called the worktree."""
        stack.run("add feat-x -b")
        stack.run(
            "rename feat-x feat-y -b",
            expect_fail=True,
            pre_run_env=refusing_moves(
                stack, "portal__worktrees/feat-x", "shop__worktrees/feat-y"
            ),
        )
        path = stack.record_path(stack.shop, "feat-y")
        record = json.loads(path.read_text())
        del record["rename"]["new_branch"]
        path.write_text(json.dumps(record))

        result = stack.run(
            "rename feat-x Feat_Y -b", cwd=stack.portal, expect_fail=True
        )

        assert "'workmux rename feat-x feat-y --branch'" in result.stderr

        stack.run("rename feat-x feat-y -b", cwd=stack.portal)

        self.assert_renamed(stack)
        for repo in (stack.shop, stack.portal):
            assert "feat-y" in stack.branches(repo)

    def test_a_branch_that_did_not_come_back_keeps_the_rename_unfinished(
        self, stack: Stack
    ):
        """The member that failed to move could not get its old branch back
        either: the stack is not where it was, whatever the others did."""
        stack.run("add feat-x -b")

        result = stack.run(
            "rename feat-x feat-y -b --json",
            expect_fail=True,
            pre_run_env=refusing_moves(
                stack, "portal__worktrees/feat-x", branches=("portal:feat-y:feat-x",)
            ),
        )

        assert result.exit_code == 10
        assert "The stack was not renamed" not in result.stderr
        cms, portal = json.loads(result.stdout)["members"]
        assert portal["steps"]["worktree"]["status"] == "failed"
        assert portal["steps"]["branch"]["status"] == "done"
        # The main worktree was taken back, and is not reported as renamed.
        assert cms["steps"]["worktree"]["status"] == "skipped"
        assert cms["steps"]["branch"]["status"] == "skipped"
        assert "feat-y" in stack.branches(stack.portal)
        assert stack.worktree(stack.shop, "feat-x").exists()
        assert "feat-x" in stack.branches(stack.shop)
        record = stack.record(stack.shop, "feat-x")
        assert record["rename"]["new_name"] == "feat-y"
        assert [member["branch"] for member in record["members"]] == [
            "feat-x",
            "feat-y",
        ]

        stack.run("rename feat-x feat-y -b")

        self.assert_renamed(stack)
        for repo in (stack.shop, stack.portal):
            assert "feat-y" in stack.branches(repo)
            assert "feat-x" not in stack.branches(repo)

    def test_a_second_run_keeps_the_suffix_of_an_older_record(self, stack: Stack):
        """A record written before suffixes were kept has none. The first run
        takes it from the names; the second cannot, once the main worktree
        has its new name, and must not write an empty one down."""
        stack.configure(
            stack.cms,
            stack={"portal": {"path": "../../../portal", "suffix": "-api"}},
        )
        stack.run("add feat-x -b")
        path = stack.record_path(stack.shop, "feat-x")
        record = json.loads(path.read_text())
        for member in record["members"]:
            member.pop("suffix", None)
        path.write_text(json.dumps(record))

        # The member does not move, and the main worktree does not move back.
        result = stack.run(
            "rename feat-x feat-y",
            expect_fail=True,
            pre_run_env=refusing_moves(
                stack, "portal__worktrees/feat-x-api", "shop__worktrees/feat-y"
            ),
        )
        assert result.exit_code == 10
        stack.run("rename feat-x feat-y")

        assert stack.worktree(stack.portal, "feat-y-api").exists()
        record = stack.record(stack.portal, "feat-y-api")
        assert [member.get("suffix") for member in record["members"]] == [None, "-api"]
        stack.run("rename feat-y feat-z")
        assert stack.worktree(stack.shop, "feat-z").exists()
        assert stack.worktree(stack.portal, "feat-z-api").exists()

    def test_agent_state_that_was_not_written_is_written_by_the_next_run(
        self, agents: Stack
    ):
        directory = get_agents_dir(agents.env)
        directory.chmod(0o555)
        try:
            result = agents.run("rename feat-x feat-y", expect_fail=True)
        finally:
            directory.chmod(0o755)

        assert result.exit_code == 10
        assert "cms: agent_state" in result.stderr
        assert "'workmux rename feat-x feat-y' again" in result.stderr
        assert agents.worktree(agents.shop, "feat-y").exists()
        assert "rename" in agents.record(agents.shop, "feat-y")

        # The branch is still `feat/x`: the old handle names nothing now.
        result = agents.run("rename feat-x feat-y")

        assert "Finishing the rename of the stack" in result.stdout
        workdirs = [
            json.loads(path.read_text())["workdir"]
            for path in list_agent_state_files(agents.env)
        ]
        assert len(workdirs) == 2
        assert not any("feat-x" in workdir for workdir in workdirs)
        assert "rename" not in agents.record(agents.shop, "feat-y")

    def test_hooks_run_for_every_member_the_main_worktree_last(self, stack: Stack):
        log = stack.env.tmp_path / "hooks.log"
        stack.configure(
            stack.cms, post_rename=hook(log), stack={"portal": "../../../portal"}
        )
        stack.configure(stack.portal, post_rename=hook(log))
        stack.run("add feat-x -b")

        stack.run("rename feat-x feat-y")

        shop = stack.worktree(stack.shop, "feat-y").resolve()
        portal = stack.worktree(stack.portal, "feat-y").resolve()
        assert log.read_text().splitlines() == [
            f"portal feat-x feat-y {portal} {portal} none",
            # In the root of the worktree, as the hook of a single rename.
            f"cms feat-x feat-y {shop} {shop}/packages/cms {portal}",
        ]

    def test_a_failed_hook_is_run_again_and_the_others_are_not(self, stack: Stack):
        log = stack.env.tmp_path / "hooks.log"
        fail = stack.env.tmp_path / "fail"
        failing = f"test ! -e {shlex.quote(str(fail))}"
        stack.configure(
            stack.cms, post_rename=hook(log), stack={"portal": "../../../portal"}
        )
        stack.configure(stack.portal, post_rename=hook(log, failing))
        stack.run("add feat-x -b")
        fail.touch()

        result = stack.run("rename feat-x feat-y -b --json", expect_fail=True)

        assert result.exit_code == 10
        cms, portal = json.loads(result.stdout)["members"]
        assert portal["steps"]["hook"]["status"] == "failed"
        # The main worktree's hook reads what the members' set up.
        assert "not run" in cms["steps"]["hook"]["error"]
        assert [line.split()[0] for line in log.read_text().splitlines()] == ["portal"]

        # Another name or another --branch is another rename.
        for other in ("feat-x feat-z -b", "feat-x feat-y"):
            refused = stack.run(f"rename {other}", expect_fail=True)
            assert refused.exit_code == 1
            assert "is not finished" in refused.stderr
            assert "workmux rename feat-x feat-y --branch" in refused.stderr

        fail.unlink()
        result = stack.run("rename feat-x feat-y -b --json")

        cms, portal = json.loads(result.stdout)["members"]
        assert portal["steps"]["hook"]["status"] == "done"
        assert cms["steps"]["hook"]["status"] == "done"
        assert cms["steps"]["worktree"]["status"] == "already"
        members = [line.split()[0] for line in log.read_text().splitlines()]
        assert members == ["portal", "portal", "cms"]
        self.assert_renamed(stack)

    def test_hooks_that_ran_through_are_not_run_by_the_next_run(self, stack: Stack):
        log = stack.env.tmp_path / "hooks.log"
        fail = stack.env.tmp_path / "fail"
        failing = f"test ! -e {shlex.quote(str(fail))}"
        stack.configure(
            stack.cms,
            post_rename=hook(log, failing),
            stack={"portal": "../../../portal"},
        )
        stack.configure(stack.portal, post_rename=hook(log))
        stack.run("add feat-x -b")
        fail.touch()

        stack.run("rename feat-x feat-y", expect_fail=True)
        fail.unlink()
        result = stack.run("rename feat-x feat-y --json")

        cms, portal = json.loads(result.stdout)["members"]
        assert portal["steps"]["hook"]["status"] == "already"
        members = [line.split()[0] for line in log.read_text().splitlines()]
        assert members == ["portal", "cms", "cms"]

    def test_an_unfinished_stack_can_be_removed(self, stack: Stack):
        """The hook keeps failing; the stack is not stuck with it."""
        stack.configure(stack.portal, post_rename=["false"])
        stack.run("add feat-x -b")
        result = stack.run("rename feat-x feat-y", expect_fail=True)
        assert result.exit_code == 10

        stack.run("rm feat-y")

        stack.assert_nothing_created("feat-x")

    def test_a_member_between_its_names_is_not_passed_over(self, stack: Stack):
        """The process died after it moved a member's metadata and before it
        moved the directory: the directory is `feat-x`, the metadata says
        `feat-y`."""
        stack.configure(stack.portal, post_rename=["false"])
        stack.run("add feat-x -b")
        stack.run("rename feat-x feat-y", expect_fail=True)
        stack.git(
            stack.portal,
            "worktree",
            "move",
            str(stack.worktree(stack.portal, "feat-y")),
            str(stack.worktree(stack.portal, "feat-x")),
        )
        stack.configure(stack.portal)

        for command in ("rm feat-y", "merge feat-y"):
            refused = stack.run(command, expect_fail=True)
            assert "stopped halfway" in refused.stderr
            assert "portal: the directory is at the old path" in refused.stderr
            assert "workmux rename feat-x feat-y" in refused.stderr
        assert stack.worktree(stack.shop, "feat-y").exists()

        stack.run("rename feat-x feat-y", cwd=stack.portal)

        self.assert_renamed(stack)

    def test_from_a_member_with_a_suffix(self, stack: Stack):
        stack.configure(
            stack.cms,
            stack={
                "portal": "../../../portal",
                "ui": {"path": "../ui", "suffix": "-ui"},
            },
        )
        stack.configure(stack.portal, post_rename=["false"])
        stack.run("add feat-x -b")

        result = stack.run("rename feat-x-ui feat-y -b", expect_fail=True)
        assert result.exit_code == 10
        assert "'workmux rename feat-x-ui feat-y --branch' again" in result.stderr
        stack.configure(stack.portal)
        stack.run("rename feat-x-ui feat-y -b")

        assert stack.worktree(stack.shop, "feat-y-ui").exists()
        assert "rename" not in stack.record(stack.shop, "feat-y")
        for window in ("wm-feat-y", "wm-feat-y-ui", "wm-feat-y-portal"):
            assert_window_exists(stack.env, window)

    def test_without_the_main_worktree(self, stack: Stack):
        """The members' windows are named after the main worktree, which is
        gone: the old names are in the record of the rename."""
        assert isinstance(stack.env, TmuxEnvironment)
        stack.configure(stack.portal, post_rename=["false"])
        stack.run("add feat-x -b")
        stack.run("rm feat-x --only")
        forget_tokens(stack)

        result = stack.run(
            "rename feat-x feat-y",
            cwd=stack.portal,
            expect_fail=True,
            pre_run_env={"TMUX": f"{stack.env.tmp_path}/no-such-socket,1,0"},
        )
        assert result.exit_code == 10
        assert_window_exists(stack.env, "wm-feat-x-portal")
        stack.configure(stack.portal)
        stack.run("rename feat-x feat-y", cwd=stack.portal)

        assert_window_exists(stack.env, "wm-feat-y-portal")
        assert_window_not_exists(stack.env, "wm-feat-x-portal")
        record = stack.record(stack.portal, "feat-y")
        assert [member["handle"] for member in record["members"]] == ["feat-y"] * 2

    def test_suffixes_survive_the_main_worktree(self, stack: Stack):
        """The record keeps the suffix. Taken from the names, it came out as
        `-v2-ui` once the main worktree was gone and its branch out of date."""
        stack.configure(
            stack.cms,
            stack={
                "portal": "../../../portal",
                "ui": {"path": "../ui", "suffix": "-ui"},
            },
        )
        stack.run("add feat-x -b")
        stack.run("rm feat-x --only")

        stack.run("rename feat-x feat-x-v2 -b", cwd=stack.portal)
        stack.run("rename feat-x-v2 other -b", cwd=stack.portal)

        assert stack.worktree(stack.portal, "other").exists()
        assert stack.worktree(stack.shop, "other-ui").exists()
        assert "other-ui" in stack.branches(stack.shop)
