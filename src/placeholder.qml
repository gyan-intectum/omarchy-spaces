// Placeholders for restored windows while `space restore` opens them: a
// window for each in `SPACES_PLACEHOLDERS` (a JSON list of `{ title, app,
// icon }`), see-through in the theme's background, as glassy as Omarchy's bar,
// showing the icon of the app that's opening: `icon`, else that of its desktop
// entry (`app`), found by Quickshell. Run by `qs -p`; each goes when it's
// closed, and all of them after a minute.
import QtQuick
import Quickshell
import Quickshell.Io
import Quickshell.Widgets

Scope {
  id: root

  readonly property var placeholders: JSON.parse(Quickshell.env("SPACES_PLACEHOLDERS") || "[]")
  property int open: placeholders.length
  property string theme: ""
  readonly property color background: {
    var found = root.theme.match(/^background\s*=\s*"(#[0-9a-fA-F]{6})"/m)
    return found ? found[1] : "#1c1c1e"
  }

  Timer {
    running: true
    interval: 60000
    onTriggered: Qt.quit()
  }

  FileView {
    path: (Quickshell.env("XDG_STATE_HOME") || (Quickshell.env("HOME") + "/.local/state")) + "/omarchy/current/theme/colors.toml"
    printErrors: false
    onLoaded: root.theme = text()
  }

  Variants {
    model: root.placeholders

    FloatingWindow {
      id: window

      required property var modelData
      // Desktop entries are read in the background, so it's looked up again
      // as they come.
      readonly property var entry: {
        if (window.modelData.icon) return null
        DesktopEntries.applications.values
        return DesktopEntries.byId(window.modelData.app) || DesktopEntries.heuristicLookup(window.modelData.app)
      }
      readonly property string icon: window.modelData.icon || (window.entry ? window.entry.icon : "")

      title: window.modelData.title
      color: Qt.rgba(root.background.r, root.background.g, root.background.b, 0.35)
      onClosed: {
        root.open -= 1
        if (root.open <= 0) Qt.quit()
      }

      IconImage {
        anchors.centerIn: parent
        implicitSize: 96
        source: window.icon ? Quickshell.iconPath(window.icon, true) : ""
      }
    }
  }
}
