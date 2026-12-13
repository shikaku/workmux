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

In a [stack](/guide/stacks/#renaming), all worktrees are renamed; there is no way to rename one alone. See [Stacks](#stacks) below for what differs.

## Arguments

- `[old-name]`: Optional current worktree name (the directory name, or the branch). Defaults to the worktree the current directory is in.
- `<new-name>`: The new name. Its slug is the new handle: the worktree directory name and the tmux window/session base name (`feat/Auth` becomes `feat-auth`, as with `add --name`). With `--branch` the branch gets the name as it was typed (`feat/Auth`). `--dry-run` shows both.

## Options

| Flag             | Description                                                                                                           |
| ---------------- | --------------------------------------------------------------------------------------------------------------------- |
| `--branch`, `-b` | Also rename the git branch, to `<new-name>` exactly as typed. Fails if the worktree is on a detached HEAD.            |
| `--dry-run`      | Show what would be renamed and what is in the way, without changing anything. Exits with 1 if anything is in the way. |
| `--json`         | Print the result as JSON (see below). With `--dry-run`, print the plan.                                               |

## What gets renamed

In this order:

1. The local git branch, only when `--branch` is passed
2. `workmux.worktree.<handle>.*` git config entries (e.g. the stored window/session mode)
3. The worktree directory (`git worktree move`)
4. The tmux window or session. Windows are found by the token workmux gives them, in every session, so a window of another worktree with a similar name (`wm-feature-2` of worktree `feature-2`) is left alone. Windows of an older workmux have no token: they are taken for the worktree's when they have its name and are in its directory, and are given the token. Duplicates of the worktree's own window keep their `-N` suffix. A window or session opened with a name of its own (`--target-name`) keeps it.
5. Agent state files in `$XDG_STATE_HOME/workmux/agents/*.json` (updates `workdir`, `window_name`, `session_name`) and the sandbox container markers of the worktree
6. The `post_rename` hooks run, in the new directory (see [Lifecycle hooks](/guide/configuration/#lifecycle-hooks))

Everything that can be checked is checked first: the target path, another worktree with the new name, the branch (an existing branch, an invalid name, or a branch in its namespace such as `x/y` for `x`, unless `x/y` is the branch that is renamed), the tmux targets, a lock on the worktree, submodules. If anything is in the way, nothing changes.

A window name is taken only in the session the window is in. Two windows without a token that both have the worktree's name are in the way: workmux cannot tell which one is the worktree's. So is an open window or tab in a backend that cannot rename one (all but tmux and rex): close it first. Those backends know a window by its name alone: one named after another worktree (`wm-feature-2` of the worktree `feature-2`) is that worktree's.

If the directory cannot be moved, the branch and the metadata are put back.

## The branch

`workmux rename old fix/test_1 --branch` names the branch `fix/test_1` and the directory and the window `fix-test-1`, as `workmux add fix/test_1` does. Without `--branch` the branch keeps its name, and `<new-name>` need not be one a branch can have.

The name must be one git takes for a branch, written out: a shorthand such as `@{-1}` is refused. A name that is not valid, or is taken, or is blocked by a branch in its namespace, is a problem of the plan: nothing changes.

When the slug of `<new-name>` is the handle the worktree has, the branch alone is renamed, to whatever was typed. On the worktree `fix-test-1` with the branch `fix/test_1`:

- `workmux rename fix-test-1 fix/test_2 --branch` is another worktree name too, so everything is renamed;
- `workmux rename fix-test-1 fix/test.1 --branch` renames the branch to `fix/test.1` and moves nothing;
- `workmux rename fix-test-1 fix-test-1 --branch` renames the branch to `fix-test-1`: the handle is a name like any other;
- `workmux rename fix-test-1 fix/test_1 --branch` has nothing to rename and exits with 1.

## Finishing a rename that stopped halfway

Once the directory has moved, a failure in a later step (the tmux target, agent state, a hook) does not take the rename back. The command exits with code 10 and prints the command to run again. With `--branch`, `<new-name>` must be spelled as it was the first time: another spelling with the same slug finishes the rename too, and renames the branch to that spelling. Running the same `workmux rename <old-name> <new-name>` again does what is left: it finds the worktree under its new name, sees in its metadata (`renamed-from`) that it was called `<old-name>`, and finishes the steps that are not done. The hooks run again, so they must be safe to repeat.

The command may be the one that was typed the first time:

- with the worktree's old branch as `<old-name>`;
- with one argument, from inside the worktree at its new path;
- a rename of the branch alone (`workmux rename <name> <new-name> --branch`, where the slug of `<new-name>` is `<name>`): nothing moves, and the same mark is written for it.

While a rename is not finished, the worktree's metadata holds the command that finishes it (`rename-pending`). Until then:

- with one argument inside a worktree that the rename has moved, any `<new-name>` whose slug is the worktree's new name goes on with that rename, whatever the branch is to be called;
- another rename of the worktree is refused, with the command to run first: it would take the place of the first one, and what is left of that could not be found any more. The same command is not refused, also when it was killed before it changed anything;
- once something is at the old path again, no command finishes the rename, and it is not waited for.

`rename-pending` is taken off when every step is done. `renamed-from` stays, so the same command once more exits with 0 and runs the hooks again. Inside a worktree whose rename is finished, one argument with `--branch` and another `<new-name>` of the same slug is a new name for its branch, and no rename to finish. An `<old-name>` that is the branch of another worktree by then names that worktree and no finished rename.

A rename that was killed between the metadata and the directory has its metadata under `<new-name>` and its directory at the old path. The same command goes on from there.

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
    "branch": "feature/new"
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

- `new.branch`: with `--branch`, `<new-name>` as it was typed; otherwise the branch the worktree is on. `new.handle` is the slug of `<new-name>`. When the two handles are the same and the branches differ, the branch alone is renamed.
- `resumed`: the directory had moved already; this run finishes an earlier rename.
- `mux`: `null` when workmux opens no tmux target for the worktree or tmux is not running. In session mode: `{"mode": "session", "name", "new_name", "exists"}`.
- `problems`: why the rename cannot be done. A refused rename prints the plan with them, with or without `--dry-run`, and exits with 1.
- `steps` (not with `--dry-run`): each is `done`, `already` (an earlier run did it), `skipped` (nothing to do) or `failed` with an `error`.

## Stacks

`workmux rename` on a worktree of a [stack](/guide/stacks/#renaming) renames every member. `<new-name>` is what the main worktree is to be called, whichever member `[old-name]` names. With `--branch` the main worktree's branch gets `<new-name>` as it was typed, and each other member's branch that name with the member's suffix (`fix/test_1-ui`); the handles are the slugs of those.

The order differs: the branches, metadata and directories of all members first, then the windows or sessions, agent state and hooks of all members. If a member cannot be moved, the members moved before it are moved back.

| Code | Meaning for a stack                                                                                                             |
| ---- | ------------------------------------------------------------------------------------------------------------------------------- |
| 0    | Every member is renamed                                                                                                         |
| 1    | Nothing was changed: something is in the way, or a move failed and every member is back where it was                            |
| 10   | `rename_incomplete`: a move could not be taken back, or a step after the moves failed. Run the same command again to finish it. |

A rename that is not finished is kept in the stack's record, with every member's names on both sides. The same command, run again in a repository of the stack, goes on from wherever each member is, and only forward. It is found by what the member was called before (`<old-name>`, or its old branch). Another `<new-name>` or another `--branch` is refused, with the command that finishes the rename; with `--branch`, so is another spelling of the same `<new-name>`, which would be another branch. Until it is finished, `rm`, `merge` and `rebase` work on the stack as usual, unless a member stopped between its names (its directory moved and its metadata did not, or the other way round): then they name the command to run first.

The `post_rename` hooks run for each member whose directory or branch was renamed, from the config of its own project, in the root of its new worktree, with the variables of the single rename and:

- `WM_STACK_MEMBER`: the member's name
- `WM_CONFIG_DIR`: the directory of the member's project in the new worktree
- `WM_STACK_DIR_<NAME>`: the new project directory of each other member, for the main worktree's hooks

The members' hooks run first and the main worktree's last. A failed hook does not stop the other members' hooks; the main worktree's then waits for the next run. A member whose hooks ran through is not run again by that run, unless the process stopped right after them, so hooks must still be safe to repeat.

The JSON output is that of a single rename for the member the command named, followed by the stack and all its members:

```json
{
  "old": {
    "handle": "feat-x",
    "path": "/shop__worktrees/feat-x",
    "dir": "/shop__worktrees/feat-x/packages/cms",
    "branch": "feat-x"
  },
  "new": {
    "handle": "feat-y",
    "path": "...",
    "dir": "...",
    "branch": "feat-x"
  },
  "resumed": false,
  "mux": { "mode": "window", "windows": [] },
  "problems": [],
  "steps": {
    "branch": { "status": "skipped" },
    "worktree": { "status": "done" }
  },
  "tmux_renamed": 1,
  "agents_migrated": 0,
  "stack": { "id": "feat-x-b7325cc4", "project": "cms", "feature": "feat-x" },
  "members": [
    { "name": "cms", "main": true, "old": {}, "new": {}, "steps": {} },
    { "name": "portal", "main": false, "old": {}, "new": {}, "steps": {} }
  ]
}
```

- `stack` is there for a stack only.
- `dir` is the directory of the member's project inside the worktree; `path` is the worktree's root.
- `members` are all members, each with the fields of a single rename, `name` and `main`.
- `problems` at the top are those of every member, each with the member's name in front. A member's own are in `members`.
- The exit code is 10 when a step of any member failed, also when those of the named member are all done.

## Examples

```bash
# Rename a worktree from inside it
workmux rename feature-new

# Rename a specific worktree by name
workmux rename feature-old feature-new

# Also rename the branch
workmux rename feature-old feature-new --branch

# The branch as typed, the directory and the window by its slug (feature-new)
workmux rename feature-old feature/new --branch

# See what would happen
workmux rename feature-old feature/new --branch --dry-run --json
```

## Notes

- The main worktree cannot be renamed.
- Rename is non-destructive: uncommitted changes and untracked files survive.
- Programs keep the path they were started in. Restart agents and servers: a running Claude Code no longer finds its directory and goes on in the home directory, and its conversation is not found under the new path.
- Any shell already running inside the old directory will have a stale `$PWD` after the rename. Run `cd` (or `cd <new-path>`) to refresh.
- From a tmux key binding (`run-shell`), pass `old-name` explicitly and run the command from inside the repository: the binding's working directory is not the worktree.
