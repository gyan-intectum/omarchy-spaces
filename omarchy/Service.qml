import QtQuick
import Quickshell
import "Spaces.mjs" as Spaces

// The spaces sidebar, loaded with the shell and drawn under the windows
// (Base.qml). The overlay entry (Toggle.qml) starts and ends its search, so
// a key for it goes through the shell like any other plugin's. The tabs are a bar widget
// (TabsWidget.qml), which the bar loads itself.
Item {
  id: root

  property string omarchyPath: ""
  property var shell: null
  property var manifest: null
  // The bar widgets enabled now, as the shell lends them to a plugin: what
  // the bar's `tabs` slot can hold besides Spaces' own.
  property var barWidgetRegistry: null

  // Only the first time: the shell hands a kept service the new manifest after
  // an update, while this is still the old one's QML.
  onManifestChanged: {
    if (!watchItem.loadedVersion && root.manifest) watchItem.loadedVersion = root.manifest.version || ""
  }

  readonly property bool searching: sidebarItem.searching
  readonly property var watch: watchItem
  // The sidebar, which the tabs on the bar line up beside while it shows.
  readonly property var sidebar: sidebarItem
  // Shared interaction and theme state for the bar, sidebar, and popups.
  readonly property var controller: controllerItem

  // The tabs' widgets with the sidebar's header on their bar, or null until
  // one has said whether it has.
  property var headerBars: null
  function setHeader(widget, on) {
    var bars = (root.headerBars || []).filter(function(bar) { return bar && bar !== widget })
    if (on) bars.push(widget)
    root.headerBars = bars
  }

  readonly property string pluginId: (root.manifest && root.manifest.id) || "com.t4t5.spaces"
  // The sidebar's settings, from `sidebar` on Spaces' entry in the bar's
  // layout: its width, its blocks, and the widgets under each space's name.
  readonly property var sidebarSlot: Spaces.sidebarSlot(
    Spaces.pluginSettings(root.shell ? root.shell.barConfig : null, root.pluginId), root.pluginId)
  function checkSidebarSlot() {
    if (root.sidebarSlot.misplaced)
      console.warn("omarchy-spaces: `sidebar` holds the sidebar's settings; put widgets in `sidebar.widgets`, or under each space's name in `sidebar.space.widgets`")
  }
  onSidebarSlotChanged: root.checkSidebarSlot()

  readonly property var externalSidebarWidgets: {
    var out = []
    var slot = root.sidebarSlot
    if (!slot) return out
    slot.blocks.forEach(function(entry) {
      if (entry.id && !Spaces.isBuiltinSidebarBlock(entry) && !Spaces.customModuleUrl(entry, "/"))
        out.push({ id: entry.id, where: "sidebar.widgets" })
    })
    slot.spaceWidgets.forEach(function(entry) {
      if (entry.id && !Spaces.customModuleUrl(entry, "/"))
        out.push({ id: entry.id, where: "sidebar.space.widgets" })
    })
    return out
  }

  // Say so when a plugin's widget in `sidebar` doesn't turn up, once, rather
  // than from every row. A plugin's widget is registered only while the shell
  // sees its id in shell.json, which an entry inside Spaces' isn't, so it has
  // to be in `plugins` too. (A custom module that fails says so as it loads.)
  Timer {
    running: root.externalSidebarWidgets.length > 0
    interval: 5000
    onTriggered: {
      var registry = root.barWidgetRegistry
      var widgets = registry ? registry.widgets : null
      root.externalSidebarWidgets.forEach(function(item) {
        if (!widgets || !widgets[item.id])
          console.warn("omarchy-spaces: no widget \"" + item.id + "\" for " + item.where + "; is it in shell.json's plugins?")
      })
    }
  }

  function search() { sidebarItem.search() }
  function endSearch() { sidebarItem.endSearch() }
  function toggleSidebar(screen) { sidebarItem.toggleSidebar(screen) }
  function toggleRail() { sidebarItem.toggleRail() }
  function renameSpace() { controllerItem.renameSpace() }
  function renameTab() { controllerItem.renameTab("") }
  function sendTab() { controllerItem.sendTab() }
  function sendWindow(mode) { controllerItem.sendWindow(mode === "silent") }

  // What the sidebar and the bars show, for `just stress` to check.
  function shown() {
    return JSON.stringify({
      space: sidebarItem.shownRows.filter(function(row) { return row.active }).map(function(row) { return row.id }),
      focused: watchItem.now.focused,
      monitors: watchItem.now.monitors.map(function(m) { return { name: m.name, space: m.space, tab: m.tab } }),
    })
  }

  Base {
    sidebar: sidebarItem
    controller: controllerItem
    look: Spaces.barLook(root.shell ? root.shell.barConfig : null)
    bar: root.shell ? root.shell.bar : null
    sidebarSlot: root.sidebarSlot
    barWidgetRegistry: root.barWidgetRegistry
  }

  SpaceMenu {
    controller: controllerItem
  }

  MovePicker {
    controller: controllerItem
  }

  IconPicker {
    controller: controllerItem
    omarchyPath: root.omarchyPath
  }

  // What the sidebar and the bar show, kept current by `space watch`
  // (TabsWidget.qml reaches it through the shell).
  Watch {
    id: watchItem
  }

  Controller {
    id: controllerItem
    watch: watchItem
    sidebar: sidebarItem
  }

  // The spaces from before the last restart open again by themselves, unless
  // `[restore]` sets `enabled = false`. It does nothing when they already
  // have, as when only the shell restarts; detached, so restarting the shell
  // doesn't stop it halfway.
  Component.onCompleted: {
    root.checkSidebarSlot()
    Quickshell.execDetached(["space", "restore", "--auto"])
  }

  // When the plugin is removed this is all that runs, so it has uninstall.sh
  // undo the setup, from the copy the setup kept. That tells it apart from the
  // shell restarting. Detached, as the folder goes next; a linked clone has none.
  Component.onDestruction: Quickshell.execDetached(["sh", "-c",
    "exec \"${XDG_STATE_HOME:-$HOME/.local/state}/omarchy-spaces/uninstall.sh\" 2>/dev/null"])

  Sidebar {
    id: sidebarItem
    watch: watchItem
    controller: controllerItem
    customWidth: root.sidebarSlot.width
    tooltips: root.sidebarSlot.tooltips
    // As the tabs' widgets have it, or as the config does until they load,
    // so the list doesn't start with a header that then goes.
    headerOnBar: root.headerBars ? root.headerBars.length > 0
      : Spaces.headerOnBar(root.shell ? root.shell.barConfig : null, (root.manifest && root.manifest.id) || "com.t4t5.spaces")
    // Ended from inside (a pick, Escape), so the shell stops counting the
    // overlay as open and the next toggle searches again.
    onSearchEnded: {
      if (root.shell && typeof root.shell.hide === "function")
        root.shell.hide((root.manifest && root.manifest.id) || "com.t4t5.spaces")
    }
  }
}
