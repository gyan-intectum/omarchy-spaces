# tab-icons

Shows the apps open in each tab as icons, last used first. It's an example of a [tab widget](../../docs/guide/sidebar.md#writing-a-tab-widget) built on `tab.apps`.

Out of the box it draws stacked desktop icons from your system icon theme. You can also pass your own icon map (Nerd Font glyphs, emoji, or image files), point it at a folder of SVGs/PNGs, or turn desktop icons off for a monochrome glyph-only look.

## Try it

1. Copy the widget to your bar's modules:

```sh
cp tab-icons.qml ~/.config/omarchy/bar/modules/tab-icons.qml
```

2. Add it to `tabs.widgets` on the `com.t4t5.spaces` entry in `~/.config/omarchy/shell.json`:

```json
{
  "id": "com.t4t5.spaces",
  "tabs": {
    "widgets": [{ "id": "tab-icons", "type": "qml" }]
  }
}
```

A new QML module may need `omarchy restart shell` before it loads.

## Customizing it

Everything on the widget's entry becomes its `settings`:

- `max`: how many app icons to show per tab (default `3`).
- `desktop`: `false` to skip system desktop icons and draw only what's in `icons` or `iconDir`.
- `stacked`: whether icons overlap (default `true` when `desktop` is on, `false` when off).
- `iconDir`: a folder of `<program>.svg` / `<class>.svg` (or `.png`) files, with `-light` variants preferred on a light bar. For example, `"$OMARCHY_PATH/shell/plugins/agents/assets"` picks up Omarchy's agent marks.
- `icons`: a map of `program` or `class` (or `"*"` as fallback) to a Nerd Font glyph, emoji, or image path (`~/...`).

For Nerd Font glyphs only, with no tab labels:

```json
{
  "id": "com.t4t5.spaces",
  "tabs": {
    "labels": false,
    "widgets": [{
      "id": "tab-icons",
      "type": "qml",
      "desktop": false,
      "icons": {
        "nvim": "",
        "claude": "󰚩",
        "firefox": "󰈹",
        "kitty": "󰆍",
        "*": "󰣆"
      }
    }]
  }
}
```
