"""Fork: jump labels in the sidebar through the real CLI, daemon and TUI."""

from pathlib import Path

import pytest

from .conftest import TmuxEnvironment, poll_until
from .test_popup_navigation import attached_client

pytestmark = pytest.mark.tmux_only


def test_hint_jumps_to_a_labeled_agent_and_esc_goes_back(
    mux_server: TmuxEnvironment, workmux_exe_path: Path, repo_path: Path
):
    env = mux_server
    # Unix sidebar sockets must fit macOS sockaddr_un, unlike pytest paths.
    env.env["TMPDIR"] = "/tmp"
    env.tmux(["set-environment", "-g", "TMPDIR", "/tmp"])
    config = env.home_path / ".config/workmux/config.yaml"
    config.parent.mkdir(parents=True, exist_ok=True)
    config.write_text(
        "sidebar:\n  git_status: false\n  sort: window\n  hint_keys: xy\n"
    )
    env.env["TMUX"] = f"{env.socket_path},0,0"
    runner = env.runner_pane_id
    assert runner is not None
    env.tmux(["rename-window", "-t", runner, "alpha"])
    window, other = env.tmux(
        [
            "new-window",
            "-d",
            "-n",
            "beta",
            "-P",
            "-F",
            "#{window_id} #{pane_id}",
            "-c",
            str(repo_path),
        ]
    ).stdout.split()

    def run(*args: str, pane: str = runner):
        env.env["TMUX_PANE"] = pane
        result = env.run_command(
            [str(workmux_exe_path), *args], cwd=repo_path, check=False
        )
        assert result.returncode == 0, result.stderr
        return result

    def active_pane(target: str) -> str:
        """The focused pane of the window `target` is in."""
        listing = env.tmux(
            ["list-panes", "-t", target, "-F", "#{pane_active} #{pane_id}"]
        ).stdout
        return next(line.split()[1] for line in listing.splitlines() if line[0] == "1")

    with attached_client(env):
        run("sidebar", "on")
        try:
            run("set-window-status", "working", pane=runner)
            run("set-window-status", "working", pane=other)
            sidebar = next(
                line.split()[0]
                for line in env.tmux(
                    ["list-panes", "-t", runner, "-F", "#{pane_id} #{@workmux_role}"]
                ).stdout.splitlines()
                if line.endswith(" sidebar")
            )

            def screen() -> str:
                return env.tmux(["capture-pane", "-p", "-t", sidebar]).stdout

            def labeled(label: str, name: str) -> bool:
                return any(
                    line.startswith(f"▌ {label}") and name in line
                    for line in screen().splitlines()
                )

            assert poll_until(
                lambda: "alpha" in screen() and "beta" in screen(), timeout=10
            )

            # Esc gives the focus back to the pane the labels came from. The
            # agent of this window gets no label: the first one goes to beta.
            run("sidebar", "hint")
            assert poll_until(lambda: labeled("x", "beta"), timeout=5), screen()
            assert not any(
                line.startswith(("▌ x", "▌ y")) and "alpha" in line
                for line in screen().splitlines()
            ), screen()
            assert active_pane(runner) == sidebar
            env.tmux(["send-keys", "-t", sidebar, "Escape"])
            assert poll_until(lambda: active_pane(runner) == runner, timeout=5)
            assert poll_until(lambda: "esc" not in screen().splitlines()[-1])

            # Run twice, the labels start over instead of going away.
            run("sidebar", "hint")
            assert poll_until(lambda: labeled("x", "beta"), timeout=5), screen()
            run("sidebar", "hint")
            assert poll_until(lambda: "esc" in screen().splitlines()[-1], timeout=5), (
                screen()
            )
            assert labeled("x", "beta"), screen()
            env.tmux(["send-keys", "-t", sidebar, "Escape"])
            assert poll_until(lambda: active_pane(runner) == runner, timeout=5)

            # A window zoomed on its pane is zoomed again on the way back.
            def zoomed() -> bool:
                return (
                    env.tmux(
                        ["display-message", "-p", "-t", runner, "#{window_zoomed_flag}"]
                    ).stdout.strip()
                    == "1"
                )

            env.tmux(["resize-pane", "-Z", "-t", runner])
            assert zoomed()
            run("sidebar", "hint")
            assert poll_until(lambda: labeled("x", "beta"), timeout=5), screen()
            assert not zoomed()
            # Run again from the same pane: it still remembers the zoom.
            run("sidebar", "hint")
            assert poll_until(lambda: "esc" in screen().splitlines()[-1], timeout=5), (
                screen()
            )
            env.tmux(["send-keys", "-t", sidebar, "Escape"])
            assert poll_until(zoomed, timeout=5)
            assert active_pane(runner) == runner
            env.tmux(["resize-pane", "-Z", "-t", runner])

            # A label goes to its agent, in another window.
            run("sidebar", "hint")
            assert poll_until(lambda: labeled("x", "beta"), timeout=5), screen()
            env.tmux(["send-keys", "-t", sidebar, "x"])
            assert poll_until(
                lambda: (
                    env.tmux(
                        ["display-message", "-p", "#{window_id} #{pane_id}"]
                    ).stdout.split()
                    == [window, other]
                ),
                timeout=5,
            )
            # The window left behind gets its own pane back from the sidebar.
            assert poll_until(lambda: active_pane(runner) == runner, timeout=5)
        finally:
            run("sidebar", "off")


def test_hint_without_a_sidebar_leaves_the_focus(
    mux_server: TmuxEnvironment, workmux_exe_path: Path, repo_path: Path
):
    env = mux_server
    env.env["TMUX"] = f"{env.socket_path},0,0"
    runner = env.runner_pane_id
    assert runner is not None
    env.env["TMUX_PANE"] = runner

    result = env.run_command(
        [str(workmux_exe_path), "sidebar", "hint"], cwd=repo_path, check=False
    )

    assert result.returncode == 0, result.stderr
    listing = env.tmux(["list-panes", "-t", runner, "-F", "#{pane_active} #{pane_id}"])
    assert f"1 {runner}" in listing.stdout.splitlines()
