pragma ComponentBehavior: Bound

import QtQuick
import Quickshell
import qs.Commons

// Shows the apps open in a tab as icons, last used first.
//
// Works out of the box with your system icon theme (`DesktopEntries`), and
// accepts settings in `~/.config/omarchy/shell.json` to swap in Nerd Font
// glyphs, emoji, custom image files, or an icon directory:
//
//   "tabs": {
//     "widgets": [{
//       "id": "tab-icons",
//       "type": "qml",
//       "max": 3,
//       "desktop": true,
//       "stacked": true,
//       "iconDir": "$OMARCHY_PATH/shell/plugins/agents/assets",
//       "icons": { "nvim": "", "claude": "󰚩", "firefox": "󰈹" }
//     }]
//   }
Item {
  id: root

  property var tab: null
  property var settings: ({})
  property color foreground: Color.bar.text
  property color accent: Color.accent

  readonly property string home: Quickshell.env("HOME") || ""
  readonly property string omarchyPath: Quickshell.env("OMARCHY_PATH") || "/usr/share/omarchy"
  readonly property bool lightBar: 0.2126 * Color.bar.background.r + 0.7152 * Color.bar.background.g + 0.0722 * Color.bar.background.b > 0.5

  readonly property int maxIcons: root.settings && typeof root.settings.max === "number" && root.settings.max > 0 ? Math.round(root.settings.max) : 3
  readonly property bool desktop: !(root.settings && root.settings.desktop === false)
  readonly property bool stacked: root.settings && typeof root.settings.stacked === "boolean" ? root.settings.stacked : root.desktop
  readonly property var iconMap: root.settings && root.settings.icons && typeof root.settings.icons === "object" ? root.settings.icons : ({})
  readonly property string iconDir: root.expandPath(root.settings && typeof root.settings.iconDir === "string" ? root.settings.iconDir : "")

  readonly property int iconSize: Style.bar.iconSize
  readonly property real iconStep: root.stacked ? Math.round(root.iconSize * 0.45) : root.iconSize + Style.spacing.xs

  function expandPath(path) {
    var value = String(path || "").trim()
    if (!value) return ""
    var home = root.home.replace(/\/$/, "")
    var omarchy = root.omarchyPath.replace(/\/$/, "")
    if (value.startsWith("~/")) return home + value.slice(1)
    if (value.startsWith("$HOME/")) return home + value.slice(5)
    if (value.startsWith("$OMARCHY_PATH/")) return omarchy + value.slice(13)
    return value
  }

  function isImagePath(value) {
    return typeof value === "string" && (value.startsWith("/") || value.startsWith("~/") || value.startsWith("$HOME/") || value.startsWith("$OMARCHY_PATH/") || value.startsWith("file://"))
  }

  function toUrl(path) {
    var expanded = root.expandPath(path)
    if (!expanded) return ""
    if (expanded.startsWith("file://")) return expanded
    return "file://" + encodeURI(expanded).replace(/#/g, "%23").replace(/\?/g, "%3F")
  }

  function dirCandidates(name) {
    if (!root.iconDir || !/^[\w.-]+$/.test(String(name || ""))) return []
    var base = root.iconDir.replace(/\/$/, "") + "/" + name
    var files = root.lightBar
      ? [base + "-light.svg", base + ".svg", base + "-light.png", base + ".png"]
      : [base + ".svg", base + ".png"]
    return files.map(root.toUrl)
  }

  function mappedValue(app) {
    var map = root.iconMap
    if (app.program && typeof map[app.program] === "string" && map[app.program] !== "") return map[app.program]
    if (app.class && typeof map[app.class] === "string" && map[app.class] !== "") return map[app.class]
    return ""
  }

  function fallbackValue() {
    var map = root.iconMap
    return typeof map["*"] === "string" ? map["*"] : ""
  }

  // Stable key for the visible apps so `items` only rebuilds when apps change,
  // not on unrelated `space watch` updates (like active tab or status ticks).
  readonly property string appsKey: {
    var list = root.tab && root.tab.apps && typeof root.tab.apps.length === "number" ? root.tab.apps : []
    var parts = []
    for (var i = 0; i < list.length; i++) {
      var app = list[i]
      if (!app) continue
      parts.push(String(app.class || "") + "\t" + String(app.program || ""))
    }
    return parts.join("\n")
  }

  readonly property var items: {
    DesktopEntries.applications.values
    if (!root.appsKey) return []
    var entries = root.appsKey.split("\n")
    var out = []
    var seen = {}
    // Draws each icon once: apps that resolve to the same icon (like several
    // terminals) share one, and only distinct icons count towards `max`.
    function add(item) {
      var key = item.glyph ? "glyph:" + item.glyph : "urls:" + item.candidates.join("\n")
      if (seen[key]) return
      seen[key] = true
      out.push(item)
    }
    for (var i = 0; i < entries.length && out.length < root.maxIcons; i++) {
      var pair = entries[i].split("\t")
      var app = { class: pair[0] || "", program: pair[1] || "" }
      var mapped = root.mappedValue(app)
      if (mapped && !root.isImagePath(mapped)) {
        add({ glyph: mapped, candidates: [] })
        continue
      }
      var urls = []
      if (mapped) urls.push(root.toUrl(mapped))
      if (app.program) urls = urls.concat(root.dirCandidates(app.program))
      if (app.class) urls = urls.concat(root.dirCandidates(app.class))
      if (root.desktop) {
        var program = app.program ? DesktopEntries.byId(app.program) : null
        if (program && program.icon) {
          var pIcon = Quickshell.iconPath(program.icon, true)
          if (pIcon) urls.push(pIcon)
        }
        var entry = DesktopEntries.heuristicLookup(app.class)
        var fallback = root.fallbackValue()
        var cIcon = Quickshell.iconPath(entry ? entry.icon : "", fallback ? "" : "application-x-executable")
        if (cIcon) urls.push(cIcon)
      }
      urls = urls.filter(function(u) { return u !== "" })
      if (urls.length > 0) {
        add({ glyph: "", candidates: urls })
      } else {
        var fb = root.fallbackValue()
        if (fb && !root.isImagePath(fb)) add({ glyph: fb, candidates: [] })
        else if (fb) add({ glyph: "", candidates: [root.toUrl(fb)] })
      }
    }
    return out
  }

  visible: root.items.length > 0
  implicitWidth: root.items.length > 0 ? root.iconSize + root.iconStep * (root.items.length - 1) : 0

  Item {
    anchors.verticalCenter: parent.verticalCenter
    width: root.implicitWidth
    height: root.iconSize

    Repeater {
      model: root.items

      Item {
        id: slot
        required property var modelData
        required property int index
        x: index * root.iconStep
        z: root.items.length - index
        width: root.iconSize
        height: root.iconSize

        Text {
          visible: slot.modelData.glyph !== ""
          anchors.centerIn: parent
          textFormat: Text.PlainText
          text: slot.modelData.glyph
          color: root.tab && root.tab.active ? root.accent : root.foreground
          opacity: root.tab && root.tab.active ? 1 : 0.6
          font.family: Style.font.family
          font.pixelSize: Style.font.body
        }

        Image {
          id: icon
          visible: slot.modelData.glyph === "" && slot.modelData.candidates.length > 0
          anchors.fill: parent
          fillMode: Image.PreserveAspectFit
          asynchronous: true
          opacity: root.tab && root.tab.active ? 1 : 0.7
          sourceSize.width: Math.round(root.iconSize * Screen.devicePixelRatio)
          sourceSize.height: Math.round(root.iconSize * Screen.devicePixelRatio)
          property int tried: 0
          readonly property var candidates: slot.modelData.candidates
          function advance() {
            if (icon.status === Image.Error && icon.tried < icon.candidates.length - 1) icon.tried += 1
          }
          onCandidatesChanged: icon.tried = 0
          source: icon.candidates.length > 0 ? icon.candidates[Math.min(icon.tried, icon.candidates.length - 1)] : ""
          onStatusChanged: icon.advance()
          onSourceChanged: Qt.callLater(icon.advance)
        }
      }
    }
  }
}
