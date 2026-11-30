# Restoring your spaces

After you log out or restart, your spaces open again by themselves, `home` included, and you're back in the space you were in, unless you've started on something else.

Each tab shows up whole, its windows already where they were. Until a window is open, a placeholder takes its place: a see-through window with its app's icon.

## What comes back

- **Spaces and tabs**: their ids, names, icons, metadata and tab names.
- **Terminals**: each in its folder and arranged as it was (splits and their sizes, groups, floating and fullscreen windows, monitors). Programs that report how to resume themselves via OSC 7577 (Program Resume Protocol) or `$XDG_RUNTIME_DIR/omarchy-spaces/windows/<pid>.json` are replayed under `space shell` in their saved position (see [Session companions](../internals/session-providers.md)).
- **Agents**: any agent that reports OSC 7577 resumes on its own; as a fallback, a terminal that was running [one Spaces knows](agent-status.md#which-agents-show) picks its conversation up again, or starts a new one if there was nothing in it yet.
- **Browser windows and web apps** of Chromium, Chrome, Brave and Edge, with their tabs, each in the browser it was in. The tab you were on comes first, and the tabs load anew, without their history, groups or pins.
- **Other apps' windows**, in their tabs and tiles, for apps with a desktop entry (the ones the app launcher shows). Each app is started again for each of its windows, as the launcher would, so what's in the window is what the app opens with.

## What doesn't

- Other programs in the terminals, and what they had printed.
- What was in other apps' windows: the folder a file manager showed, the document open, unless the app opens its last ones itself.
- Windows of apps without a desktop entry. The windows beside one take its room.
- More windows of an app that's running already and only brings its window forward when it's started again.
- The pages in Firefox and Zen windows, for now: they open as other apps' windows do.
- Incognito windows, and windows of a browser on another data folder.

If the browser is set to continue where you left off, its windows are left to it. Splits are restored in Hyprland's dwindle layout; in others, windows come back in the order they were opened.

An app you have Hyprland start when you log in (`~/.config/hypr/autostart.lua`) opens twice if Spaces opens it again too.

Each part can be turned off in the [config](configuration.md).

## What's saved

To open your spaces again, Spaces saves what's in them as you go: the terminals' folders, the conversations, the desktop entries of other apps' windows, and the addresses of the pages open in your browser, except in incognito windows. It all stays in `~/.local/state/omarchy-spaces`, for only you to read.

| File | Holds |
|---|---|
| `session.json` | The session as it is now. What's new is saved within seconds, but what's gone only once it has been gone for ten seconds, and never while the computer shuts down, as that closes everything too |
| `session-previous.json` | The session from before the restart, until it has been restored |
| `sessions/` | The last 48 sessions: the one before each restart, and at most one every 15 minutes besides |

With `browsers = false`, no more addresses are saved, but the sessions already kept still have them until you delete `session*.json` and `sessions/`.

## Opening an earlier session

`space restore` opens the spaces from before the last restart again, even with `auto = false`. To open an earlier session, give it one of the files in `sessions/`:

```sh
space restore ~/.local/state/omarchy-spaces/sessions/<file>
```
