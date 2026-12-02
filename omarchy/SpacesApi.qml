import QtQuick
import Quickshell
import "Spaces.mjs" as Spaces

// What a widget in one of Spaces' slots gets as `spaces`: a widget in place
// of the tabs (TabsWidget.qml) or a block in the sidebar (SidebarHost.qml).
// Fields are added without changing `version`; changing or removing one bumps
// it, so a widget can tell what it's been given.
//
// The host sets where it is: `now`, the screen's name, the sidebar and the
// controller, and `screenOf()` and `windowTop()`, which say which screen the
// widget's window is on and how far down it the window starts, for menus
// opened at a point in it.
QtObject {
  id: api

  property var now: Spaces.EMPTY
  property string screenName: ""
  property var sidebar: null
  property var controller: null
  property var screenOf: function() { return null }
  property var windowTop: function() { return 0 }

  readonly property int version: 1
  // The space shown on this screen:
  // `{ id, label, named, icon, folder, meta, status, terminals }`
  // (Spaces.publicSpace), all spaces (Spaces.publicSpaceRow), and its tabs:
  // `{ id, slot, label, named, status, apps, active }` (Spaces.publicTab).
  readonly property var space: Spaces.publicSpace(api.now, Spaces.monitorNamed(api.now, api.screenName).space)
  readonly property var spaces: api.now.spaces.map(Spaces.publicSpaceRow)
  readonly property var tabs: Spaces.monitorNamed(api.now, api.screenName).tabs.map(Spaces.publicTab)
  readonly property bool sidebarOpen: !!api.sidebar && api.sidebar.opened
    && !!api.sidebar.screen && api.sidebar.screen.name === api.screenName
  // The tab being renamed, by its id, the name typed so far, and whether all
  // of it is selected (so the next keypress replaces it).
  readonly property string renaming: {
    var id = api.controller ? api.controller.renaming : ""
    return id && api.tabs.some(function(tab) { return tab.id === id }) ? id : ""
  }
  readonly property string renameText: api.renaming && api.controller ? api.controller.nameText : ""
  readonly property bool renameSelected: api.renaming !== "" && !!api.controller
    && api.controller.nameSelected && api.renameText !== ""

  function run(args) {
    Quickshell.execDetached(args)
  }

  // A space, a tab (by its id, or its number) or a window (by its address).
  // They're for a click, so the pointer stays where it is, but for a window,
  // which gets the keyboard.
  function goToSpace(id) { api.run(["space", "go", "--no-warp", String(id)]) }
  function goToTab(target) { api.run(["space", "tab", "go", "--no-warp", String(target)]) }
  function goToWindow(address) { api.run(["space", "window", "go", String(address)]) }
  function newSpace() {
    if (api.sidebar) api.sidebar.newSpace()
    else api.run(["space", "new"])
  }
  function newTab() { api.run(["space", "tab", "new"]) }
  // Moves a space or a tab to a position, from 1. Spaces count from the first
  // below `home`.
  function reorderSpace(id, position) { api.run(["space", "reorder", String(id), String(position)]) }
  function reorderTab(id, position) { api.run(["space", "tab", "reorder", String(id), String(position)]) }
  // Starts renaming a space, or a tab, by its id, or ("") the one you are on.
  // Spaces takes the keys: Enter keeps the name, Escape drops it.
  function renameSpace(id) {
    if (!api.controller) return
    var target = String(id || "")
    if (!target) {
      api.controller.renameSpace()
      return
    }
    var row = api.now.spaces.find(function(r) { return r.id === target })
    if (row) api.controller.startRename(row)
  }
  function renameTab(id) { if (api.controller) api.controller.renameTab(String(id || "")) }
  // Opens a space's or a tab's menu at a point in the widget's window:
  // `mapToItem(null, x, y)`.
  function openSpaceMenu(id, x, y) {
    var screen = api.screenOf()
    if (api.controller && screen) api.controller.openMenu(String(id), x, api.windowTop() + y, screen)
  }
  function openTabMenu(id, x, y) {
    var screen = api.screenOf()
    if (api.controller && screen) api.controller.openTabMenu(String(id), x, api.windowTop() + y, screen)
  }
  function toggleSidebar() { if (api.sidebar) api.sidebar.toggleSidebar(api.screenOf()) }
  // Searches the spaces, expanding the sidebar for it if it's collapsed.
  function search() { if (api.sidebar) api.sidebar.search() }
}
