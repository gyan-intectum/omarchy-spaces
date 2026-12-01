# Spaces and tabs

A **space** holds one piece of work. Each space has its own **tabs**, and each tab is a Hyprland workspace (`s1:1`, `s1:2`, …) holding whatever windows you tile there. The plain numbered workspaces are the `home` space.

## Spaces

**Opening.** Click `+` at the end of the list. The space opens with a terminal in the folder you're in, or in your home folder if you aren't in one. You go there once the terminal is up, so you never see the space empty.

**Naming.** A space is called after the folder its first terminal is in: the repository's folder when it's in one, `~` for your home folder. The name follows that terminal as it changes folder. Rename the space when you want a name that stays; an empty name has it called after its folder again.

**Moving.** Drag a space up or down the sidebar. `home` stays first.

**Closing.** A space stays until you close it. Closing its last window, however it goes (`super+w`, `exit`, the app quitting), leaves it empty, with its name and icon, and going back to it opens an empty tab. To close the space, right-click it and choose Close space. Its windows close with it, and you go back to the space you were in before. Each app is asked to close, as `super+w` does, so it can still stop to save; if one does, the space stays with what's still open.

## Tabs

**Opening.** Click `+` after the tabs. The tab opens with a terminal in the space's folder; in `home`, it opens empty.

**Naming.** A tab is named after its most recently focused window: a terminal by what it's running (`claude`, `nvim`), or by its folder when it's at its prompt, a Firefox window with one tab by the title of the page it shows, and any other app by its name, as is a Firefox window with more tabs. Firefox's tabs are known from what it saves of them, every 15 seconds or so, but a window opening a new tab is named Firefox at once. Double-click a tab, or right-click it and choose Rename, to name it yourself. It keeps that name whatever runs in it, until you clear it with an empty name or close the tab. `home`'s tabs show just their numbers, as Omarchy's workspaces do, until you name one.

**Moving.** Drag a tab along the bar to move it among its space's tabs. The space keeps the numbers its tabs have: what's on them moves along, and you stay on the tab you're on. (Dragging the tabs' `+` moves the whole widget on the bar.)

**Sending to another space.** Right-click a tab and pick the space. It comes after the tabs there, with its windows arranged as they are and the name you gave it, and you go with it.

**Closing.** Right-click a tab to close it. If it has windows it asks first, as they close with it, and you go on to the space's next tab. Closing the last window on a tab leaves it open, empty, until you leave it. Closing a space's only tab leaves you on it, empty: the space stays until you close it.

**Numbers.** A space's tabs are always numbered 1, 2, 3, … on each monitor, as a browser's are. When a tab ends, however it goes (closed, its last window closing or moving away, sent to another space), the tabs after it move up a number, with the names you gave them, and `super+1`–`0` follow. Going to a number past the last tab goes to a new, empty tab after it. `home` is different: its tabs are Omarchy's workspaces, which keep their numbers, so a closed tab with tabs after it leaves its number on the bar, faded, as Omarchy shows its empty workspaces. Click it to go there. Two or more empty numbers in a row show as one `…`, which goes to the first.

All of these have [keys](keys.md) you can bind, [commands](cli.md), or both.

## Multiple monitors

All monitors show the same space, and each has tabs of its own in it.

- Going to another space takes every monitor along, each back to the tab you last used on it there, or to an empty one if you haven't used the space on it.
- Moving between monitors only changes whose tabs your keys act on, never the space.
- `home`'s tabs are named on each monitor separately.

**Unplugging a monitor.** Its tabs join those of the one that's left until it's back. Each takes the lowest number free there, for the keys too: with tabs 1 to 3 already there, the other monitor's first is tab 4. Drag one among the other monitor's own tabs, or one of those past it, and it stays there for good.
