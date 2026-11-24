---
title: "stack"
description: Show the worktrees of a stack and talk to their agents
---

Shows the worktrees of a [stack](/guide/stacks/) and addresses their agents by member name. The worktree the stack was created from is the member `main`.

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
