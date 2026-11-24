---
title: "Stacks"
description: Worktrees of several repositories that make up one feature
---

Some projects only run together with projects from other repositories: a shop and the portal that hosts it, a frontend and its backend. A **stack** gives a feature a worktree in each of them.

## Configuration

List the other projects in the `stack` section of the `.workmux.yaml` of the main one:

```yaml
# shop/packages/cms/.workmux.yaml
stack:
  portal: ../../../portal
```

`workmux add` in that project now creates a worktree in every repository, on the same branch:

```bash
cd shop/packages/cms
workmux add feat/x          # shop and portal
workmux add feat/x --only   # shop alone, an ordinary worktree
```

Each entry is a member name and the directory of its project. A relative path starts at the directory of the config in the main worktree; `~` and absolute paths work too. Names consist of letters, digits, `-` and `_`. The project itself is `main`.

The section only works in a project config, and a member's own `stack` section is not followed.

### Two worktrees of one repository

Git checks a branch out in one worktree only. A member from the same repository as another one needs a suffix for its branch:

```yaml
stack:
  portal: ../../../portal
  ui: { path: ../ui, suffix: -ui } # branch feat/x-ui
```

When the packages are developed together, one worktree with a pane for each dev server is usually simpler.

## What happens

1. Everything is checked first. Nothing is created when a path, a branch or a prompt is wrong.
2. The members' worktrees are created in the order of the config, without windows. Each uses the config of its own project, and its `post_create` hooks run.
3. The main worktree is created as usual. Its hooks run after the members', and find them through `WM_STACK_DIR_<NAME>`.
4. The members' windows open in the background, named `<main window>-<member>`.

When a member or the main worktree cannot be created, the members created so far are removed again. When a hook or a window of the main worktree fails, all worktrees stay.

### Wiring the members together

Servers start only after the main worktree's hooks, so these can tell everyone about everyone. With each project's `post_create` writing its own port to an env file:

```bash
#!/usr/bin/env bash
# Last in post_create of shop/packages/cms. Empty for `workmux add --only`.
[ -n "${WM_STACK_DIR_PORTAL:-}" ] || exit 0

port() { sed -n 's/^PORT=//p' "$1"; }
echo "PORTAL_ORIGIN=http://localhost:$(port "$WM_STACK_DIR_PORTAL/.env")" >>.env.local
echo "CMS_ORIGIN=http://localhost:$(port .env.local)" >>"$WM_STACK_DIR_PORTAL/.env"
```

The variables hold the directory of the member's project inside its worktree. `-` in a name becomes `_`.

## Flags

| Flag                                                                      | In a stack                                                                                                                                                                                      |
| ------------------------------------------------------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `-l, --layout`                                                            | Used by every member that has the layout, the others open their default panes                                                                                                                   |
| `--base`                                                                  | Used in every repository that has it. Other members start from their `base_branch`, then from the main worktree's base if they have it, then from the branch checked out in their main worktree |
| `--name`                                                                  | Used by all, with the member's suffix                                                                                                                                                           |
| `-b`, `-H`, `-F`, `-C`, `-a`, `--parent-session`, `--mode`                | Used by all                                                                                                                                                                                     |
| `-p`, `-P`, `-e`, `--pr`, `-w`, `--fork`, `-c`, `-W`, `--target-name`     | Used by the main worktree                                                                                                                                                                       |
| `--member-prompt <member>=<text>`, `--member-prompt-file <member>=<file>` | Prompt for a member's agent. Can be repeated                                                                                                                                                    |
| `-o, --open-if-exists`                                                    | Opens the windows of the whole stack                                                                                                                                                            |
| `-n`, `--foreach`, several `-a`, `--remote`, `--headless`                 | Refused, pass `--only`                                                                                                                                                                          |

A sandboxed agent that runs `workmux add` gets the main project's worktree alone.
