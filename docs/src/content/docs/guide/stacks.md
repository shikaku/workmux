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

Each entry is a member name and the directory of its project. A relative path starts at the directory of the config in the main worktree; `~` and absolute paths work too. Names consist of letters, digits, `-` and `_`. The project itself is a member too, under its own name: the folder of its config (`cms` for `packages/cms`), or the repository's for a config at its root. No other member may take that name, nor `main`.

The section only works in a project config, and a member's own `stack` section is not followed.

`a` in the [dashboard](/guide/dashboard/) does the same as `workmux add` in the directory the dashboard was opened in, or in the root of the project chosen with `p`.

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

## Working with a stack

`open`, `close`, `merge`, `rebase` and `rm` act on every worktree of the stack, whichever of them you name and whichever repository you run in. `--only` acts on the named one:

```bash
workmux close feat-x
workmux open feat-x          # all windows, with the focus on the named worktree
workmux merge feat-x         # each repository merges its own branch
workmux rebase feat-x        # each repository rebases its own branch
workmux rm feat-x
workmux rm feat-x --only     # the rest stays a stack
```

### Looking around

```bash
workmux stack info           # members of the current worktree's stack
workmux stack info feat/x    # of another one
workmux stack ls             # stacks of all projects
```

`--json` gives the directories in full. [`workmux list`](/reference/commands/list/) has a `STACK` column with the feature and the member when there are stacks.

### Talking to agents

Address the agent of a member by its name, the main worktree's by the project's:

```bash
workmux stack send portal "the API now returns total, show it"
workmux stack wait portal --timeout 600
workmux stack capture portal -n 50
```

The flags and exit codes are those of `send`, `wait` and `capture`. Outside the stack, pass `--stack feat/x`, or `--stack cms:feat/x` when several projects have the feature.

### Opening

`-p`, `-P`, `-e`, `--target-name`, `-n` and `--config` apply to the named worktree, the other flags to all. With `-c`, an agent that has no conversation yet starts anew.

`--run-hooks` goes in the order of `add`: the members' hooks, the main worktree's hooks with `WM_STACK_DIR_<NAME>`, then the windows. Worktrees whose windows are open are left as they are.

After a crash, `workmux resurrect` opens the whole stack when one of its worktrees lost a window with an agent, also the worktrees of other repositories and those without an agent. Run it in a repository where an agent worked.

### In the dashboard

The Worktrees tab acts on whole stacks too. It lists one project, and the details below the list name the members of the selected worktree's stack. Both tabs have a Stack column with the feature and the member, as in `workmux list`.

- `r` shows what each member would lose and removes all of them. Uncommitted changes in any need `f`. For one worktree alone there is `workmux rm --only`.
- `Enter` goes to the worktree's agent, or else opens the windows of the stack and focuses the selected one. `c` closes them all.
- `R` offers a stack as one row, which can be selected when every member is merged, closed or gone and has nothing uncommitted. Otherwise the row says what keeps it.

### In the sidebar

The agents of a stack stand together under a header with the name of the main worktree's window, see [Stacks in the sidebar](/guide/sidebar/#stacks). `workmux sidebar next`, `prev` and `jump` follow that order.

### Merging

Each repository merges into its own base branch. A member that cannot be merged does not stop the others, a member without commits has nothing to merge, and a summary comes last. Nothing is removed until everything is merged: resolve the problem and run the command again. It skips what is merged already, including squash merges.

`--into` needs the branch in every repository. `--only` merges one worktree and keeps it, unless `--cleanup` is passed.

### Rebasing

Each repository rebases its branch onto its own base branch. A member that cannot be rebased, because of a conflict, uncommitted changes or a rebase already in progress, does not stop the others, and a summary comes last. Resolve a conflict in that worktree with `git rebase --continue` and run the command again: members already on their base are left as they are. `--only` rebases one worktree.

### Removing

Everything is checked first. Uncommitted changes in any worktree keep all of them, unless `--force` is passed. Unmerged branches are confirmed together. The worktree whose window runs the command goes last, and stays when another one could not be removed.

- `rm --all` removes stacks whole, with their worktrees in other repositories. A stack with something to lose is skipped.
- `rm --gone` removes a stack when the upstream branches of all members that had one are gone, and the other members have nothing unmerged. It says what keeps a stack of which only some branches are gone.

### Renaming

`workmux rename` renames the directories and the windows of all worktrees, with `--branch` the branches too. The new name is that of the main worktree: the others keep their suffixes, and their windows are called `<new name>-<member>`. The branches get the name as it was typed and the directories and windows its slug, as with `add`: `rename feat-x fix/test_1 --branch` gives the branches `fix/test_1` and the directories `fix-test-1`. A window opened with a name of its own keeps it. There is no `--only`: a member's name follows that of the main worktree.

Everything is checked first, in every repository: nothing is renamed while something is in the way of any member. When a worktree cannot be moved after all, the others get their old names back, and the command exits with 1 once it has seen that they have. A step that fails after the moves (a window, agent state, a `post_rename` hook) or a move that cannot be taken back leaves the rename unfinished: the command exits with 10, and the same command run again finishes it. See [`rename`](/reference/commands/rename/#stacks) for the hooks of the members, `--dry-run` and `--json`.

Agents and servers that are running have to be restarted: they keep the old path.

A sandboxed agent's `merge` and `close` act on its own worktree alone.
