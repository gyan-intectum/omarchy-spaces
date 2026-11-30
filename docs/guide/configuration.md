# Configuration

Spaces works without a config. To change something, make `~/.config/omarchy-spaces/config.toml`, with only the settings you want. These are all of them, as they are by default:

```toml
[terminal]
# wrapper = ["space", "rex", "shell"] # a command your shell runs through in new terminals

[restore]
auto = true       # open your spaces again after you log out or restart; `space restore` always does
agents = true     # with the agents' conversations that were in their terminals
browsers = true   # with your browser's windows; false also stops saving the pages you have open
apps = true       # with other apps' windows, started again from their desktop entries

[sounds]
enabled = false   # play a sound when an agent starts waiting for you, or finishes while you aren't looking
# done = "~/ding.oga"      # your own sounds, in place of the ones it comes with;
# waiting = "~/dong.oga"   # a relative path is from the config's folder

# [new_space]
# command = "..."   # what a new space opens with, in place of its terminal; see below

# [new_tab]
# command = "..."   # the same for a new tab
```

Changes count at once. A setting Spaces doesn't know gets a warning, and the others still count.

See [Restoring your spaces](restore.md) and [Agent status](agent-status.md) for what these do.

## What a new space or tab opens with

A new space opens with a terminal in its folder, and so does a new tab. To open something else, give the command to run in `[new_space]` and `[new_tab]`:

```toml
[new_space]
command = "space terminal -- claude"
# command = ""                                              # an empty space
# command = "uwsm-app -- folio \"$SPACE_DIR\" & space terminal -- claude"
# command = "~/.config/omarchy-spaces/new-space.sh"         # a layout for each project

[new_tab]
command = "~/.config/omarchy-spaces/new-tab.sh"
```

Spaces goes to the new space or tab first, then runs the command with `sh -c`, on its own, so that the key you pressed isn't held up by it. It runs in the space's folder with these set:

- `SPACE_ID`: the space, as `space ls` shows it
- `SPACE_DIR`: the folder it opens in: the one given to `space new [dir]` or `space tab new --dir`, else the space's folder (`SPACES_DIR`, which Spaces sets for every terminal it opens, is the same folder here)
- `SPACE_TAB`: the new tab's id, such as `s1:2`

Hyprland runs the command, and places the windows that it starts itself on the new space or tab, even if you have gone elsewhere by the time they open. One that is started by another program, as `uwsm-app` and systemd do, opens wherever you are then. The command can be made of the other `space` commands, such as `space terminal`, `space tab new` and `space meta set`. `""` runs nothing and leaves the space or tab empty. An empty space stays until you close it; an empty tab stays for as long as you are on it, and goes when you leave without opening a window in it.

A setting you leave out keeps the terminal. A command of your own, as in `space new -- htop`, wins over the setting, and so does `--silent`: a space or tab with no window in it can't be opened in the background. Home's tabs stay as they are, empty.

## Terminal

Spaces opens the terminal you chose in Omarchy (`omarchy default terminal`).

Each Ghostty window gets a process of its own: from one process, Hyprland couldn't open it on the tab it's for. Other terminals have to open a process per window too, so use `foot` rather than `footclient`.

`wrapper` is a command your shell runs through in the terminals Spaces opens, not ones from Walker or Omarchy's launchers, such as a session companion or `["ssh", "-t", "hal-1"]`. For a plain terminal it gets no arguments and starts your shell its own way; to run a command in that shell, such as an agent coming back after a restart, Spaces adds `-- <command...>`. Your shell itself is still `$SHELL`. If the program isn't there, new terminals warn and open your shell. For [Rex](https://superlogical.com), the companion comes with `space`: see [Rex](rex.md).
