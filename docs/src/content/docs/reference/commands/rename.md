---
title: "rename"
description: Rename a worktree, its tmux window/session, and optionally the branch
---

Renames a worktree's directory, its tmux window or session, and the per-worktree
workmux metadata stored in git config. Optionally also renames the underlying
git branch.

```bash
workmux rename [old-name] <new-name> [--branch] [--dry-run] [--json]
```

In a [stack](/guide/stacks/#renaming), all worktrees are renamed; there is no way to rename one alone. `--dry-run` and `--json` do not support stacks; `workmux stack info --json` tells whether a worktree is in one.

## Arguments

- `[old-name]`: Optional current worktree name (the directory name, or the branch). Defaults to the worktree the current directory is in.
- `<new-name>`: The new handle. This becomes the worktree directory name and the tmux window/session base name. It is slugified like `add --name` (`feat/Auth` becomes `feat-auth`); `--dry-run` shows the result.

## Options

| Flag             | Description                                                                                                           |
| ---------------- | --------------------------------------------------------------------------------------------------------------------- |
| `--branch`, `-b` | Also rename the underlying git branch to match `<new-name>`. Fails if the worktree is on a detached HEAD.             |
| `--dry-run`      | Show what would be renamed and what is in the way, without changing anything. Exits with 1 if anything is in the way. |
| `--json`         | Print the result as JSON (see below). With `--dry-run`, print the plan.                                               |

## What gets renamed

In this order:

1. The local git branch, only when `--branch` is passed
2. `workmux.worktree.<handle>.*` git config entries (e.g. the stored window/session mode)
3. The worktree directory (`git worktree move`)
4. The tmux window or session. Windows are found by the token workmux gives them, in every session, so a window of another worktree with a similar name (`wm-feature-2` of worktree `feature-2`) is left alone. Duplicates of the worktree's own window keep their `-N` suffix. A window or session opened with a name of its own (`--target-name`) keeps it.
5. Agent state files in `$XDG_STATE_HOME/workmux/agents/*.json` (updates `workdir`, `window_name`, `session_name`) and the sandbox container markers of the worktree
6. The `post_rename` hooks run, in the new directory (see [Lifecycle hooks](/guide/configuration/#lifecycle-hooks))

Everything that can be checked is checked first: the target path, another worktree with the new name, the branch (an existing branch, an invalid name, or a branch in its namespace such as `x/y` for `x`), the tmux targets, a lock on the worktree, submodules. If anything is in the way, nothing changes.

If the directory cannot be moved, the branch and the metadata are put back.

## Finishing a rename that stopped halfway

Once the directory has moved, a failure in a later step (the tmux target, agent state, a hook) does not take the rename back. The command exits with code 10, and running the same `workmux rename <old-name> <new-name>` again does what is left: it finds the worktree under its new name, sees in its metadata (`renamed-from`) that it was called `<old-name>`, and finishes the steps that are not done. The hooks run again, so they must be safe to repeat.

## Exit codes

| Code | Meaning                                                                                    |
| ---- | ------------------------------------------------------------------------------------------ |
| 0    | Renamed, or nothing was left to do                                                         |
| 1    | Nothing was changed: something is in the way, or the move failed and was taken back        |
| 2    | Invalid arguments                                                                          |
| 10   | `rename_incomplete`: the worktree is renamed in part; run the same command again to finish |

## JSON output

```json
{
  "old": {
    "handle": "feature-old",
    "path": "/repo__worktrees/feature-old",
    "branch": "feature-old"
  },
  "new": {
    "handle": "feature-new",
    "path": "/repo__worktrees/feature-new",
    "branch": "feature-new"
  },
  "resumed": false,
  "mux": {
    "mode": "window",
    "windows": [
      {
        "id": "@3",
        "session": "main",
        "name": "wm-feature-old",
        "new_name": "wm-feature-new"
      }
    ]
  },
  "problems": [],
  "steps": {
    "branch": { "status": "done" },
    "worktree": { "status": "done" },
    "mux": { "status": "done" },
    "agent_state": { "status": "skipped" },
    "hook": { "status": "failed", "error": "post_rename: ..." }
  },
  "tmux_renamed": 1,
  "agents_migrated": 0
}
```

- `resumed`: the directory had moved already; this run finishes an earlier rename.
- `mux`: `null` when workmux opens no tmux target for the worktree or tmux is not running. In session mode: `{"mode": "session", "name", "new_name", "exists"}`.
- `problems`: why the rename cannot be done; filled by `--dry-run`.
- `steps` (not with `--dry-run`): each is `done`, `already` (an earlier run did it), `skipped` (nothing to do) or `failed` with an `error`.

## Examples

```bash
# Rename a worktree from inside it
workmux rename feature-new

# Rename a specific worktree by name
workmux rename feature-old feature-new

# Also rename the branch to match
workmux rename feature-old feature-new --branch

# See what would happen
workmux rename feature-old feature-new --branch --dry-run --json
```

## Notes

- The main worktree cannot be renamed.
- Rename is non-destructive: uncommitted changes and untracked files survive.
- Programs keep the path they were started in. Restart agents and servers: a running Claude Code no longer finds its directory and goes on in the home directory, and its conversation is not found under the new path.
- Any shell already running inside the old directory will have a stale `$PWD` after the rename. Run `cd` (or `cd <new-path>`) to refresh.
- From a tmux key binding (`run-shell`), pass `old-name` explicitly and run the command from inside the repository: the binding's working directory is not the worktree.
