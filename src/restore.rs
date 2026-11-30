//! Capturing the running desktop into a `Session` (`session_of`) and opening a
//! saved session back up after a restart (`restore`).

use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::Result;

use crate::adapters::{self, ADAPTERS, Seen};
use crate::browser::{Browser, Browsers};
use crate::commands::{fresh_space, live_selector, remember, session_selector, session_workspace};
use crate::config::Config;
use crate::desktop;
use crate::hypr::{self, Hypr};
use crate::launch;
use crate::layout::{self, Rect, Tree};
use crate::live::{Live, Row, Snapshot, SpaceWindow};
use crate::monitors::Blocks;
use crate::name::{self, HOME};
use crate::paths;
use crate::reserve;
use crate::session::{self, Session};
use crate::shell;
use crate::spaces::Store;
use crate::state;
use crate::terminal;

/// How long restored windows' placeholders have to show up before their tabs
/// are shown without them.
const PLACEHOLDER_TIMEOUT: Duration = Duration::from_secs(10);

/// How often to look for restored commands that ended before their window
/// showed up, while waiting for windows.
const POLL: Duration = Duration::from_millis(50);

/// Says a restore is running until dropped, by a file naming this process,
/// for `space events`.
struct Running(PathBuf);

impl Running {
    /// `None` when the file can't be written: the restore goes on without it.
    fn mark(path: &Path) -> Option<Self> {
        let pid = std::process::id();
        let started = space_session::process_started(pid)?;
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).ok()?;
        }
        std::fs::write(path, format!("{pid} {started}\n")).ok()?;
        Some(Self(path.to_path_buf()))
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Whether a `space restore` is opening a saved session now.
pub(crate) fn running() -> bool {
    running_at(&paths::restoring_file())
}

/// Whether the file at `path` names a live process. One a restore that was
/// killed left behind names a process that's gone, or a newer one with the
/// same id, which started later.
fn running_at(path: &Path) -> bool {
    let Ok(text) = std::fs::read_to_string(path) else {
        return false;
    };
    let mut parts = text.split_whitespace();
    let (Some(pid), Some(started)) = (parts.next().and_then(|p| p.parse().ok()), parts.next())
    else {
        return false;
    };
    space_session::process_started(pid).as_deref() == Some(started)
}

/// Where restored windows wait, out of sight, until their tab is shown whole:
/// here, or on a workspace named after it, one for each class opened under a
/// rule (`Lane`).
const HIDDEN: &str = "special:omarchy-spaces";

/// Whether a workspace is one where restored windows wait.
fn is_hidden(workspace: &str) -> bool {
    workspace
        .strip_prefix(HIDDEN)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('-'))
}

/// Placeholders for restored windows until they're open: a window for each,
/// showing its app's icon.
const PLACEHOLDER: &str = include_str!("placeholder.qml");

/// What a placeholder's title starts with, its class being Quickshell's.
const PLACEHOLDER_TITLE: &str = "omarchy-spaces placeholder ";

/// The browser's windows in sessions, latest first, by address.
pub(crate) fn known_browsers(sessions: &[&Session]) -> HashMap<String, Browser> {
    sessions
        .iter()
        .rev()
        .flat_map(|session| &session.spaces)
        .flat_map(|space| &space.windows)
        .filter_map(|w| Some((w.address.clone(), w.browser()?.clone())))
        .collect()
}

/// The session to save: every space with a terminal or a browser's window, in
/// the sidebar's order.
/// `before` are the ones before it, latest first, for how windows were
/// arranged before one of them went fullscreen.
pub(crate) fn session_of(
    instance: &str,
    rows: &[Row],
    live: &Live,
    snapshot: &Snapshot,
    browsers: &Browsers,
    before: &[&Session],
) -> Session {
    let spaces = rows
        .iter()
        .filter_map(|row| {
            let in_space: Vec<&SpaceWindow> = snapshot
                .space_windows
                .iter()
                .filter(|w| w.space == row.id && !is_placeholder(&w.class, &w.title))
                .collect();
            let seen = Seen {
                live,
                browsers,
                windows: &snapshot.space_windows,
            };
            let mut windows: Vec<session::Window> = Vec::new();
            let mut taken: HashSet<&str> = HashSet::new();
            for adapter in ADAPTERS {
                for window in &in_space {
                    if taken.contains(window.address.as_str()) {
                        continue;
                    }
                    if let Some(kind) = adapter.save(window, &seen) {
                        taken.insert(&window.address);
                        windows.extend(session_window(snapshot, window, kind, before));
                    } else if adapter.claims(window) {
                        taken.insert(&window.address);
                    }
                }
            }
            // Only what an adapter saved makes it worth opening again.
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

/// `space restore`: the spaces that were up before Hyprland last restarted,
/// with their ids, in new windows arranged as they were, or those of an
/// earlier session kept in `file`. They're struck off once their windows are
/// on their way, so none opens twice. It takes you back to the space you were
/// in, unless you have started on something else. The plugin runs it as it
/// starts.
pub fn restore(file: Option<PathBuf>, auto: bool) -> Result<()> {
    // A mistake in the config shouldn't cost you your spaces.
    let config = Config::load_or_default();
    if auto && !config.restore.auto {
        return Ok(());
    }
    let hypr = Hypr::from_env()?;
    let state_dir = paths::state_dir();
    let Some(_lock) = session::lock_restore(&state_dir)? else {
        println!("Already restoring");
        return Ok(());
    };
    session::set_aside(&state_dir, &hypr.instance)?;
    if let Some(file) = file {
        session::set_previous_from(&state_dir, &file)?;
    }
    let Some(mut session) = session::previous(&state_dir)? else {
        println!("Nothing to restore");
        return Ok(());
    };
    let _running = Running::mark(&paths::restoring_file());

    let start = hypr.active_workspace()?;
    let events = hypr.events()?;
    // Any Quickshell window, as Hyprland doesn't know a placeholder's title
    // yet as it opens.
    let _placeholders = HiddenRule::on(
        &hypr,
        "omarchy-spaces-placeholders".into(),
        "^org\\.quickshell$".into(),
        format!("{HIDDEN} silent"),
    );
    let now = state::now();
    let mut spaces: Vec<Restoring> = Vec::new();
    for saved in session
        .spaces
        .iter()
        .filter(|space| !space.windows.is_empty())
    {
        let id = match saved.windows.first() {
            Some(first) if !saved.home => fresh_space(&hypr, first.tab, saved.id.as_deref())?,
            _ => HOME.to_string(),
        };
        // In the sidebar, they keep their order.
        let order = now + spaces.len() as u64;
        spaces.push(Restoring::new(saved.clone(), id, order, now, &config));
    }

    // Every window's placeholder opens first, then the windows start.
    let with_placeholders = launch::on_path("qs")
        && spaces
            .iter()
            .any(|space| space.slots.iter().any(|slot| slot.app.is_some()))
        && open_placeholders(&hypr, &spaces)
            .inspect_err(|e| eprintln!("space: warning: {e:#}"))
            .is_ok();
    let mut lanes = lanes(&hypr, &config, &mut spaces);
    session.spaces.clear();
    session::set_previous(&state_dir, &session)?;

    let mut opened: HashSet<String> = HashSet::new();
    let mut revealed = false;
    let mut landed = false;
    let placeholder_deadline = Instant::now() + PLACEHOLDER_TIMEOUT;
    loop {
        let now = Instant::now();
        if !revealed
            && (!with_placeholders
                || now >= placeholder_deadline
                || spaces.iter().all(Restoring::ready))
        {
            revealed = true;
            for space in &mut spaces {
                space.prune_closed(&hypr);
                space.reveal(&hypr);
            }
            let active = spaces.iter().find(|space| space.saved.active);
            let back = active.and_then(Restoring::back);
            landed = go_back(&hypr, &start, &opened, back.as_deref(), false)?;
        }
        for lane in &mut lanes {
            lane.check(&hypr, &config, &mut spaces, &mut opened, now);
        }

        let until = std::iter::once((!revealed).then_some(placeholder_deadline))
            .chain(lanes.iter().map(Lane::due))
            .flatten()
            .min();
        let Some(until) = until else {
            break;
        };
        let mut left = until.saturating_duration_since(now);
        // To see that a command has ended.
        if lanes.iter().any(Lane::polls) {
            left = left.min(POLL);
        }
        let event = match events.recv_timeout(left) {
            Ok(event) => event,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
            // Left to time out.
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                std::thread::sleep(left);
                continue;
            }
        };
        let Some((address, workspace, class, title)) = window_opened(&event) else {
            continue;
        };
        if workspace == HIDDEN && is_placeholder(&class, &title) {
            // None found: another restore's.
            let found = spaces
                .iter()
                .enumerate()
                .find_map(|(s, space)| Some((s, space.placeholder_of(&title)?)));
            if let Some((s, n)) = found {
                opened.insert(address.clone());
                spaces[s].placeholder_opened(&hypr, n, address);
            }
            continue;
        }
        // Wherever it opened, as one given up on may have opened once its
        // rule was gone.
        let told = token_of(&hypr, &address).and_then(|token| {
            spaces
                .iter()
                .enumerate()
                .find_map(|(s, space)| Some((s, space.told_by(&token)?)))
        });
        if let Some((s, n)) = told {
            opened.insert(address.clone());
            match lanes.iter_mut().find(|lane| lane.waits_for(s, n)) {
                Some(lane) => lane.found(Some((s, n)), address),
                None => spaces[s].arrive(&hypr, n, Some(address)),
            }
            continue;
        }
        // Else left to `bring_out_late`.
        if let Some(lane) = lanes
            .iter_mut()
            .find(|lane| !lane.together && lane.workspace == workspace)
        {
            lane.found(None, address);
        }
    }

    for space in &mut spaces {
        space.prune_closed(&hypr);
        // Nothing to note when every restored command has ended.
        if space.slots.iter().any(|slot| slot.address.is_some()) {
            space.note_restored(&hypr, &config)?;
        }
        if space.slots.iter().any(|slot| slot.address.is_some()) {
            space.describe()?;
        }
        if space.saved.active && !landed {
            landed = go_back(&hypr, &start, &opened, space.back().as_deref(), true)?;
        }
    }
    bring_out_late(&hypr, &mut spaces);
    let count = spaces.len();
    let plural = if count == 1 { "" } else { "s" };
    println!("Restored {count} space{plural}");
    Ok(())
}

/// Takes you to the tab you were on, unless you have started on something
/// else or, unless `empty` will do, nothing is open there yet. Whether it did.
fn go_back(
    hypr: &Hypr,
    start: &hypr::Workspace,
    opened: &HashSet<String>,
    back: Option<&str>,
    empty: bool,
) -> Result<bool> {
    let Some(back) = back else {
        return Ok(false);
    };
    let name = back.strip_prefix("name:").unwrap_or(back);
    let there = |ws: &hypr::Workspace| ws.name == name && ws.windows > 0;
    if !empty && !hypr.workspaces()?.iter().any(there) {
        return Ok(false);
    }
    if still_at(hypr, start, opened)? {
        // A tab that isn't there yet is made on the monitor you are on.
        let blocks = Blocks::load();
        let key = name::locate(back.parse().unwrap_or(0), name).key();
        if let Some(monitor) = key.and_then(|key| blocks.monitor(key))
            && monitor != start.monitor
        {
            hypr.dispatch(&hypr::focus_monitor(monitor))?;
        }
        let selector = hypr::selector_for(&hypr.workspaces()?, name);
        hypr.dispatch(&hypr::focus_workspace(&selector))?;
    }
    Ok(true)
}

/// Whether you are where you started, on a workspace that had nothing on it
/// and has nothing but what was `opened` now.
fn still_at(hypr: &Hypr, start: &hypr::Workspace, opened: &HashSet<String>) -> Result<bool> {
    let now = hypr.active_workspace()?;
    Ok(now.name == start.name
        && hypr
            .clients()?
            .iter()
            .filter(|c| c.workspace.name == now.name)
            .all(|c| opened.contains(&c.address)))
}

/// Opens placeholders for the spaces' windows still to open, out of sight,
/// all from one process.
fn open_placeholders(hypr: &Hypr, spaces: &[Restoring]) -> Result<()> {
    let file = paths::runtime_dir().join("placeholder.qml");
    std::fs::create_dir_all(paths::runtime_dir())?;
    std::fs::write(&file, PLACEHOLDER)?;
    let windows: Vec<serde_json::Value> = spaces
        .iter()
        .flat_map(|space| {
            (0..space.slots.len()).filter_map(|n| {
                let app = space.slots[n].app.as_ref()?;
                let title = space.placeholder_title(n);
                let icon = desktop::icon(app).unwrap_or_default();
                Some(serde_json::json!({ "title": title, "app": app, "icon": icon }))
            })
        })
        .collect();
    let command = format!(
        "{} qs -p {}",
        launch::app_launcher(),
        terminal::shell_quote(&file.to_string_lossy())
    );
    let windows = serde_json::to_string(&windows)?;
    let env = [("SPACES_PLACEHOLDERS", windows.as_str())];
    let command = terminal::command_in(&command, &paths::home(), &env);
    hypr.dispatch(&hypr::exec_on(&command, &format!("{HIDDEN} silent")))
}

/// A space being restored.
struct Restoring {
    saved: session::Space,
    id: String,
    /// Its windows, in the order of `saved`'s.
    slots: Vec<Slot>,
    /// Whether its tabs show yet.
    revealed: bool,
    /// Its place in the sidebar, unless it kept one from before the restart.
    order: u64,
    /// When the restore started: a place given since is the watcher's.
    since: u64,
}

/// A saved window of a space being restored.
struct Slot {
    /// The desktop entry of the app whose icon its placeholder shows, `None`
    /// when it isn't opened again.
    app: Option<String>,
    /// The window, once open.
    address: Option<String>,
    /// Its placeholder, until it's open.
    placeholder: Option<String>,
    /// Whether it's still to show up.
    waiting: bool,
    /// Whether it was started on its own, given its token.
    tokened: bool,
}

impl Restoring {
    fn new(saved: session::Space, id: String, order: u64, since: u64, config: &Config) -> Self {
        let slots = saved
            .windows
            .iter()
            .map(|window| {
                let app = match adapters::of(window) {
                    Some(adapter) => adapter.app(window).filter(|_| adapter.wanted(config)),
                    None => {
                        eprintln!("space: warning: {} isn't opened again", described(window));
                        None
                    }
                };
                Slot {
                    waiting: app.is_some(),
                    app,
                    address: None,
                    placeholder: None,
                    tokened: false,
                }
            })
            .collect();
        Restoring {
            slots,
            saved,
            id,
            revealed: false,
            order,
            since,
        }
    }

    fn tabs(&self) -> BTreeSet<u8> {
        self.saved.windows.iter().map(|w| w.tab).collect()
    }

    /// The tab you were on.
    fn back(&self) -> Option<String> {
        let first = self.saved.windows.first()?.tab;
        Some(session_selector(
            &[],
            &self.id,
            self.saved.last.unwrap_or(first),
        ))
    }

    /// Starts its `n`th window on its own with `command`, out of sight on
    /// `workspace`, given its token.
    fn start(&mut self, hypr: &Hypr, n: usize, command: &str, workspace: &str) -> Result<()> {
        let token = terminal::shell_quote(&self.token(n));
        let command = format!("export {}={token} && {command}", shell::RESTORE);
        self.slots[n].tokened = true;
        hypr.dispatch(&hypr::exec_on(&command, &format!("{workspace} silent")))
    }

    /// Which of its windows not open yet, given up on or not, was given
    /// `token`.
    fn told_by(&self, token: &str) -> Option<usize> {
        (0..self.slots.len()).find(|n| {
            let slot = &self.slots[*n];
            slot.tokened && slot.address.is_none() && self.token(*n) == token
        })
    }

    /// Which of its windows a placeholder, by its `title`, is for.
    fn placeholder_of(&self, title: &str) -> Option<usize> {
        (0..self.slots.len()).find(|n| title == self.placeholder_title(*n))
    }

    /// Takes its `n`th window's placeholder, now open, unless it's too late
    /// to: the window beat it, or its tab shows already.
    fn placeholder_opened(&mut self, hypr: &Hypr, n: usize, address: String) {
        if self.revealed || !self.slots[n].waiting {
            if let Err(e) = hypr.dispatch(&hypr::close_window(&address)) {
                eprintln!("space: warning: {e:#}");
            }
            return;
        }
        // Drawn whole where it goes, as the tab's other windows are.
        if let Err(e) = hypr.dispatch(&hypr::stop_animating(&address)) {
            eprintln!("space: warning: {e:#}");
        }
        self.slots[n].placeholder = Some(address);
    }

    /// Takes its `n`th window, now open, or not (then nothing): put where
    /// its placeholder is, or shown with its tab once that shows.
    fn arrive(&mut self, hypr: &Hypr, n: usize, address: Option<String>) {
        self.slots[n].waiting = false;
        if self.revealed {
            self.swap_in(hypr, n, address);
            return;
        }
        self.slots[n].address = address;
        if let Some(placeholder) = self.slots[n].placeholder.take()
            && let Err(e) = hypr.dispatch(&hypr::close_window(&placeholder))
        {
            eprintln!("space: warning: {e:#}");
        }
    }

    /// Whether each of its windows still to come has something to show.
    fn ready(&self) -> bool {
        (0..self.slots.len()).all(|n| !self.slots[n].waiting || self.shown(n).is_some())
    }

    /// The title of its `n`th window's placeholder.
    fn placeholder_title(&self, n: usize) -> String {
        format!("{PLACEHOLDER_TITLE}{}", self.token(n))
    }

    /// What tells the process opening its `n`th window from others.
    fn token(&self, n: usize) -> String {
        format!("{}-{}-{n}", std::process::id(), self.id)
    }

    /// The window that shows for its `n`th: its own, or its placeholder.
    fn shown(&self, n: usize) -> Option<String> {
        let slot = &self.slots[n];
        slot.address.clone().or(slot.placeholder.clone())
    }

    /// Brings its tabs out of hiding, each with its windows arranged as they
    /// were, all at once, and gives it back its name.
    fn reveal(&mut self, hypr: &Hypr) {
        self.revealed = true;
        for key in self.tabs() {
            let selector = live_selector(hypr, &self.id, key);
            let windows: Vec<String> = (0..self.slots.len())
                .filter(|n| self.saved.windows[*n].tab == key)
                .filter_map(|n| self.shown(n))
                .collect();
            let moves = windows
                .iter()
                .map(|address| (address.clone(), selector.clone()))
                .collect();
            self.arrange(hypr, key, moves, windows);
            reserve::release(&paths::reserved_dir(), &session_workspace(&self.id, key));
        }
        if (0..self.slots.len()).any(|n| self.shown(n).is_some())
            && let Err(e) = self.describe()
        {
            eprintln!("space: warning: {e:#}");
        }
    }

    /// Puts its `n`th window, now open (or not, then nothing), where its
    /// placeholder is, and closes that.
    fn swap_in(&mut self, hypr: &Hypr, n: usize, address: Option<String>) {
        let placeholder = self.slots[n].placeholder.take();
        self.slots[n].address = address.clone();
        let key = self.saved.windows[n].tab;
        let mut moves = Vec::new();
        if let Some(placeholder) = &placeholder {
            moves.push((placeholder.clone(), HIDDEN.to_string()));
        }
        if let Some(address) = &address {
            moves.push((address.clone(), live_selector(hypr, &self.id, key)));
        }
        if moves.is_empty() {
            return;
        }
        self.arrange(hypr, key, moves, address.into_iter().collect());
        if let Some(placeholder) = &placeholder
            && let Err(e) = hypr.dispatch(&hypr::close_window(placeholder))
        {
            eprintln!("space: warning: {e:#}");
        }
    }

    /// Notes it for `watch`, without the windows the config doesn't have
    /// opened again, so what they hold isn't saved.
    fn note_restored(&self, hypr: &Hypr, config: &Config) -> Result<()> {
        let mut restored = self.saved.clone();
        for (window, slot) in restored.windows.iter_mut().zip(&self.slots) {
            window.address = slot.address.clone().unwrap_or_default();
        }
        // A browser's window holds its pages though no adapter opens it.
        let wanted = |window: &session::Window| match adapters::of(window) {
            Some(adapter) => adapter.wanted(config),
            None => config.restore.browsers || window.browser().is_none(),
        };
        if !restored.windows.iter().all(wanted) {
            let mut kept = Vec::new();
            let mut remap = HashMap::new();
            for (i, window) in restored.windows.into_iter().enumerate() {
                if wanted(&window) {
                    remap.insert(i, kept.len());
                    kept.push(window);
                }
            }
            restored.windows = kept;
            for layout in restored.layouts.values_mut() {
                layout.tiles = layout
                    .tiles
                    .as_ref()
                    .and_then(|t| t.filter_map(&|i| remap.get(i).copied()));
                layout.focused = layout.focused.and_then(|i| remap.get(&i).copied());
            }
        }
        session::add_restored(&paths::state_dir(), &hypr.instance, restored)
    }

    /// Drops any restored window addresses that have already closed (such as
    /// a self-restored attach command whose remote pane was closed while away),
    /// so `arrange()` cleanly redistributes their room.
    fn prune_closed(&mut self, hypr: &Hypr) {
        if !self.slots.iter().any(|slot| slot.address.is_some()) {
            return;
        }
        let Ok(clients) = hypr.clients() else {
            return;
        };
        let live: HashSet<&str> = clients.iter().map(|c| c.address.as_str()).collect();
        for slot in &mut self.slots {
            if slot
                .address
                .as_deref()
                .is_some_and(|address| !live.contains(address))
            {
                slot.address = None;
            }
        }
    }

    /// Arranges a tab's windows as they were, once `moves` are made, and
    /// animates those placed without their animation (`animate`) again.
    fn arrange(&self, hypr: &Hypr, key: u8, moves: Vec<(String, String)>, animate: Vec<String>) {
        let shown: Vec<Option<String>> = (0..self.slots.len()).map(|n| self.shown(n)).collect();
        // Everything is open; only where is off.
        if let Err(e) = arrange(hypr, &self.id, key, &self.saved, &shown, moves, animate) {
            eprintln!("space: warning: {e:#}");
        }
    }

    /// Gives it back its name, its icon and its tabs' names. Again once more
    /// tabs are up, as the watcher forgets the names of tabs that aren't, and
    /// may have made the space's entry by now.
    fn describe(&self) -> Result<()> {
        let saved = &self.saved;
        let mut store = Store::lock(&paths::state_dir())?;
        let entry = store.entry(&self.id);
        for (tab, name) in &saved.tabs {
            entry.tabs.entry(*tab).or_insert_with(|| name.clone());
        }
        for (key, value) in &saved.meta {
            entry
                .meta
                .entry(key.clone())
                .or_insert_with(|| value.clone());
        }
        if !saved.home {
            entry.name = entry.name.take().or_else(|| saved.name.clone());
            entry.icon = entry.icon.take().or_else(|| saved.icon.clone());
            entry.folder = entry.folder.take().or_else(|| saved.folder.clone());
            if entry.order == 0 || entry.order >= self.since {
                entry.order = self.order;
            }
        }
        store.save()?;
        drop(store);
        if let Some(last) = saved.last.filter(|_| !saved.home) {
            remember(&self.id, last);
        }
        Ok(())
    }
}

/// Ephemeral marker created while waiting for a restored terminal window.
/// `space shell --exec` removes it if the command exits before mapping a
/// window, letting `space restore` stop waiting for it right away.
struct RestoreWaitingGuard {
    path: Option<PathBuf>,
}

impl RestoreWaitingGuard {
    fn create(token: &str) -> Self {
        let Some(path) = shell::restore_waiting_path(token) else {
            return Self { path: None };
        };
        let created = path
            .parent()
            .is_none_or(|dir| std::fs::create_dir_all(dir).is_ok())
            && std::fs::File::create(&path).is_ok();
        Self {
            path: created.then_some(path),
        }
    }

    fn exited_early(&self) -> bool {
        self.path.as_ref().is_some_and(|path| !path.exists())
    }
}

impl Drop for RestoreWaitingGuard {
    fn drop(&mut self) {
        if let Some(path) = &self.path {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// The token the process of the window at `address` was given, if any.
fn token_of(hypr: &Hypr, address: &str) -> Option<String> {
    let clients = hypr.clients().ok()?;
    let client = clients.iter().find(|c| c.address == address)?;
    terminal::given(u32::try_from(client.pid).ok()?, shell::RESTORE)
}

/// Has windows whose class matches `pattern` open out of sight, `on` a hidden
/// workspace, while it's held, under a rule `name`d its own, so rules can be
/// on at once. Those no saved window takes come to where you are once
/// restoring is done (`bring_out_late`).
struct HiddenRule<'a> {
    hypr: &'a Hypr,
    name: String,
    pattern: String,
    on: String,
}

impl<'a> HiddenRule<'a> {
    fn on(hypr: &'a Hypr, name: String, pattern: String, on: String) -> Self {
        let rule = HiddenRule {
            hypr,
            name,
            pattern,
            on,
        };
        rule.set(true);
        rule
    }

    fn set(&self, enabled: bool) {
        let rule = hypr::open_class_on(&self.name, &self.pattern, &self.on, enabled);
        if let Err(e) = self.hypr.eval(&rule) {
            eprintln!("space: warning: {e:#}");
        }
    }
}

impl Drop for HiddenRule<'_> {
    fn drop(&mut self) {
        self.set(false);
    }
}

/// The address, workspace, class and title of a window that an event says
/// opened.
fn window_opened(event: &str) -> Option<(String, String, String, String)> {
    let mut fields = event.strip_prefix("openwindow>>")?.splitn(4, ',');
    let address = format!("0x{}", fields.next()?.trim_start_matches("0x"));
    let on = fields.next()?.to_string();
    let class = fields.next()?.to_string();
    let title = fields.next().unwrap_or_default().to_string();
    Some((address, on, class, title))
}

/// Whether a window, by its class and title, is a placeholder.
fn is_placeholder(class: &str, title: &str) -> bool {
    class == "org.quickshell" && title.starts_with(PLACEHOLDER_TITLE)
}

/// Whether an event says a window opened where restored windows wait.
pub(crate) fn opens_out_of_sight(event: &str) -> bool {
    window_opened(event).is_some_and(|(_, on, ..)| is_hidden(&on))
}

/// Brings windows left out of sight with no restore to take them, as a
/// terminal that showed up after its restore gave up on it, to where you are,
/// unless a restore is running. Whether none was. `watch` runs it.
pub(crate) fn bring_out_strays(hypr: &Hypr) -> bool {
    match session::lock_restore(&paths::state_dir()) {
        Ok(None) => false,
        Ok(Some(_restoring)) => {
            bring_out_late(hypr, &mut []);
            true
        }
        Err(e) => {
            eprintln!("space: warning: {e:#}");
            true
        }
    }
}

/// Brings windows that showed up too late to be shown with their tab, out of
/// hiding, onto it. A placeholder goes, and any other window, as a browser may
/// open more than asked, comes to where you are.
fn bring_out_late(hypr: &Hypr, spaces: &mut [Restoring]) {
    let (Ok(clients), Ok(here)) = (hypr.clients(), hypr.active_workspace()) else {
        return;
    };
    let here = hypr::selector_for(&hypr.workspaces().unwrap_or_default(), &here.name);
    for client in clients.iter().filter(|c| is_hidden(&c.workspace.name)) {
        if is_placeholder(&client.class, &client.title) {
            if let Err(e) = hypr.dispatch(&hypr::close_window(&client.address)) {
                eprintln!("space: warning: {e:#}");
            }
            continue;
        }
        let found = token_of(hypr, &client.address).and_then(|token| {
            spaces
                .iter()
                .enumerate()
                .find_map(|(s, space)| Some((s, space.told_by(&token)?)))
        });
        match found {
            Some((s, n)) => spaces[s].swap_in(hypr, n, Some(client.address.clone())),
            None => {
                let moved = hypr.dispatch(&hypr::move_window(Some(&client.address), &here, false));
                let animated =
                    moved.and_then(|()| hypr.dispatch(&hypr::animate_again(&client.address)));
                if let Err(e) = animated {
                    eprintln!("space: warning: {e:#}");
                }
            }
        }
    }
}

/// Saved windows told apart alike once they open, started out of sight:
/// those whose processes keep their token, all at once, or those of a class,
/// on a workspace of their own under a rule for it, a start at a time, as
/// windows of a class that open together can't be told apart by their start.
struct Lane<'a> {
    /// Where its windows open.
    workspace: String,
    /// Whether its windows are told by their token alone, so start at once.
    together: bool,
    /// Its rule, for windows of a class, until it has started all of them.
    rule: Option<HiddenRule<'a>>,
    /// Its windows still to start, by space and place.
    queued: VecDeque<(usize, usize)>,
    /// What it has started, still to be put in its places.
    started: Vec<Started>,
}

/// A start of a saved window, and what it has opened so far.
struct Started {
    /// Its place, by space and place.
    window: (usize, usize),
    /// The first window it opened.
    found: Option<String>,
    deadline: Instant,
    /// When the last window it opened did.
    last: Instant,
    /// How long it has to open more after the first.
    settle: Duration,
    /// The marker its command removes if it ends before its window opens,
    /// for windows started together.
    guard: Option<RestoreWaitingGuard>,
}

impl Started {
    /// When it's due to be put in its place: once it has opened and nothing
    /// more has for a while, or it has had its time.
    fn due(&self) -> Instant {
        match &self.found {
            Some(_) => (self.last + self.settle).min(self.deadline),
            None => self.deadline,
        }
    }
}

/// The lanes of the saved windows that the config has opened again, each with
/// what it can start started.
fn lanes<'a>(hypr: &'a Hypr, config: &Config, spaces: &mut [Restoring]) -> Vec<Lane<'a>> {
    let mut lanes: Vec<Lane> = Vec::new();
    // By their class's pattern, `None` for those told by their token.
    let mut patterns: Vec<Option<String>> = Vec::new();
    for (s, space) in spaces.iter().enumerate() {
        for n in 0..space.slots.len() {
            let Some(adapter) = adapters::of(&space.saved.windows[n]) else {
                continue;
            };
            if !space.slots[n].waiting {
                continue;
            }
            let pattern = adapter.pattern(&space.saved.windows[n]);
            if let Some(lane) = patterns.iter().position(|known| *known == pattern) {
                lanes[lane].queued.push_back((s, n));
                continue;
            }
            let (workspace, rule) = match &pattern {
                None => (HIDDEN.to_string(), None),
                Some(pattern) => {
                    let workspace = format!("{HIDDEN}-{}", lanes.len());
                    let name = format!("omarchy-spaces-restore-{}", lanes.len());
                    let on = format!("{workspace} silent");
                    let rule = HiddenRule::on(hypr, name, pattern.clone(), on);
                    (workspace, Some(rule))
                }
            };
            lanes.push(Lane {
                workspace,
                together: pattern.is_none(),
                rule,
                queued: VecDeque::from([(s, n)]),
                started: Vec::new(),
            });
            patterns.push(pattern);
        }
    }
    for lane in &mut lanes {
        lane.next(hypr, config, spaces);
    }
    lanes
}

impl Lane<'_> {
    /// Starts what it can: all it has together, else one once what it
    /// started is in its places. Done, it lifts its rule.
    fn next(&mut self, hypr: &Hypr, config: &Config, spaces: &mut [Restoring]) {
        while self.together || self.started.is_empty() {
            let Some((s, n)) = self.queued.pop_front() else {
                break;
            };
            let window = &spaces[s].saved.windows[n];
            let Some(adapter) = adapters::of(window) else {
                continue;
            };
            // Nothing it can open: no fault of the app's.
            let Some(command) = adapter.command(window, config, &spaces[s].id) else {
                spaces[s].arrive(hypr, n, None);
                continue;
            };
            let (timeout, settle) = adapter.timing();
            // Its token tells its one window.
            let settle = if self.together {
                Duration::ZERO
            } else {
                settle
            };
            let guard = self
                .together
                .then(|| RestoreWaitingGuard::create(&spaces[s].token(n)));
            let now = Instant::now();
            self.started.push(Started {
                window: (s, n),
                found: None,
                deadline: now + timeout,
                last: now,
                settle,
                guard,
            });
            if let Err(e) = spaces[s].start(hypr, n, &command, &self.workspace) {
                eprintln!("space: warning: {e:#}");
                self.give_up(hypr, spaces, self.started.len() - 1);
            }
        }
        if self.queued.is_empty() && self.started.is_empty() {
            self.rule = None;
        }
    }

    /// When the first of what it started is due to be put in its place.
    fn due(&self) -> Option<Instant> {
        self.started.iter().map(Started::due).min()
    }

    /// Whether what it waits for includes a command that may end before its
    /// window opens, which only looking says.
    fn polls(&self) -> bool {
        self.started.iter().any(|started| started.guard.is_some())
    }

    /// Whether it waits for the `n`th window of the `s`th space.
    fn waits_for(&self, s: usize, n: usize) -> bool {
        self.started.iter().any(|started| started.window == (s, n))
    }

    /// Takes a window it started, now open: the `window` given its token, else
    /// the one it's waiting for.
    fn found(&mut self, window: Option<(usize, usize)>, address: String) {
        let started = self
            .started
            .iter_mut()
            .find(|started| window.is_none_or(|window| started.window == window));
        if let Some(started) = started {
            started.found.get_or_insert(address);
            started.last = Instant::now();
        }
    }

    /// Puts what it started in its places once it's due, gives up on what
    /// hasn't opened in its time or whose command has ended, and starts
    /// what's next.
    fn check(
        &mut self,
        hypr: &Hypr,
        config: &Config,
        spaces: &mut [Restoring],
        opened: &mut HashSet<String>,
        now: Instant,
    ) {
        let mut i = 0;
        while i < self.started.len() {
            let started = &self.started[i];
            let exited = started.guard.as_ref().is_some_and(|g| g.exited_early());
            if exited && started.found.is_none() {
                // Nothing is to show for a window whose command has ended.
                let (s, n) = self.started.remove(i).window;
                spaces[s].arrive(hypr, n, None);
            } else if now < started.due() {
                i += 1;
            } else if started.found.is_some() {
                let started = self.started.remove(i);
                let (s, n) = started.window;
                let address = started.found.unwrap_or_default();
                // Drawn whole where it goes, as the tab's other windows are.
                if let Err(e) = hypr.dispatch(&hypr::stop_animating(&address)) {
                    eprintln!("space: warning: {e:#}");
                }
                opened.insert(address.clone());
                spaces[s].arrive(hypr, n, Some(address));
            } else {
                self.give_up(hypr, spaces, i);
            }
        }
        self.next(hypr, config, spaces);
    }

    /// Gives up on the `i`th of what it started. As one started for each in
    /// turn isn't again once a start opens none, so are those of its class
    /// still to start. Windows a start opens beyond the first are left to
    /// `bring_out_late`.
    fn give_up(&mut self, hypr: &Hypr, spaces: &mut [Restoring], i: usize) {
        let started = self.started.remove(i);
        let (s, n) = started.window;
        let window = &spaces[s].saved.windows[n];
        if self.together {
            let workspace = session_workspace(&spaces[s].id, window.tab);
            eprintln!("space: warning: a window for {workspace} hasn't shown up yet");
            spaces[s].arrive(hypr, n, None);
            return;
        }
        let name = adapters::of(window)
            .map(|a| a.name(window))
            .unwrap_or_default();
        eprintln!("space: warning: not all of {name}'s windows opened");
        spaces[s].arrive(hypr, n, None);
        for (s, n) in std::mem::take(&mut self.queued) {
            spaces[s].arrive(hypr, n, None);
        }
    }
}

/// What a saved window is, in a warning.
fn described(window: &session::Window) -> String {
    match &window.kind {
        session::WindowKind::Browser(browser) => format!("a {} window", browser.name),
        _ => "a window".into(),
    }
}

/// Arranges a restored tab's windows as they were, once `moves` (window,
/// workspace) are made, which may make the tab. `addresses` are its windows,
/// in order, those that show. Those placed without their animation
/// (`animate`) animate again once it's drawn.
fn arrange(
    hypr: &Hypr,
    id: &str,
    key: u8,
    saved: &session::Space,
    addresses: &[Option<String>],
    moves: Vec<(String, String)>,
    animate: Vec<String>,
) -> Result<()> {
    let default = session::Layout::default();
    let was = saved.layouts.get(&key).unwrap_or(&default);
    let name = session_workspace(id, key);
    let monitors = hypr.monitors().unwrap_or_default();
    let workspace = hypr.workspaces()?.into_iter().find(|ws| ws.name == name);
    if workspace.is_none() && moves.is_empty() {
        return Ok(());
    }
    // A tab the moves make is new, and laid out as tabs are by default.
    let (layout, on) = match workspace {
        Some(workspace) => (Some(workspace.layout), Some(workspace.monitor)),
        None => (hypr.option_word("general:layout"), None),
    };
    // On the monitor whose tab it is, whichever its connector is now. `home`'s
    // are where Omarchy has them.
    let blocks = Blocks::load();
    let monitor = blocks
        .monitor(key)
        .or(was.monitor.as_deref())
        .filter(|monitor| !saved.home && monitors.iter().any(|m| m.name == *monitor))
        .map(String::from);

    let window = |n: &usize| addresses.get(*n).cloned().flatten();
    let mut tab = layout::Tab {
        tiles: was
            .tiles
            .as_ref()
            .filter(|_| layout.as_deref() == Some("dwindle"))
            .and_then(|tiles| tiles.filter_map(&window)),
        focused: was.focused.as_ref().and_then(window),
        moves,
        animate,
        monitor: monitor
            .clone()
            .filter(|monitor| on.as_ref() != Some(monitor))
            .map(|monitor| (live_selector(hypr, id, key), monitor)),
        ..Default::default()
    };
    let monitor = monitors
        .iter()
        .find(|m| monitor.as_ref().or(on.as_ref()) == Some(&m.name));
    for (n, terminal) in saved.windows.iter().enumerate() {
        let Some(address) = window(&n).filter(|_| terminal.tab == key) else {
            continue;
        };
        if let Some(rect) = terminal.floating {
            tab.floating
                .insert(address.clone(), on_monitor(rect, monitor));
        }
        match terminal.fullscreen {
            0 => {}
            1 => drop(tab.fullscreen.insert(address, "maximized")),
            _ => drop(tab.fullscreen.insert(address, "fullscreen")),
        }
    }
    if tab.is_plain() {
        return Ok(());
    }
    hypr.eval(&tab.script())
}

/// A floating window's place on its monitor, which may be smaller than the
/// one it was on.
fn on_monitor(rect: Rect, monitor: Option<&hypr::Monitor>) -> Rect {
    let Some(monitor) = monitor else {
        return rect;
    };
    let (wide, high) = monitor.size();
    let (w, h) = (rect.w.min(wide), rect.h.min(high));
    Rect {
        x: monitor.x + rect.x.clamp(0, wide - w),
        y: monitor.y + rect.y.clamp(0, high - h),
        w,
        h,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn says_a_restore_is_running_while_marked() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("restoring");
        assert!(!running_at(&path));
        let running = Running::mark(&path).unwrap();
        assert!(running_at(&path));
        drop(running);
        assert!(!running_at(&path), "the mark goes when the restore ends");

        // One left by a restore that was killed doesn't count.
        let pid = std::process::id();
        std::fs::write(&path, format!("{pid} 1\n")).unwrap();
        assert!(!running_at(&path), "same pid, other start time");
        std::fs::write(&path, "garbage").unwrap();
        assert!(!running_at(&path));
    }

    #[test]
    fn wait_for_window_aborts_immediately_when_signal_fires() {
        let (_tx, rx) = std::sync::mpsc::channel::<String>();
        let started = std::time::Instant::now();
        let found = crate::commands::wait_for_window_or_abort(
            &rx,
            "s1:1",
            std::time::Duration::from_secs(5),
            |_| true,
            || true,
        );
        assert_eq!(found, None);
        assert!(
            started.elapsed() < std::time::Duration::from_millis(500),
            "expected immediate abort, took {:?}",
            started.elapsed()
        );
    }
}
