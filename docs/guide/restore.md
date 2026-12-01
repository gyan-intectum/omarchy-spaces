# Restoring your spaces

After you log out or restart, your spaces open again by themselves, `home` included, and you're back in the space you were in, unless you've started on something else. Each tab's windows are staged out of sight and moved onto the tab arranged in one animation-free step. Until a slow window opens, a translucent placeholder showing its app's icon holds its place and swaps out cleanly once the window is ready.

## What comes back

- **Spaces and tabs**: their ids, names, icons, metadata and tab names.
- **Terminals**: each in its folder and arranged as it was (splits and their sizes, groups, floating and fullscreen windows, monitors). Programs that report how to resume themselves via OSC 7577 (Program Resume Protocol) or `$XDG_RUNTIME_DIR/omarchy-spaces/windows/<pid>.json` are replayed under `space shell` in their saved position (see [Session companions](../internals/session-providers.md)).
- **Agents**: any agent that reports OSC 7577 resumes on its own; as a fallback, a terminal that was running [one Spaces knows](agent-status.md#which-agents-show) picks its conversation up again, or starts a new one if there was nothing in it yet.
- **Browser windows and web apps** of Chromium, Chrome, Brave and Edge, with their tabs, each in the browser it was in. The tab you were on comes first, and the tabs load anew, without their history, groups or pins.
- **Firefox windows**, each in its profile, in its tab and tile. If Firefox is set to open your previous windows and tabs, Spaces starts it and puts the windows it opens where they were, out of sight until then, with their tabs and history. It starts from Spaces' own copy of its session, kept as your spaces were saved, so windows Omarchy closed one by one before the restart come back too. Spaces tells its windows apart by the title of the page each first shows, adding a number to titles windows share, such as `Jira [3]`, until their pages load; one it can't tell opens where you are rather than in another's place. When it isn't set to, each window opens anew on the page it showed.
- **Other apps**: any window whose process reported a `restore` command in `windows/<pid>.json`, or else any app with a desktop entry matching its window class, launched via `uwsm-app -- <id>.desktop`.

## What doesn't

- Other programs in terminals, and what they had printed.
- Zen, for now.
- Incognito windows, and windows of a browser on another data folder.
- Likely dialogs (floating windows sharing their process with a tiled window), and apps with no desktop entry (or a `Hidden=true` or `Terminal=true` one).

If Chromium or one made from it is set to continue where you left off, its windows are left to it. Splits are restored in Hyprland's dwindle layout; in others, windows come back in the order they were opened.

An app you have Hyprland start when you log in (`~/.config/hypr/autostart.lua`) opens twice if Spaces opens it again too.

It's all or nothing: `enabled = false` in the [config](configuration.md) turns it off.

## Giving an app its own resume command

By default, non-terminal apps reopen through their desktop entry, which does what clicking the launcher does. To reopen a specific document or state instead, override the app's desktop entry in `~/.local/share/applications/` so its `Exec` runs a wrapper script that writes a `restore` report to `$XDG_RUNTIME_DIR/omarchy-spaces/windows/<pid>.json` before `exec`ing the app.

For example, zathura reopening its document (`Exec=/home/you/.local/bin/zathura-resume %f` in `~/.local/share/applications/org.pwmt.zathura.desktop`):

```sh
#!/bin/sh
# ~/.local/bin/zathura-resume: report how to reopen this document, then run zathura.
[ -n "$1" ] || exec /usr/bin/zathura
file=$(realpath -- "$1") || exit 1
dir="$XDG_RUNTIME_DIR/omarchy-spaces/windows"
umask 077
mkdir -p "$dir"
started=$(sed 's/.*) //' /proc/$$/stat | cut -d' ' -f20)
jq -n --argjson pid $$ --arg started "$started" \
  --arg self "$HOME/.local/bin/zathura-resume" --arg file "$file" \
  '{version: 1, pid: $pid, started: $started, restore: {argv: [$self, $file]}}' \
  > "$dir/$$.json.tmp" && mv "$dir/$$.json.tmp" "$dir/$$.json"
exec /usr/bin/zathura -- "$file"
```

A non-terminal window's report is read only from its own process, and only while that process has one window. That suits single-window-per-process apps such as zathura, mpv, or imv. Apps that run several windows in one process (such as VS Code, Obsidian, or browsers) come back through their desktop entry or browser adapter instead.

## What's saved

To open your spaces again, Spaces saves what's in them as you go: terminals' folders, conversations, reported `restore` commands, browser URLs (except in incognito windows), and apps' desktop entries. For Firefox, it also keeps a copy of each profile's session file beside each session it saves (`session.browsers/`, and `sessions/<time>.browsers/` for the earlier ones), which has what you typed in pages and their session cookies too. Clearing your history in Firefox doesn't clear these copies: a profile's copy goes once none of its windows is in a space, and the earlier ones as their sessions go. It all stays in `~/.local/state/omarchy-spaces`, for only you to read.

| File | Holds |
|---|---|
| `session.json` | The session as it is now. What's new is saved within seconds, but what's gone only once it has been gone for ten seconds, and never while the computer shuts down, as that closes everything too |
| `session-previous.json` | The session from before the restart, until it has been restored |
| `sessions/` | The last 48 sessions: the one before each restart, and at most one every 15 minutes besides |

## Opening an earlier session

`space restore` opens the spaces from before the last restart again, even with `enabled = false`. To open an earlier session, give it one of the files in `sessions/`:

```sh
space restore ~/.local/state/omarchy-spaces/sessions/<file>
```
