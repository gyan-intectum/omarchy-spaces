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

## One page to a window

In Firefox, a window can be a single page, which Hyprland tiles and a tab holds. Copy [`examples/firefox/chrome/`](../../examples/firefox/chrome) into each profile's folder (`about:support` shows it), set `toolkit.legacyUserProfileCustomizations.stylesheets` to `true` in `about:config`, and restart Firefox. `userChrome.css` hides the tab bar while a window has only one tab. Ctrl+T and "Open Link in New Tab" still make tabs, and then it shows.
