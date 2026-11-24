"""Integration tests for stacks: worktrees of several repositories as one feature."""

import json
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
)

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

    def record(self, repo: Path, handle: str) -> dict[str, Any]:
        stack_id = self.git(repo, "config", f"workmux.worktree.{handle}.stack")
        state = Path(self.env.env["XDG_STATE_HOME"]) / "workmux" / "stacks"
        return json.loads((state / f"{stack_id}.json").read_text())

    def configure(self, directory: Path, **config: Any) -> None:
        directory.mkdir(parents=True, exist_ok=True)
        config = {"nerdfont": False, "panes": [{"command": "sleep 300"}], **config}
        (directory / ".workmux.yaml").write_text(yaml.dump(config, sort_keys=False))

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
    # Untracked configs, as in the repositories stacks were made for.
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
        assert [member["name"] for member in record["members"]] == ["main", "portal"]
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
        assert [member["name"] for member in members] == ["main", "portal", "ui"]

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
            "ui: shares the repository 'shop' with 'main'",
            "portal: a worktree for branch 'feat/x' already exists",
            "no stack member 'nobody'",
            "--only",
        ):
            assert problem in result.stderr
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
