# Command line

Everything you can do with the `space` command. `space help` lists the commands too.

## Spaces

```sh
space new [dir]              # open a space with a terminal, in the folder you are in or dir
space go <space>             # go to a space where you left it
space go --nth <n>           # the space n places down the sidebar, home being 0
space next                   # the space below the active one, wrapping around
space prev                   # the space above it
space rename [space] <name>  # name a space; "" for its folder's name
space icon [space] <icon>    # a glyph, emoji, or image file for a space's badge; "" for its letters
space reorder <space> <n>    # move a space to position n in the sidebar, 1 being the first below home
space close [space]          # close a space and its windows
space current                # the space a command run here acts on
```

A space left out is the one the command is run from (see [Where a command acts](#where-a-command-acts)).

`space go` takes `--no-warp` to leave the pointer where it is, rather than move it to the window you land on, as Omarchy has Hyprland do. The sidebar uses it so clicking from space to space doesn't take the pointer away.

`space new` takes `--name <name>` to name the space right away, `--silent` to open it without going there, `--json` to print its id, and `-- <cmd...>` to run a command in its terminal (returning to your shell when it exits, or closing the terminal on exit when `--exec` is also set).

Given no `-- <cmd...>` and not `--silent`, `space new` runs the `[new_space]` command from the [config](configuration.md#what-a-new-space-or-tab-opens-with) in place of the terminal, if you set one. `space tab new` does the same with `[new_tab]`. The command has `SPACE_ID`, `SPACE_DIR` and `SPACE_TAB` set.

## Tabs

```sh
space tab new                           # open a tab, with a terminal in its space's folder
space tab go <n>                        # go to tab n of the active space on this monitor, or to a tab by its id
space tab next                          # the active space's next tab, wrapping around
space tab prev                          # its previous tab
space tab rename [tab] <name>           # name a tab; "" for its window's name
space tab reorder <tab> <n>             # move a tab to position n among its space's tabs
space tab close [tab]                   # close a tab's windows, and leave it if you're on it
space tab send [tab] <space|next|prev>  # a tab to another space
```

A tab left out is the one the command is run from.

`space tab new` takes `-s <space>` to open it in another space, `--dir <dir>` to open its terminal there, and `--name`, `--silent`, `--json`, `--exec` and `-- <cmd...>` as `space new` does.

`space tab go` takes `--no-warp` as `space go` does, which the bar uses when clicking tabs.

## Windows

```sh
space window ls [--json]                                             # list windows across spaces, the focused one marked; --json for scripts
space window go <address>                                            # go to a window, in its space and its tab, on its monitor, and focus it
space window send <space|next|prev> [--silent] [--window <address>]  # the window to another space, on the tab you left it on
space window tab <n> [--silent] [--window <address>]                 # the window to tab n of its space on this monitor
```

`ls` lists every window across spaces (`home` included), ordered by space, tab and address; windows on special workspaces aren't listed. `--json` prints `{ version, windows }`, each with its `address`, `space` (the id), `space_label`, `tab` (the id, or `null` on a workspace without a number), `slot` (the tab number shown on its monitor, or `null`), `monitor` (or `null`), `class` (the app), `title`, `focused`, and, when reported via `windows/<pid>.json`, `session` (`{ provider, token }`). `go` takes you to the window at the address, on the tab it is on and not the one you last left its space on, whichever monitor that is; going back to the space then lands on that tab. The rest take the focused window. `--window` names another, by the address `hyprctl clients` shows, so a script can say which window it means when focus may move before the command runs. The window's own space and tab are then where it moves from and what "the tab you left it on" means; `next` and `prev` still count from the space you are on. If the window is gone, nothing happens.

Together, `ls --json` and `go` make a window finder: [`examples/space-find-window`](../../examples/space-find-window) lists every window in Omarchy's menu and goes to the one you pick.

## Data of your own

A space can hold data for your scripts and agents: any JSON, by key. It shows in `space ls --json` and `space events`, and comes back after a restart. Spaces itself never reads it.

```sh
space meta get [key]          # all of a space's data, or one key's
space meta set <key> <value>  # set a key to a string, or to JSON with --json
space meta rm <key>           # remove a key
```

Each takes `-s <space>` for a space other than the one it's run from.

## Status

Terminals, scripts, and agents can report their own status into Spaces' status dots, sounds, and `space events` (accepting both Spaces' words and OSC 7501's `blocked`, `error`, and `clear`):

```sh
space status set <state>   # working, waiting (or blocked/error), done, idle, or clear
space status clear         # remove an external status report
```

By default, `space status` acts on the window it is run from (or the space, when `SPACE_ID` is set without a window). Pass `-w <addr>` for a Hyprland window, `-s <space>` for a space directly, or `--pid <pid>` to target a process (or bind cleanup to it). Reports bound to a PID are removed automatically if that process exits or is recycled, and reports are ephemeral (stored in `$XDG_RUNTIME_DIR/omarchy-spaces/status/`, never persisted across restarts).

## The rest

```sh
space browser [<url>]        # a browser window in the space's browser and profile (see browser.md)
space ls [--json]            # list spaces with window counts; --json, for scripts, with all there is
space events                 # a line of JSON each time something changes, for scripts
space restore                # open the spaces from before the last restart again
space restore <file>         # or those of an earlier session
space terminal [-s <space> | --beside <window>] [--silent] [--json] [--exec] [-- <cmd...>]  # a terminal in the folder you are in, a space's, or on a window's tab; optionally runs a command
space watch [--sounds]       # what the plugin runs, and for it alone; --sounds also rings for agents
```

Companion commands installed as `space-<name>` next to `space` or on `PATH` can be run as `space <name> ...` (for example `space rex ls`).

## Names and ids

A space can be given by what it's called or by its id (`s1`, as `space ls` shows), which stays with it across restarts and is never another's.

A tab is given by its id, as `space ls --json` shows it. `space tab go 2` goes to the tab that shows as 2 on the monitor you are on. In a space, a number past the last tab goes to a new one after it, as tabs have no gaps.

## Where a command acts

A command given no space or tab acts on the one it's run from: the window it runs in. So an agent working in another space names or closes its own space, not the one you're looking at. Run from a key binding or the launcher, which aren't in a window, it acts where you are.

A terminal that Spaces opens has `SPACE_ID` set to its space, for when there's no window to go by, as in tmux. That gives the space but not the tab, so there a tab command needs the tab's id.

`space current` prints the space a command would act on. `--json` adds its tab and window, and where you are.

## JSON for scripts

`space ls --json` prints `{ version, monitors, spaces }`:

- `monitors` lists each monitor and the space it shows (`{ name, space }`), or `null` when Hyprland can't be reached.
- A space has its `tabs`, each with its `id`, for commands, and its `slot`, the number it shows on its `monitor` (`null` for none). It has its `meta` too.
- A space's `windows` are everything open in it, by tab and then address: `{ address, tab, class }`, with `tab` its tab's id (`null` on a workspace without a number). `windows` is `null` when Hyprland can't be reached. For live window titles, use `space window ls --json`.
- A window that reports a companion session has `session` (`{ provider, token }`). A terminal Spaces follows has `terminal` (`{ folder, program, label, status }`): `program` is what runs in it (`null` at the prompt), `label` what its tab shows. Not every terminal app's window has one, so check for `terminal` rather than the `class`. To count a tab's windows, count the windows with its `tab`.
- `status` is `working`, `waiting` or `null`. Only `space watch`, which follows agents, can tell that one is done, so `space events` says so but `space ls` can't.
- `version` goes up only when a change would break a script. New fields can come without.

Pass a tab's id as it is rather than reading or making one up: what it's made of can change, and moving a tab gives it another.

## Events

`space events` prints a line of JSON each time something changes. The first is a `snapshot` of it all: where you are, as `focused`, whether `space restore` is opening a saved session, as `restoring` (so a script can wait for it before opening windows of its own), and the `spaces`, as `space ls --json` prints them. Each line after it is one change, by its `type`:

- `space.created`, `space.removed`
- `space.focused`: you went to another space
- `space.changed`, with what did, as `changed`: its `meta`, its `status` or its `windows`, say. `windows` changes when one opens, closes or moves, or its `session` or `terminal` does, but not for an agent's `status`, which has `status.changed`
- `tab.created`, `tab.removed`, `tab.changed`
- `status.changed`: an agent in a terminal is working, waiting or done, or no longer
- `restore.started`, `restore.finished`: `space restore` began opening a saved session, or is done, after the changes for the windows it opened

`--type status.changed,space.focused` prints only those, and `--no-snapshot` leaves the snapshot out.

The events come from `space watch`, which the plugin runs, so they say what the sidebar shows. Without it, `space events` waits for it. When it restarts, as it does after an update, another snapshot comes, as things may have changed in between.

Each line has a `seq`. The changes count up by one from the snapshot's, and a new watch starts again from 0.

A tab that moves, or is numbered again, gets another id, so it shows as one tab removed and another created.

`space watch` prints what the plugin reads, for it alone: it changes with the plugin.
