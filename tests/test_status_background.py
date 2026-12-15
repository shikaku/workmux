"""Fork: status hooks of Claude Code's background work, and `status_command`.

The hooks of a conversation moved to the background run in Claude's daemon:
they carry no TMUX_PANE, and their processes descend from no pane, or from
another window's. Here they run from the test process.
"""

import json
import os
import shlex
import shutil
import subprocess
import time
from pathlib import Path

import pytest

from .conftest import TmuxEnvironment, poll_until
from .support.agent_state import (
    get_state_dir,
    list_agent_state_files,
    read_agent_state,
)

pytestmark = pytest.mark.tmux_only


class Hooks:
    """Runs workmux the way Claude's hooks do."""

    def __init__(self, env: TmuxEnvironment, exe: Path):
        self.env = env
        self.exe = exe
        real_tmux = shutil.which("tmux", path=os.environ.get("PATH", ""))
        assert real_tmux is not None, "tmux binary not found"
        env.install_script(
            env.fake_bin_dir / "tmux",
            "#!/bin/sh\n"
            f'exec {shlex.quote(real_tmux)} -S {shlex.quote(str(env.socket_path))} "$@"\n',
        )
        self.transcripts = env.tmp_path / "transcripts"
        self.transcripts.mkdir()
        self.jobs = env.tmp_path / "jobs"

    def window(self, command: str, name: str = "agent") -> str:
        return self.env.tmux(
            ["new-window", "-d", "-n", name, "-P", "-F", "#{pane_id}", command]
        ).stdout.strip()

    def pane(self, name: str = "agent") -> str:
        pane = self.window("exec sleep 600", name)
        query = ["display-message", "-p", "-t", pane, "#{pane_current_command}"]
        # A record is bound to the command the pane runs.
        assert poll_until(
            lambda: self.env.tmux(query).stdout.strip() == "sleep", timeout=5.0
        )
        return pane

    def run(
        self,
        *args: str,
        session: str,
        pane: str | None = None,
        job: str | None = None,
        **fields,
    ) -> None:
        env = self.env.env.copy()
        for name in ("TMUX", "TMUX_PANE", "CLAUDE_JOB_DIR"):
            env.pop(name, None)
        env["WORKMUX_BACKEND"] = "tmux"
        if pane:
            env["TMUX"] = f"{self.env.socket_path},1,0"
            env["TMUX_PANE"] = pane
        if job:
            env["CLAUDE_JOB_DIR"] = str(self.jobs / job)
        result = subprocess.run(
            [str(self.exe), *args],
            cwd=self.env.tmp_path,
            env=env,
            input=json.dumps(
                {
                    "session_id": session,
                    "transcript_path": str(self.transcripts / f"{session}.jsonl"),
                    **fields,
                }
            ),
            text=True,
            capture_output=True,
            check=False,
        )
        assert result.returncode == 0, result.stderr

    def status(self, status: str, **kwargs) -> None:
        self.run("set-window-status", status, **kwargs)

    def continued(self, previous: str, session: str) -> None:
        record = {
            "type": "continued-in",
            "sessionId": previous,
            "continuedInSessionId": session,
        }
        path = self.transcripts / f"{previous}.jsonl"
        path.write_text(json.dumps(record) + "\n")

    def agents(self) -> dict[str, tuple[str | None, str | None]]:
        """Status and session by pane."""
        states = [read_agent_state(path) for path in list_agent_state_files(self.env)]
        return {
            state["pane_key"]["pane_id"]: (state["status"], state["agent_session_id"])
            for state in states
        }

    def known_jobs(self) -> dict[str, str]:
        directory = get_state_dir(self.env) / "claude-jobs"
        if not directory.exists():
            return {}
        return {path.name: path.read_text() for path in directory.iterdir()}


@pytest.fixture
def hooks(mux_server: TmuxEnvironment, workmux_exe_path: Path) -> Hooks:
    return Hooks(mux_server, workmux_exe_path)


def test_done_is_working_while_a_subagent_runs(hooks: Hooks):
    pane = hooks.pane()
    running = [{"id": "1", "type": "subagent", "status": "running"}]
    hooks.status("done", session="s", pane=pane, background_tasks=running)
    assert hooks.agents() == {pane: ("working", "s")}

    server = [{"id": "2", "type": "shell", "status": "running"}]
    hooks.status("done", session="s", pane=pane, background_tasks=server)
    assert hooks.agents() == {pane: ("done", "s")}


def test_background_session_is_found_by_its_transcript(hooks: Hooks):
    pane = hooks.pane()
    other = hooks.pane(name="other")
    hooks.status("working", session="old", pane=pane)
    hooks.status("working", session="elsewhere", pane=other)
    hooks.continued("old", "new")

    hooks.status("done", session="new", job="job1")
    assert hooks.agents() == {pane: ("done", "new"), other: ("working", "elsewhere")}

    # An unattended background session belongs to no pane.
    hooks.status("waiting", session="unrelated", job="job2")
    assert hooks.agents() == {pane: ("done", "new"), other: ("working", "elsewhere")}
    assert hooks.known_jobs() == {"job1": "new"}


def test_ignored_hook_does_not_rebind_a_background_job(hooks: Hooks):
    pane = hooks.pane()
    hooks.status("working", session="old", pane=pane)
    hooks.continued("old", "new")
    hooks.status("working", session="new", job="job1")
    assert hooks.known_jobs() == {"job1": "new"}

    hooks.env.tmux(["set-option", "-p", "-t", pane, "@workmux_role", "sidebar"])
    hooks.run("register-agent", session="ignored", job="job1")
    assert hooks.known_jobs() == {"job1": "new"}


def test_background_session_keeps_its_pane_after_clear(hooks: Hooks):
    pane = hooks.pane()
    hooks.status("working", session="old", pane=pane)
    hooks.continued("old", "new")
    hooks.status("done", session="new", job="job1")

    # `/clear` inside the job: a new session that continues nothing.
    hooks.run("register-agent", session="cleared", job="job1")
    assert hooks.agents() == {pane: (None, "cleared")}
    hooks.status("working", session="cleared", job="job1")
    assert hooks.agents() == {pane: ("working", "cleared")}
    assert hooks.known_jobs() == {"job1": "cleared"}

    # Another session takes the pane over, so the job has lost it.
    hooks.run("register-agent", session="fresh", pane=pane)
    hooks.status("done", session="cleared-again", job="job1")
    assert hooks.agents() == {pane: (None, "fresh")}


def test_background_session_is_found_by_claude_attach(hooks: Hooks):
    """A pane without a record, as `claude attach` opens it."""
    # A process listed as `claude attach job1`.
    (hooks.env.tmp_path / "attach").write_text("sleep 600; :\n")
    attach = f"cd {shlex.quote(str(hooks.env.tmp_path))}; exec -a claude bash attach"
    pane = hooks.window(f"exec bash -c {shlex.quote(f'{attach} job1')}")

    def attached() -> bool:
        listed = subprocess.run(
            ["ps", "-axo", "command="], capture_output=True, text=True, check=True
        )
        return "claude attach job1" in listed.stdout.splitlines()

    assert poll_until(attached, timeout=5.0)
    hooks.status("working", session="s2", job="job2")
    assert hooks.agents() == {}
    hooks.status("working", session="s1", job="job1")
    assert hooks.agents() == {pane: ("working", "s1")}

    # A second pane shows the job, but the first one is bound by now.
    hooks.window(f"exec bash -c {shlex.quote(f'{attach} job1')}", name="second")
    hooks.status("done", session="s1", job="job1")
    assert hooks.agents() == {pane: ("done", "s1")}


def test_status_command_gets_every_update(hooks: Hooks):
    log = hooks.env.tmp_path / "status-command.log"
    config = hooks.env.home_path / ".config" / "workmux" / "config.yaml"
    config.parent.mkdir(parents=True, exist_ok=True)
    script = (
        'echo "$WORKMUX_STATUS|$WORKMUX_PANE|$WORKMUX_AGENT|$WORKMUX_MESSAGE"'
        f" >> {shlex.quote(str(log))}"
    )
    settings = json.loads(config.read_text()) if config.exists() else {}
    config.write_text(json.dumps({**settings, "status_command": script}))
    pane = hooks.pane()

    def updated(status: str, expected: str, **fields) -> None:
        log.unlink(missing_ok=True)
        hooks.status(status, session="s", pane=pane, **fields)
        assert poll_until(lambda: log.exists() and log.read_text() != "", timeout=5.0)
        assert log.read_text() == f"{expected}\n"

    asks = {"message": "may I?"}
    answers = {"last_assistant_message": 'It\'s "done" $HOME `x`'}
    running = [{"type": "subagent", "status": "running"}]
    updated("working", f"working|{pane}||", **asks, **answers)
    updated("waiting", f"waiting|{pane}||may I?", **asks, **answers)
    updated("done", f'done|{pane}||It\'s "done" $HOME `x`', **asks, **answers)
    updated("done", f"working|{pane}||", **answers, background_tasks=running)
    updated("clear", f"clear|{pane}||")


def test_status_command_does_not_hold_the_hook(hooks: Hooks):
    marker = hooks.env.tmp_path / "started"
    config = hooks.env.home_path / ".config" / "workmux" / "config.yaml"
    config.parent.mkdir(parents=True, exist_ok=True)
    script = f"touch {shlex.quote(str(marker))}; sleep 20"
    config.write_text(json.dumps({"status_command": script}))
    pane = hooks.pane()

    started = time.monotonic()
    hooks.status("done", session="s", pane=pane)
    assert time.monotonic() - started < 10
    assert poll_until(marker.exists, timeout=5.0)
