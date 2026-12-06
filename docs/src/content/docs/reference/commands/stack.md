---
title: "stack"
description: Show the worktrees of a stack and talk to their agents
---

Shows the worktrees of a [stack](/guide/stacks/) and addresses their agents by member name. The worktree the stack was created from is the member named after its project, as the sidebar shows it.

```bash
workmux stack info [name] [--json]
workmux stack ls [--json]
workmux stack send <member> [text] [flags]
workmux stack wait <member>... [flags]
workmux stack capture <member> [-n <lines>]
```

## Choosing the stack

`info` takes a worktree of the current repository or a feature, and defaults to the stack of the current worktree. `send`, `wait` and `capture` use the stack of the current worktree unless `--stack <feature>` names one. When several projects have the feature, write `<project>:<feature>`.

## Commands

| Command   | Description                                                                                                                                                                     |
| --------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `info`    | The members with their repository, branch and directory. `*` marks the worktree the command runs in.                                                                            |
| `ls`      | The stacks of all projects that have worktrees.                                                                                                                                 |
| `send`    | Send a prompt to a member's agent: text, `-f <file>` or stdin, with `--wait`, `--until` and `--timeout`. Refused for the worktree the command runs in. Exit codes as in `send`. |
| `wait`    | Wait until the members' agents reach `--status` (`done` by default), with `--timeout` and `--any`.                                                                              |
| `capture` | Print the last lines of a member's agent, 200 by default.                                                                                                                       |

## JSON output

`ls --json` prints an array of stacks, `info --json` one stack. Scripts may rely on `ls --json`: the fields below stay, and the changelog notes any change to them.

```json
[
  {
    "id": "feat-x-3f9a12bc",
    "project": "shop",
    "feature": "feat/x",
    "members": [
      {
        "name": "shop",
        "main": true,
        "repository": "web-ui",
        "handle": "feat-x",
        "branch": "feat/x",
        "worktree": "/Users/user/code/web-ui__worktrees/feat-x",
        "dir": "/Users/user/code/web-ui__worktrees/feat-x/packages/shop",
        "is_current": false
      }
    ]
  }
]
```

- `id`: Stays the same while the stack exists, also across `rename`.
- `project`: Name of the project the stack was created from.
- `feature`: Branch of the main worktree.
- `members`: The main worktree first, then the members in the order of the config. Only worktrees that still exist and still belong to the stack are listed, and a stack without them is left out.
- `members[].name`: Member name, the project's for the main worktree. A stack created before the main worktree took the project's name, from a config with a member of that name, keeps `main` for it.
- `members[].main`: Whether this is the worktree the stack was created from. It comes first while it exists.
- `members[].repository`: Folder name of the member's main worktree, empty when git cannot tell it.
- `members[].handle`: Name of the member's worktree, as other workmux commands take it.
- `members[].branch`: Branch checked out in the worktree, `null` on a detached HEAD.
- `members[].worktree`: Absolute path of the worktree root, as it was given when the stack was created. It may go through a symlink, so compare it with other paths after resolving both.
- `members[].dir`: Absolute path of the member's project inside the worktree.
- `members[].is_current`: Whether the command runs in this worktree. It depends on the current directory and is not part of the stable fields.

`ls` reads the stacks of all projects from the workmux state directory, so the output does not depend on the directory it runs in, apart from `is_current`. It asks git about each member, but reads no project config and does not ask the multiplexer.

## Examples

```bash
# Where is the code of the other members?
workmux stack info --json

# Ask the portal's agent and wait for the answer
workmux stack send portal "which endpoint serves the cart?" --wait
workmux stack capture portal -n 40

# From anywhere
workmux stack send portal "rebase on main" --stack feat/x
```
