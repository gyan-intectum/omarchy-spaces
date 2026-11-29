# Browser

`space browser [<url>]` opens a browser window for the space you are in, in the browser and profile its windows are in, so each space can keep its own logins, history and extensions:

1. Those of the space's most recently focused browser window.
2. Else those the space last had, when it had one.
3. Else Omarchy's default browser, in its default profile.

The browsers it tells apart are the ones Spaces [restores](restore.md#what-comes-back): Firefox, Chromium, Chrome, Brave and Edge. With another, it opens Omarchy's default browser.

No profile is made for you. To give a space another profile, open a window in it from the browser's own profile menu: the space follows it from then on. When that profile is already running, the browser opens the window there, wherever it was started.

Bind it to a key in `~/.config/hypr/bindings.lua`, here in place of Omarchy's own browser key:

```lua
o.rebind("SUPER + SHIFT + B", "Browser in this space", "space browser")
```

## Links from other apps

A link you click in another app, a chat say, goes to Omarchy's browser, which adds a tab to the window you used last. That may be in another space, and Hyprland takes you there. To have links open in the space you are in:

```sh
space browser --hook
```

Omarchy sends web links to its `omarchy-browser.desktop` (`~/.config/hyprland-mimeapps.list`), which runs `omarchy-launch-browser`. `--hook` puts a copy of that entry in `~/.local/share/applications` that runs `space browser -- %u` instead (one process for each link, and a link is never taken for an option). Omarchy never counts that entry as your default browser, so the real one stays the default: `omarchy default browser`, Super+B and web apps work as before, and your `mimeapps.list` isn't touched. Don't use `xdg-mime default` for this, as it would make Spaces the default browser.

The app launcher's "Browser" item is this entry too, so it now opens a window in the space you are in, in the space's browser and profile, rather than Omarchy's browser wherever it was. If that fails, Omarchy's browser opens and a notification says so.

The entry that was there is kept in `~/.local/state/omarchy-spaces/`. To go back to it exactly:

```sh
space browser --unhook
```

If nothing was kept (the notes were lost), it puts back Omarchy's own from `/usr/share/omarchy/applications` (`$OMARCHY_PATH`), or else leaves the entry and tells you. Removing the plugin does this too, and keeps the backup in `~/.local/state/omarchy-spaces/` if it can't. An Omarchy update may write its own entry again, which then sends links the old way: run `space browser --hook` again. (`--unhook` leaves an entry that isn't Spaces'.)

A link opens:

- **As a tab**, when the space has a regular window of that browser and profile: the one you used last in the space. Spaces goes to it first (if it's on another tab of the space, you go there), waits for the browser to notice, then has the browser open the page, which it does in the window it last had focus in. If the window can't be given focus, the link gets a window instead.
- **In a new window** of the space, when it has none. It opens where you are, in the space's profile.

These windows don't take a tab: web apps (`--app`), which have none; floating windows, taken for popups and Picture-in-Picture (float a browser yourself and links open a new window); developer tools; windows on a special workspace such as a scratchpad. Nor does a window whose profile isn't known. Spaces tells it from the window's title: the page's whole title (the browser's name taken off, as in Chrome, Chromium and Brave) must be that of a window in exactly one profile's session file, which the browser writes every few seconds, and no more windows of the browser than the file notes may have that title. This is so even with one profile open, as the files may not list every profile. A title that is in two profiles ("New Tab"), a page the files don't have yet, or a longer title that merely starts with a noted one tells nothing, and the link gets a new window instead. The tab is opened with that window's profile; a new window uses the profile of the space's most recently focused sure window of the same browser, else the one the space last had, else the browser chooses.

Which space is yours is that of the app's window: the nearest ancestor of `space` that has a window, so it holds if the app was started in another space, or in a terminal, and moved since. If the app has several windows, or none that can be found (a link through the desktop portal), it's the space you are in.

`home` is the same: its browser window gets the tab, else a new window opens in the default browser. Only a default browser Spaces doesn't know is left to Omarchy's launcher.

Chromium, Chrome and Brave do this through their last active window. Edge links always get a new window, as Spaces doesn't read its titles yet. Firefox opens the tab with `--new-tab`, in its most recent window.

A link is never dropped. If Spaces can't tell where you are, as without Hyprland, `omarchy-launch-browser` opens it in your real default browser. If that can't either (the default browser is `omarchy-browser.desktop`, or an entry that runs `space`, which would only send it back here), a notification says so: choose a real one with `omarchy default browser`.

## One page to a window

In Firefox, a window can be a single page, which Hyprland tiles and a tab holds. Copy [`examples/firefox/`](../../examples/firefox) into each profile's folder (`about:support` shows it) and restart Firefox:

- `user.js` has links that would open a tab, from pages or other apps, open a window instead.
- `chrome/userChrome.css` hides the tab bar while a window has only one tab. Ctrl+T and "Open Link in New Tab" still make tabs, and then it shows.
