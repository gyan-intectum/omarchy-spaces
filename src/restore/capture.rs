//! Capture: what to save of the running desktop. `session_of` asks four
//! ordered sources about each window (terminal, reported `restore`, browser,
//! desktop entry), ignoring config, and stops at `Capture::Saved` or
//! `Capture::Skip`.

use std::collections::{BTreeSet, HashMap};

use crate::browser::{Browser, Browsers};
use crate::desktop;
use crate::folder::Folder;
use crate::layout::{self, Rect, Tree};
use crate::live::{Live, Row, Snapshot, SpaceWindow};
use crate::name::HOME;
use crate::placeholder;
use crate::session::{self, Session};

/// The browser's windows in sessions, latest first, by address.
pub(crate) fn known_browsers(sessions: &[&Session]) -> HashMap<String, Browser> {
    sessions
        .iter()
        .rev()
        .flat_map(|session| &session.spaces)
        .flat_map(|space| &space.windows)
        .filter_map(|w| {
            (!w.address.is_empty())
                .then_some(())
                .and_then(|()| Some((w.address.clone(), w.browser()?.clone())))
        })
        .collect()
}

/// Result of asking one capture source about a live window.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Capture {
    /// Save this window as this kind.
    Saved(session::WindowKind),
    /// Mine, and deliberately not saved: an incognito or not-yet-noted browser
    /// window, or a likely dialog. Stop asking.
    Skip,
    /// Not mine. Ask the next source.
    Pass,
}

/// Asks the four capture sources in order (terminal, reported `restore`,
/// browser, desktop entry), stopping at `Saved` or `Skip`. Ignores config.
pub(crate) fn capture_window(
    window: &SpaceWindow,
    live: &Live,
    all_windows: &[SpaceWindow],
    browsers: &Browsers,
    entries: &desktop::Entries,
) -> Capture {
    if placeholder::is_placeholder(&window.class, &window.title) {
        return Capture::Skip;
    }
    for outcome in [
        capture_terminal(window, live),
        capture_reported(window, live, entries),
        capture_browser(window, browsers, entries),
        capture_desktop_entry(window, all_windows, entries),
    ] {
        match outcome {
            Capture::Pass => continue,
            done => return done,
        }
    }
    Capture::Pass
}

fn capture_terminal(window: &SpaceWindow, live: &Live) -> Capture {
    let Some(terminal) = live
        .terminals
        .get(&window.space)
        .and_then(|list| list.iter().find(|t| t.address == window.address))
    else {
        return Capture::Pass;
    };
    let restore = terminal.shell.restore.clone();
    let conversation = if restore.is_some() {
        None
    } else {
        terminal.shell.conversation.clone()
    };
    let folder = match &conversation {
        Some(conversation) => Folder::here(&conversation.folder),
        None => terminal.shell.folder.clone(),
    };
    Capture::Saved(session::WindowKind::Terminal(session::Terminal {
        folder: Some(folder),
        program: terminal.shell.program.clone(),
        conversation,
        restore,
    }))
}

fn capture_reported(window: &SpaceWindow, live: &Live, entries: &desktop::Entries) -> Capture {
    let Some(restore) = live
        .window_reports
        .get(&window.address)
        .and_then(|report| report.restore.as_ref())
        .filter(|restore| restore.argv.first().is_some_and(|p| !p.is_empty()))
    else {
        return Capture::Pass;
    };
    Capture::Saved(session::WindowKind::App(session::App {
        class: window.class.clone(),
        entry: entries.of_class(&window.class).map(str::to_string),
        restore: Some(restore.clone()),
    }))
}

fn capture_browser(
    window: &SpaceWindow,
    browsers: &Browsers,
    entries: &desktop::Entries,
) -> Capture {
    if let Some(browser) = browsers.get(&window.address) {
        return Capture::Saved(session::WindowKind::Browser(browser.clone()));
    }
    if browsers.owns_window(window.place.pid, &window.class, entries) {
        return Capture::Skip;
    }
    Capture::Pass
}

fn capture_desktop_entry(
    window: &SpaceWindow,
    all_windows: &[SpaceWindow],
    entries: &desktop::Entries,
) -> Capture {
    if looks_like_dialog(window, all_windows) {
        return Capture::Skip;
    }
    match entries.of_class(&window.class) {
        Some(entry) => Capture::Saved(session::WindowKind::App(session::App {
            class: window.class.clone(),
            entry: Some(entry.to_string()),
            restore: None,
        })),
        None => Capture::Pass,
    }
}

/// Whether a window is likely a dialog of another: floating, while a window of
/// its process is tiled.
fn looks_like_dialog(window: &SpaceWindow, windows: &[SpaceWindow]) -> bool {
    window.floating
        && windows
            .iter()
            .any(|other| other.place.pid == window.place.pid && !other.floating)
}

/// The session to save: every space with at least one saved window, in the
/// sidebar's order. `before` are earlier sessions, latest first, for how
/// windows were arranged before one went fullscreen.
pub(crate) fn session_of(
    instance: &str,
    rows: &[Row],
    live: &Live,
    snapshot: &Snapshot,
    browsers: &Browsers,
    entries: &desktop::Entries,
    before: &[&Session],
) -> Session {
    let spaces = rows
        .iter()
        .filter_map(|row| {
            let mut windows: Vec<session::Window> = Vec::new();
            for window in snapshot.space_windows.iter().filter(|w| w.space == row.id) {
                if let Capture::Saved(kind) =
                    capture_window(window, live, &snapshot.space_windows, browsers, entries)
                    && let Some(saved) = session_window(snapshot, window, kind, before)
                {
                    windows.push(saved);
                }
            }
            if windows.is_empty() {
                return None;
            }
            let tabs: BTreeSet<u8> = windows.iter().map(|w| w.tab).collect();
            let layouts = tabs
                .into_iter()
                .map(|tab| {
                    (
                        tab,
                        session_layout(snapshot, &row.id, tab, &windows, before),
                    )
                })
                .collect();
            let last = if row.active {
                snapshot.active_tab()
            } else {
                (row.id != HOME).then_some(row.last)
            };
            Some(session::Space {
                home: row.id == HOME,
                id: (row.id != HOME).then(|| row.id.clone()),
                name: row.named.then(|| row.label.clone()),
                icon: row.icon.clone(),
                meta: row.meta.clone(),
                active: row.active,
                last,
                tabs: row.tabs.clone(),
                layouts,
                folder: row.folder.clone(),
                windows,
            })
        })
        .collect();
    Session {
        instance: instance.to_string(),
        spaces,
    }
}

/// Where a window is, as a session has it.
pub(crate) fn session_window(
    snapshot: &Snapshot,
    window: &SpaceWindow,
    kind: session::WindowKind,
    before: &[&Session],
) -> Option<session::Window> {
    let tab = window.tab?;
    let corner = snapshot
        .places
        .get(&(window.space.clone(), tab))
        .map_or((0, 0), |place| place.corner);
    Some(session::Window {
        tab,
        kind,
        address: window.address.clone(),
        floating: match window.fullscreen {
            _ if !window.floating => None,
            0 => Some(Rect {
                x: window.rect.x - corner.0,
                y: window.rect.y - corner.1,
                ..window.rect
            }),
            // It says where the screen is, not where it goes back to.
            _ => before
                .iter()
                .find_map(|session| session.find(&window.address)?.1.floating),
        },
        fullscreen: window.fullscreen,
    })
}

/// How a tab's windows are arranged: how its tiles are split, less those that
/// aren't saved.
pub(crate) fn session_layout(
    snapshot: &Snapshot,
    space: &str,
    tab: u8,
    saved: &[session::Window],
    before: &[&Session],
) -> session::Layout {
    let on_tab = |w: &&SpaceWindow| w.space == space && w.tab == Some(tab);
    let index = |address: &str| saved.iter().position(|t| t.address == address);
    let mut windows: Vec<&SpaceWindow> = snapshot.space_windows.iter().filter(on_tab).collect();
    // The one that shows comes first in its group.
    windows.sort_by_key(|w| w.focus);
    let place = snapshot.places.get(&(space.to_string(), tab));

    let tiled: Vec<&&SpaceWindow> = windows.iter().filter(|w| !w.floating).collect();
    let tiles = if !place.is_some_and(|p| p.dwindle) {
        None
    } else if tiled.iter().any(|w| w.fullscreen != 0) {
        // It says where the screen is, not its tile. What it's among hasn't
        // changed as long as the same windows are.
        before
            .iter()
            .find_map(|session| layout_before(session, tab, saved, &tiled))
    } else {
        let mut groups: Vec<(Vec<String>, Rect)> = Vec::new();
        for window in &tiled {
            match groups
                .iter_mut()
                .find(|(shown, _)| window.grouped.contains(&shown[0]))
            {
                Some((group, _)) => group.push(window.address.clone()),
                None => {
                    let mut rect = window.rect;
                    if window.grouped.len() > 1 {
                        rect.y -= snapshot.group_bar;
                        rect.h += snapshot.group_bar;
                    }
                    groups.push((vec![window.address.clone()], rect));
                }
            }
        }
        layout::find(&groups, snapshot.border)
            .and_then(|tree| tree.filter_map(&|address| index(address)))
    };
    session::Layout {
        tiles,
        focused: windows.iter().find_map(|w| index(&w.address)),
        monitor: place.map(|p| p.monitor.clone()).filter(|m| !m.is_empty()),
    }
}

/// How a tab's tiles were split before, if by the same windows.
fn layout_before(
    before: &Session,
    tab: u8,
    saved: &[session::Window],
    tiled: &[&&SpaceWindow],
) -> Option<Tree<usize>> {
    let there: BTreeSet<&str> = tiled
        .iter()
        .map(|w| w.address.as_str())
        .filter(|address| saved.iter().any(|t| t.address == *address))
        .collect();
    let (space, _) = before.find(there.first()?)?;
    let tiles = space.layouts.get(&tab)?.tiles.as_ref()?;
    let address = |window: &usize| space.windows.get(*window).map(|t| t.address.as_str());
    let were: BTreeSet<&str> = tiles.windows().into_iter().filter_map(address).collect();
    if were != there {
        return None;
    }
    tiles.filter_map(&|window| {
        let address = address(window)?;
        saved.iter().position(|t| t.address == address)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::restore::test_entries;
    use crate::terminal;
    use space_session::{Restore, WindowReport};

    fn space_win(address: &str, pid: u32, class: &str, floating: bool) -> SpaceWindow {
        SpaceWindow {
            address: address.into(),
            place: terminal::Place { pid, nth: 0, of: 1 },
            space: "s1".into(),
            tab: Some(1),
            class: class.into(),
            title: String::new(),
            rect: Rect::default(),
            floating,
            fullscreen: 0,
            grouped: vec![],
            focus: 0,
        }
    }

    #[test]
    fn capture_order_and_skip_semantics() {
        let entries = test_entries();
        let mut live = Live::default();
        let browsers = Browsers::new(
            HashMap::from([(
                "0x2".into(),
                Browser {
                    name: "chromium".into(),
                    class: "chromium".into(),
                    profile: Some("Default".into()),
                    app: false,
                    urls: vec!["https://a/".into()],
                    tab: 0,
                },
            )]),
            crate::browser::ADAPTERS,
        );

        // Reported non-terminal window wins over desktop entry (and keeps entry as fallback).
        let mut report = WindowReport::new(20, "1");
        report.restore = Some(Restore::new(vec![
            "/home/u/.local/bin/zathura-resume".into(),
            "/docs/a.pdf".into(),
        ]));
        live.window_reports.insert("0x1".into(), report);
        let zathura = space_win("0x1", 20, "org.pwmt.zathura", false);
        assert_eq!(
            capture_window(
                &zathura,
                &live,
                std::slice::from_ref(&zathura),
                &browsers,
                &entries
            ),
            Capture::Saved(session::WindowKind::App(session::App {
                class: "org.pwmt.zathura".into(),
                entry: Some("org.pwmt.zathura".into()),
                restore: Some(Restore::new(vec![
                    "/home/u/.local/bin/zathura-resume".into(),
                    "/docs/a.pdf".into(),
                ])),
            }))
        );

        // Noted browser saves as Browser; unnoted/incognito chromium returns Skip
        // so it never falls through to chromium.desktop.
        let noted_browser = space_win("0x2", 30, "chromium", false);
        assert!(matches!(
            capture_window(
                &noted_browser,
                &live,
                std::slice::from_ref(&noted_browser),
                &browsers,
                &entries
            ),
            Capture::Saved(session::WindowKind::Browser(_))
        ));
        let incognito = space_win("0x3", 30, "chromium", false);
        assert_eq!(
            capture_window(
                &incognito,
                &live,
                std::slice::from_ref(&incognito),
                &browsers,
                &entries
            ),
            Capture::Skip
        );

        // Regular app saves via desktop entry; floating dialog sharing pid returns Skip.
        let main_app = space_win("0x4", 40, "Files", false);
        let dialog = space_win("0x5", 40, "Files", true);
        let all = [main_app.clone(), dialog.clone()];
        assert_eq!(
            capture_window(&main_app, &live, &all, &browsers, &entries),
            Capture::Saved(session::WindowKind::App(session::App {
                class: "Files".into(),
                entry: Some("files".into()),
                restore: None,
            }))
        );
        assert_eq!(
            capture_window(&dialog, &live, &all, &browsers, &entries),
            Capture::Skip
        );

        // Unknown class passes.
        let unknown = space_win("0x6", 50, "Unknown", false);
        assert_eq!(
            capture_window(
                &unknown,
                &live,
                std::slice::from_ref(&unknown),
                &browsers,
                &entries
            ),
            Capture::Pass
        );

        // Placeholder windows are skipped even if Quickshell has a desktop entry.
        let mut ph = space_win("0x7", 60, "org.quickshell", false);
        ph.title = placeholder::title("1-s1-0");
        assert_eq!(
            capture_window(&ph, &live, std::slice::from_ref(&ph), &browsers, &entries),
            Capture::Skip
        );
    }
}
