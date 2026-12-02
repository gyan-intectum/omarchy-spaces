//! Capturing the running desktop into a `Session` (`session_of`) and opening a
//! saved session back up after a restart (`restore`).
//!
//! Capture, planning and execution are separate:
//! - Capture asks four ordered sources (terminal, reported `restore`, browser,
//!   desktop entry), ignoring config, stopping at `Capture::Saved` or
//!   `Capture::Skip`.
//! - Planning (`plan`) turns each saved `session::Window` into a `Launch` (or
//!   a `Skip` reason) using `PlanEnv`.
//! - Execution starts terminals all at once on a hidden workspace and starts
//!   apps one at a time per `ClassPattern` lane, matching arrived windows
//!   behind one function (`match_window`) and revealing each tab whole in one
//!   animation-free layout script.

use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::fmt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::Result;

use crate::browser::{Browser, BrowserAdapter, Browsers, ClassPattern};
use crate::commands::{fresh_space, live_selector, remember, session_selector, session_workspace};
use crate::config::Config;
use crate::desktop;
use crate::folder::Folder;
use crate::hypr::{self, Hypr};
use crate::launch;
use crate::layout::{self, Rect, Tree};
use crate::live::{Live, Row, Snapshot, SpaceWindow};
use crate::monitors::Blocks;
use crate::name::{self, HOME};
use crate::paths;
use crate::placeholder;
use crate::reserve;
use crate::session::{self, Session};
use crate::shell;
use crate::spaces::Store;
use crate::state;
use crate::terminal;

/// How long any launched window has to open before the engine gives up on it.
const OPEN_TIMEOUT: Duration = Duration::from_secs(20);

/// How long a class lane waits for extra windows from one start while it still
/// has queued places with an identical `Launch`.
const SETTLE: Duration = Duration::from_millis(500);

/// How often to check whether a restored terminal command exited before mapping
/// a window (`RestoreWaitingGuard`).
const POLL: Duration = Duration::from_millis(50);

/// How long to keep the placeholder rule alive after all real windows have
/// settled, so a `qs -p` process that lost the race to fast terminals still
/// lands on `HIDDEN` and gets closed immediately instead of popping up late.
const PLACEHOLDER_DRAIN: Duration = Duration::from_millis(500);

/// Where restored windows wait out of sight until their tab is shown whole:
/// here for terminals, or `<HIDDEN>-<n>` for each class lane.
const HIDDEN: &str = "special:omarchy-spaces";

/// Prefix of Hyprland runtime window rules owned by whoever holds the restore
/// lock.
const RESTORE_RULE_PREFIX: &str = "omarchy-spaces-restore-";

/// Whether a workspace is one where restored windows wait out of sight.
fn is_hidden(workspace: &str) -> bool {
    workspace
        .strip_prefix(HIDDEN)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('-'))
}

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

// ---------------------------------------------------------------------------
// 1. Capture: what to save
// ---------------------------------------------------------------------------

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

fn capture_browser(window: &SpaceWindow, browsers: &Browsers, entries: &desktop::Entries) -> Capture {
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

// ---------------------------------------------------------------------------
// 2. Planning: how to reopen each saved window
// ---------------------------------------------------------------------------

/// What a restored terminal runs inside `space shell`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TerminalRun {
    /// A plain interactive shell.
    Plain,
    /// Resume an agent conversation via `SPACES_RESUME`.
    ResumeAgent { agent: String, id: String },
    /// Replay a `restore` command via `SPACES_RUN`.
    Command { argv: Vec<String>, in_shell: bool },
}

/// How to launch one saved window. Commands are `argv` here; they become shell
/// text in one place (`launch_command`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Launch {
    /// A terminal running `space shell` in `dir`. Carries its token.
    Terminal { dir: PathBuf, run: TerminalRun },
    /// `uwsm-app -- <argv...>`, in `cwd`.
    App {
        argv: Vec<String>,
        cwd: Option<PathBuf>,
        class: ClassPattern,
    },
    /// `uwsm-app -- <id>.desktop`.
    DesktopEntry { id: String, class: ClassPattern },
}

impl Launch {
    /// The class pattern for apps that run in a class lane, or `None` for
    /// terminals (which start all at once).
    fn class(&self) -> Option<&ClassPattern> {
        match self {
            Launch::Terminal { .. } => None,
            Launch::App { class, .. } | Launch::DesktopEntry { class, .. } => Some(class),
        }
    }
}

/// Why a saved window won't be launched at restore time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Skip {
    TurnedOff,
    OpensItself(String),
    NoDesktopEntry(String),
    CwdGone(PathBuf),
    AsRoot,
}

impl fmt::Display for Skip {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Skip::TurnedOff => write!(f, "turned off"),
            Skip::OpensItself(name) => write!(f, "{name} opens its last windows itself"),
            Skip::NoDesktopEntry(name) => write!(f, "no desktop entry for {name}"),
            Skip::CwdGone(dir) => write!(f, "working directory {} is gone", paths::tilde(dir)),
            Skip::AsRoot => write!(f, "won't replay reported command as root"),
        }
    }
}

pub(crate) type OpensItself<'a> = Box<dyn Fn(&Browser) -> bool + 'a>;

/// External facts planning inspects, passed in so `plan` is testable without
/// fake files.
pub(crate) struct PlanEnv<'a> {
    pub config: &'a Config,
    pub entries: &'a desktop::Entries,
    pub browsers: &'a [&'static dyn BrowserAdapter],
    pub home: PathBuf,
    pub dir_exists: Box<dyn Fn(&Path) -> bool + 'a>,
    pub as_root: bool,
    pub has_uwsm_app: bool,
    pub opens_itself: Option<OpensItself<'a>>,
}

impl<'a> PlanEnv<'a> {
    fn live(config: &'a Config, entries: &'a desktop::Entries) -> Self {
        Self {
            config,
            entries,
            browsers: crate::browser::ADAPTERS,
            home: paths::home(),
            dir_exists: Box::new(Path::is_dir),
            as_root: unsafe { libc::geteuid() == 0 },
            has_uwsm_app: launch::on_path("uwsm-app"),
            opens_itself: None,
        }
    }

    fn browser_adapter(&self, name: &str) -> Option<&'static dyn BrowserAdapter> {
        self.browsers
            .iter()
            .copied()
            .find(|adapter| adapter.owns_browser(name))
    }

    fn browser_opens_itself(&self, adapter: &dyn BrowserAdapter, browser: &Browser) -> bool {
        match &self.opens_itself {
            Some(check) => check(browser),
            None => adapter.opens_itself(browser),
        }
    }
}

/// Plans how to reopen a saved window, or why it is skipped.
pub(crate) fn plan(window: &session::Window, env: &PlanEnv<'_>) -> Result<Launch, Skip> {
    match &window.kind {
        session::WindowKind::Terminal(terminal) => Ok(plan_terminal(terminal, env)),
        session::WindowKind::Browser(browser) => plan_browser(browser, env),
        session::WindowKind::App(app) => plan_app(app, env),
    }
}

fn plan_terminal(terminal: &session::Terminal, env: &PlanEnv<'_>) -> Launch {
    // Root never resumes commands, and one whose `cwd` is gone comes back
    // without it.
    let restore = terminal
        .restore
        .as_ref()
        .filter(|_| !env.as_root)
        .filter(|restore| restore.cwd.as_deref().is_none_or(|d| (env.dir_exists)(d)))
        .filter(|restore| shell::encode_run(&restore.argv).is_ok());
    let dir = match restore.and_then(|restore| restore.cwd.clone()) {
        Some(cwd) => cwd,
        None => terminal::launch_dir_with(
            terminal.folder.as_ref().map(Folder::path),
            restore.is_some_and(|restore| !restore.in_shell),
            |p| (env.dir_exists)(p),
            &env.home,
        ),
    };
    let run = if let Some(restore) = restore {
        TerminalRun::Command {
            argv: restore.argv.clone(),
            in_shell: restore.in_shell,
        }
    } else if !env.as_root
        && let Some(c) = terminal
            .conversation
            .as_ref()
            .filter(|c| env.config.restore.agents && dir == c.folder)
            .filter(|c| c.command().is_some())
    {
        TerminalRun::ResumeAgent {
            agent: c.agent.clone(),
            id: c.id.clone(),
        }
    } else {
        TerminalRun::Plain
    };
    Launch::Terminal { dir, run }
}

fn plan_browser(browser: &Browser, env: &PlanEnv<'_>) -> Result<Launch, Skip> {
    if !env.config.restore.browsers {
        return Err(Skip::TurnedOff);
    }
    let Some(adapter) = env.browser_adapter(&browser.name) else {
        return Err(Skip::NoDesktopEntry(browser.name.clone()));
    };
    if env.browser_opens_itself(adapter, browser) {
        return Err(Skip::OpensItself(browser.name.clone()));
    }
    let Some(argv) = adapter.browser_command(browser, env.entries) else {
        return Err(Skip::NoDesktopEntry(browser.name.clone()));
    };
    Ok(Launch::App {
        argv,
        cwd: None,
        class: adapter.class_pattern(browser),
    })
}

fn plan_app(app: &session::App, env: &PlanEnv<'_>) -> Result<Launch, Skip> {
    // Order of precedence: reported `restore` first (not affected by
    // `restore.apps = false`), else desktop entry.
    if let Some(restore) = app
        .restore
        .as_ref()
        .filter(|r| r.argv.first().is_some_and(|p| !p.is_empty()))
    {
        if env.as_root {
            return Err(Skip::AsRoot);
        }
        if let Some(cwd) = &restore.cwd
            && !(env.dir_exists)(cwd)
        {
            return Err(Skip::CwdGone(cwd.clone()));
        }
        return Ok(Launch::App {
            argv: restore.argv.clone(),
            cwd: restore.cwd.clone(),
            class: ClassPattern::exact(&app.class),
        });
    }
    if !env.config.restore.apps || !env.has_uwsm_app {
        return Err(Skip::TurnedOff);
    }
    let Some(id) = app.entry.as_deref().filter(|id| !id.is_empty()) else {
        return Err(Skip::NoDesktopEntry(app.class.clone()));
    };
    if !env.entries.is_valid(id) {
        return Err(Skip::NoDesktopEntry(id.to_string()));
    }
    Ok(Launch::DesktopEntry {
        id: id.to_string(),
        class: ClassPattern::exact(&app.class),
    })
}

/// The name logged for a window in skip/timeout messages (never its command).
fn window_label(window: &session::Window) -> &str {
    match &window.kind {
        session::WindowKind::Terminal(_) => "terminal",
        session::WindowKind::Browser(b) => {
            if b.app && !b.class.is_empty() {
                &b.class
            } else {
                &b.name
            }
        }
        session::WindowKind::App(a) => a
            .entry
            .as_deref()
            .filter(|s| !s.is_empty())
            .or((!a.class.is_empty()).then_some(a.class.as_str()))
            .unwrap_or("app"),
    }
}

/// Turns a planned `Launch` into the shell command string Hyprland's
/// `exec_cmd` runs. This is the single place `argv` becomes shell text.
fn launch_command(launch: &Launch, space_id: &str, token: &str, has_uwsm_app: bool) -> String {
    match launch {
        Launch::Terminal { dir, run } => {
            let mut env = vec![(shell::RESTORE, token), (crate::context::SPACE_ID_ENV, space_id)];
            match run {
                TerminalRun::Plain => terminal::command_in(&launch::terminal(), dir, &env),
                TerminalRun::ResumeAgent { agent, id } => {
                    let resume = format!("{agent} {id}");
                    env.push((shell::RESUME, &resume));
                    terminal::command_in(&launch::terminal(), dir, &env)
                }
                TerminalRun::Command { argv, in_shell } => {
                    let encoded = shell::encode_run(argv).expect("validated during planning");
                    env.push((shell::RUN, &encoded));
                    let cmd = if *in_shell {
                        launch::resume_in_shell_terminal()
                    } else {
                        launch::exec_terminal()
                    };
                    terminal::command_in(&cmd, dir, &env)
                }
            }
        }
        Launch::App { argv, cwd, .. } => {
            let launcher = if has_uwsm_app {
                "exec setsid uwsm-app --"
            } else {
                "exec"
            };
            let quoted: Vec<String> = argv.iter().map(|a| terminal::shell_quote(a)).collect();
            let export = format!("export {}={}", shell::RESTORE, terminal::shell_quote(token));
            let run = format!("{launcher} {}", quoted.join(" "));
            match cwd {
                Some(cwd) => format!(
                    "cd -- {} && {export} && {run}",
                    terminal::shell_quote(&cwd.to_string_lossy())
                ),
                None => format!("{export} && {run}"),
            }
        }
        Launch::DesktopEntry { id, .. } => {
            let entry = format!("{id}.desktop");
            let export = format!("export {}={}", shell::RESTORE, terminal::shell_quote(token));
            format!(
                "{export} && exec setsid uwsm-app -- {}",
                terminal::shell_quote(&entry)
            )
        }
    }
}

// ---------------------------------------------------------------------------
// 3. Execution: the matching engine
// ---------------------------------------------------------------------------

/// Coordinates of one saved window slot: `(space_index, window_index)`.
type PlaceId = (usize, usize);

/// A newly opened window as seen by the matching function.
#[derive(Debug, Clone)]
struct OpenedWindow {
    address: String,
    workspace: String,
    token: Option<String>,
}

/// Result of matching a newly opened window against planned places.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Matched {
    Place(PlaceId),
    Unmatched,
}

/// Decides which planned place a newly opened window belongs to:
/// 1. Token first: if `window.token` matches an unclaimed place, claim it.
/// 2. Class lane fallback: otherwise, find the class lane owning
///    `window.workspace` with an in-flight start. Take the in-flight place if
///    still empty, else the first queued place whose `Launch` equals it.
/// 3. Otherwise `Matched::Unmatched` (handled by the safety net).
fn match_window(
    window: &OpenedWindow,
    spaces: &[Restoring],
    class_lanes: &mut [ClassLane],
    now: Instant,
) -> Matched {
    if let Some(token) = window.token.as_deref()
        && let Some((s, n)) = spaces
            .iter()
            .enumerate()
            .find_map(|(s, space)| Some((s, space.unclaimed_by_token(token)?)))
    {
        for lane in class_lanes.iter_mut() {
            if let Some(in_flight) = &mut lane.in_flight
                && in_flight.place == (s, n)
            {
                in_flight.filled = true;
                in_flight.last_window_at = Some(now);
            }
        }
        return Matched::Place((s, n));
    }

    let Some(lane) = class_lanes
        .iter_mut()
        .find(|lane| lane.workspace == window.workspace)
    else {
        return Matched::Unmatched;
    };
    let Some(in_flight) = &mut lane.in_flight else {
        return Matched::Unmatched;
    };
    if !in_flight.filled {
        in_flight.filled = true;
        in_flight.last_window_at = Some(now);
        return Matched::Place(in_flight.place);
    }
    if let Some(pos) = lane.queued.iter().position(|&(s, n)| {
        spaces[s].slots[n].launch.as_ref() == Some(&in_flight.launch)
    }) {
        let place = lane.queued.remove(pos).unwrap();
        in_flight.last_window_at = Some(now);
        return Matched::Place(place);
    }
    Matched::Unmatched
}

struct Slot {
    launch: Option<Launch>,
    token: String,
    address: Option<String>,
    placeholder: Option<String>,
    pending: bool,
}

impl Slot {
    /// The window currently representing this slot on screen: its real window,
    /// or its placeholder until the real window arrives.
    fn shown(&self) -> Option<&str> {
        self.address.as_deref().or(self.placeholder.as_deref())
    }
}

/// A space being restored.
struct Restoring {
    saved: session::Space,
    id: String,
    /// Tab keys already revealed onto their workspaces.
    shown_tabs: HashSet<u8>,
    /// The workspace reserved by `fresh_space` (for releasing if nothing opens).
    reserved_tab: u8,
    slots: Vec<Slot>,
    /// Its place in the sidebar, unless it kept one from before the restart.
    order: u64,
    /// When the restore started: a place given since is the watcher's.
    since: u64,
}

impl Restoring {
    fn new(
        saved: session::Space,
        id: String,
        reserved_tab: u8,
        launches: Vec<Option<Launch>>,
        order: u64,
        since: u64,
    ) -> Self {
        let pid = std::process::id();
        let slots = launches
            .into_iter()
            .enumerate()
            .map(|(n, launch)| Slot {
                pending: launch.is_some(),
                launch,
                token: format!("{pid}-{id}-{n}"),
                address: None,
                placeholder: None,
            })
            .collect();
        Self {
            saved,
            id,
            shown_tabs: HashSet::new(),
            reserved_tab,
            slots,
            order,
            since,
        }
    }

    fn unclaimed_by_token(&self, token: &str) -> Option<usize> {
        self.slots
            .iter()
            .position(|slot| slot.address.is_none() && slot.token == token)
    }

    fn slot_by_token(&self, token: &str) -> Option<usize> {
        self.slots.iter().position(|slot| slot.token == token)
    }

    fn tab_ready(&self, key: u8, with_placeholders: bool) -> bool {
        !self.saved.windows.iter().zip(&self.slots).any(|(w, slot)| {
            w.tab == key && slot.pending && (!with_placeholders || slot.shown().is_none())
        })
    }

    fn tabs(&self) -> BTreeSet<u8> {
        self.saved.windows.iter().map(|w| w.tab).collect()
    }

    /// The tab you were on.
    fn back(&self) -> Option<String> {
        let first = self
            .saved
            .windows
            .iter()
            .zip(&self.slots)
            .find_map(|(w, s)| s.launch.as_ref().map(|_| w.tab))
            .or_else(|| self.saved.windows.first().map(|w| w.tab))?;
        Some(session_selector(
            &[],
            &self.id,
            self.saved.last.unwrap_or(first),
        ))
    }

    fn addresses(&self) -> Vec<Option<String>> {
        self.slots.iter().map(|slot| slot.address.clone()).collect()
    }

    fn shown_addresses(&self) -> Vec<Option<String>> {
        self.slots
            .iter()
            .map(|slot| slot.shown().map(str::to_string))
            .collect()
    }

    /// Accepts a placeholder window for slot `n`, or closes it immediately if
    /// the real window already arrived or the tab has already been revealed.
    fn placeholder_opened(
        &mut self,
        hypr: &Hypr,
        n: usize,
        address: String,
        opened: &mut HashSet<String>,
        with_placeholders: bool,
    ) {
        let key = self.saved.windows[n].tab;
        if self.shown_tabs.contains(&key) || !self.slots[n].pending {
            if let Err(e) = hypr.dispatch(&hypr::close_window(&address)) {
                eprintln!("space: warning: {e:#}");
            }
            return;
        }
        if let Err(e) = hypr.dispatch(&hypr::stop_animating(&address)) {
            eprintln!("space: warning: {e:#}");
        }
        opened.insert(address.clone());
        self.slots[n].placeholder = Some(address);
        if self.tab_ready(key, with_placeholders) {
            self.reveal_tab(hypr, key);
        }
    }

    /// Records that slot `n` finished (with `Some(address)` or without one),
    /// reveals its tab if all slots on that tab are ready, or swaps the real
    /// window in for its placeholder if the tab was already shown.
    fn finish_slot(
        &mut self,
        hypr: &Hypr,
        n: usize,
        address: Option<String>,
        opened: &mut HashSet<String>,
        with_placeholders: bool,
    ) {
        let key = self.saved.windows[n].tab;
        self.slots[n].pending = false;
        let removed = self.slots[n].placeholder.take();
        if let Some(address) = address {
            if let Err(e) = hypr.dispatch(&hypr::stop_animating(&address)) {
                eprintln!("space: warning: {e:#}");
            }
            let workspace = session_workspace(&self.id, key);
            reserve::release(&paths::reserved_dir(), &workspace);
            opened.insert(address.clone());
            self.slots[n].address = Some(address);
            if self.shown_tabs.contains(&key) {
                self.prune_closed(hypr);
                self.arrange(hypr, key, removed.as_slice());
                if let Some(placeholder) = &removed
                    && let Err(e) = hypr.dispatch(&hypr::close_window(placeholder))
                {
                    eprintln!("space: warning: {e:#}");
                }
                let _ = self.describe();
                return;
            }
            if let Some(placeholder) = &removed
                && let Err(e) = hypr.dispatch(&hypr::close_window(placeholder))
            {
                eprintln!("space: warning: {e:#}");
            }
        } else if self.shown_tabs.contains(&key) {
            if let Some(placeholder) = &removed {
                self.prune_closed(hypr);
                self.arrange(hypr, key, std::slice::from_ref(placeholder));
                if let Err(e) = hypr.dispatch(&hypr::close_window(placeholder)) {
                    eprintln!("space: warning: {e:#}");
                }
            }
            return;
        } else if let Some(placeholder) = &removed
            && let Err(e) = hypr.dispatch(&hypr::close_window(placeholder))
        {
            eprintln!("space: warning: {e:#}");
        }
        if !self.shown_tabs.contains(&key) && self.tab_ready(key, with_placeholders) {
            self.reveal_tab(hypr, key);
        }
    }

    /// Moves all arrived windows (and placeholders) on tab `key` onto the tab
    /// and arranges them in one animation-free script.
    fn reveal_tab(&mut self, hypr: &Hypr, key: u8) {
        self.shown_tabs.insert(key);
        self.prune_closed(hypr);
        let has_any = self
            .saved
            .windows
            .iter()
            .zip(&self.slots)
            .any(|(w, s)| w.tab == key && s.shown().is_some());
        if has_any {
            self.arrange(hypr, key, &[]);
            reserve::release(&paths::reserved_dir(), &session_workspace(&self.id, key));
            if let Err(e) = self.describe() {
                eprintln!("space: warning: {e:#}");
            }
        }
    }

    /// Drops any restored window (or placeholder) addresses that have already
    /// closed (such as a self-restored attach command whose remote pane was
    /// closed while away), so `arrange()` cleanly redistributes their room.
    fn prune_closed(&mut self, hypr: &Hypr) {
        if !self.slots.iter().any(|slot| slot.shown().is_some()) {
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
                .is_some_and(|addr| !live.contains(addr))
            {
                slot.address = None;
            }
            if slot
                .placeholder
                .as_deref()
                .is_some_and(|addr| !live.contains(addr))
            {
                slot.placeholder = None;
            }
        }
    }

    /// Arranges a tab's windows as they were, moving any not yet on the tab
    /// and moving any `remove`d placeholders back to `HIDDEN`.
    fn arrange(&self, hypr: &Hypr, key: u8, remove: &[String]) {
        let shown = self.shown_addresses();
        let real = self.addresses();
        if let Err(e) = arrange(hypr, &self.id, key, &self.saved, &shown, &real, remove) {
            eprintln!("space: warning: {e:#}");
        }
    }

    /// Notes opened windows for `watch`, remapping layout indices to only the
    /// windows that actually opened.
    fn note_restored(&self, hypr: &Hypr) -> Result<()> {
        let mut restored = self.saved.clone();
        let mut kept = Vec::new();
        let mut remap = HashMap::new();
        for (i, (mut window, slot)) in restored
            .windows
            .into_iter()
            .zip(&self.slots)
            .enumerate()
        {
            if let Some(address) = &slot.address {
                window.address = address.clone();
                remap.insert(i, kept.len());
                kept.push(window);
            }
        }
        if kept.is_empty() {
            return Ok(());
        }
        restored.windows = kept;
        for layout in restored.layouts.values_mut() {
            layout.tiles = layout
                .tiles
                .as_ref()
                .and_then(|t| t.filter_map(&|i| remap.get(i).copied()));
            layout.focused = layout.focused.and_then(|i| remap.get(&i).copied());
        }
        session::add_restored(&paths::state_dir(), &hypr.instance, restored)
    }

    /// Gives it back its name, its icon and its tabs' names. Keeps #45's
    /// `since` and `order` handling so the watcher's ordering isn't clobbered.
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

/// Started terminal waiting on `HIDDEN`.
struct StartedTerminal {
    place: PlaceId,
    deadline: Instant,
    guard: RestoreWaitingGuard,
}

/// All planned terminals, started all at once on `HIDDEN`.
#[derive(Default)]
struct TerminalLane {
    started: Vec<StartedTerminal>,
}

impl TerminalLane {
    fn start_all(
        &mut self,
        hypr: &Hypr,
        spaces: &mut [Restoring],
        opened: &mut HashSet<String>,
        has_uwsm_app: bool,
        with_placeholders: bool,
    ) {
        let on = format!("{HIDDEN} silent");
        let now = Instant::now();
        for (s, space) in spaces.iter_mut().enumerate() {
            for n in 0..space.slots.len() {
                let Some(launch @ Launch::Terminal { .. }) = &space.slots[n].launch else {
                    continue;
                };
                let token = &space.slots[n].token;
                let guard = RestoreWaitingGuard::create(token);
                let cmd = launch_command(launch, &space.id, token, has_uwsm_app);
                if let Err(e) = hypr.dispatch(&hypr::exec_on(&cmd, &on)) {
                    eprintln!("space: warning: {e:#}");
                    space.finish_slot(hypr, n, None, opened, with_placeholders);
                    continue;
                }
                self.started.push(StartedTerminal {
                    place: (s, n),
                    deadline: now + OPEN_TIMEOUT,
                    guard,
                });
            }
        }
    }

    fn take(&mut self, place: PlaceId) {
        self.started.retain(|t| t.place != place);
    }

    fn check(
        &mut self,
        hypr: &Hypr,
        spaces: &mut [Restoring],
        opened: &mut HashSet<String>,
        with_placeholders: bool,
        now: Instant,
    ) {
        let mut i = 0;
        while i < self.started.len() {
            if self.started[i].guard.exited_early() {
                let (s, n) = self.started.remove(i).place;
                spaces[s].finish_slot(hypr, n, None, opened, with_placeholders);
            } else if now >= self.started[i].deadline {
                let (s, n) = self.started.remove(i).place;
                let workspace = session_workspace(&spaces[s].id, spaces[s].saved.windows[n].tab);
                eprintln!("space: warning: no terminal yet on {workspace}");
                spaces[s].finish_slot(hypr, n, None, opened, with_placeholders);
            } else {
                i += 1;
            }
        }
    }

    fn due(&self) -> Option<Instant> {
        self.started.iter().map(|t| t.deadline).min()
    }
}

struct InFlight {
    place: PlaceId,
    launch: Launch,
    started_at: Instant,
    last_window_at: Option<Instant>,
    filled: bool,
}

/// One class pattern's lane: its own hidden workspace, its own Hyprland rule,
/// and at most one launch in flight at a time.
struct ClassLane {
    pattern: ClassPattern,
    workspace: String,
    rule_name: String,
    rule_on: bool,
    in_flight: Option<InFlight>,
    queued: VecDeque<PlaceId>,
}

impl ClassLane {
    fn has_identical_queued(&self, launch: &Launch, spaces: &[Restoring]) -> bool {
        self.queued
            .iter()
            .any(|&(s, n)| spaces[s].slots[n].launch.as_ref() == Some(launch))
    }

    fn enable_rule(&mut self, hypr: &Hypr) {
        let rule = hypr::open_class_on(
            &self.rule_name,
            self.pattern.as_regex(),
            &format!("{} silent", self.workspace),
            true,
        );
        if let Err(e) = hypr.eval(&rule) {
            eprintln!("space: warning: {e:#}");
        } else {
            self.rule_on = true;
        }
    }

    fn disable_rule(&mut self, hypr: &Hypr) {
        if !self.rule_on {
            return;
        }
        self.rule_on = false;
        let rule = hypr::open_class_on(
            &self.rule_name,
            self.pattern.as_regex(),
            &format!("{} silent", self.workspace),
            false,
        );
        if let Err(e) = hypr.eval(&rule) {
            eprintln!("space: warning: {e:#}");
        }
    }

    fn start_next(
        &mut self,
        hypr: &Hypr,
        spaces: &mut [Restoring],
        opened: &mut HashSet<String>,
        has_uwsm_app: bool,
        with_placeholders: bool,
        now: Instant,
    ) {
        while self.in_flight.is_none() {
            let Some((s, n)) = self.queued.pop_front() else {
                self.disable_rule(hypr);
                return;
            };
            let Some(launch) = spaces[s].slots[n].launch.clone() else {
                continue;
            };
            let cmd = launch_command(&launch, &spaces[s].id, &spaces[s].slots[n].token, has_uwsm_app);
            if let Err(e) = hypr.dispatch(&hypr::exec(&cmd)) {
                eprintln!("space: warning: {e:#}");
                spaces[s].finish_slot(hypr, n, None, opened, with_placeholders);
                continue;
            }
            self.in_flight = Some(InFlight {
                place: (s, n),
                launch,
                started_at: now,
                last_window_at: None,
                filled: false,
            });
        }
    }

    fn check(
        &mut self,
        hypr: &Hypr,
        spaces: &mut [Restoring],
        opened: &mut HashSet<String>,
        has_uwsm_app: bool,
        with_placeholders: bool,
        now: Instant,
    ) {
        if let Some(in_flight) = &self.in_flight {
            if in_flight.filled {
                let identical_waiting = self.has_identical_queued(&in_flight.launch, spaces);
                let settled = !identical_waiting
                    || in_flight
                        .last_window_at
                        .is_none_or(|at| now >= at + SETTLE);
                if settled {
                    self.in_flight = None;
                }
            } else if now >= in_flight.started_at + OPEN_TIMEOUT {
                // An app that opens no window in time isn't started again for
                // this class's remaining places.
                let (s, n) = in_flight.place;
                let label = window_label(&spaces[s].saved.windows[n]).to_string();
                eprintln!("space: warning: {label} didn't open a window in time");
                self.in_flight = None;
                spaces[s].finish_slot(hypr, n, None, opened, with_placeholders);
                for (qs, qn) in std::mem::take(&mut self.queued) {
                    spaces[qs].finish_slot(hypr, qn, None, opened, with_placeholders);
                }
                self.disable_rule(hypr);
                return;
            }
        }
        if self.in_flight.is_none() {
            self.start_next(hypr, spaces, opened, has_uwsm_app, with_placeholders, now);
        }
    }

    fn due(&self, spaces: &[Restoring]) -> Option<Instant> {
        let in_flight = self.in_flight.as_ref()?;
        if in_flight.filled {
            if self.has_identical_queued(&in_flight.launch, spaces) {
                Some(in_flight.last_window_at.unwrap_or(in_flight.started_at) + SETTLE)
            } else {
                Some(in_flight.last_window_at.unwrap_or(in_flight.started_at))
            }
        } else {
            Some(in_flight.started_at + OPEN_TIMEOUT)
        }
    }
}

/// Ensures every class lane's Hyprland rule is disabled on drop (including on
/// early error returns).
struct LaneRules<'a> {
    hypr: &'a Hypr,
    lanes: Vec<ClassLane>,
}

impl Drop for LaneRules<'_> {
    fn drop(&mut self) {
        for lane in &mut self.lanes {
            lane.disable_rule(self.hypr);
        }
    }
}

fn build_class_lanes(spaces: &[Restoring]) -> Vec<ClassLane> {
    let mut lanes: Vec<ClassLane> = Vec::new();
    for (s, space) in spaces.iter().enumerate() {
        for (n, slot) in space.slots.iter().enumerate() {
            let Some(pattern) = slot.launch.as_ref().and_then(Launch::class) else {
                continue;
            };
            match lanes.iter_mut().find(|lane| &lane.pattern == pattern) {
                Some(lane) => lane.queued.push_back((s, n)),
                None => {
                    let idx = lanes.len() + 1;
                    let mut queued = VecDeque::new();
                    queued.push_back((s, n));
                    lanes.push(ClassLane {
                        pattern: pattern.clone(),
                        workspace: format!("{HIDDEN}-{idx}"),
                        rule_name: format!("{RESTORE_RULE_PREFIX}{idx}"),
                        rule_on: false,
                        in_flight: None,
                        queued,
                    });
                }
            }
        }
    }
    lanes
}

/// `space restore`: the spaces that were up before Hyprland last restarted,
/// with their ids, in new windows arranged as they were, or those of an earlier
/// session kept in `file`. Every space is struck off `session-previous.json`
/// before the first start so nothing can open twice. It takes you back to the
/// space you were in, unless you have started on something else.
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

    let entries = desktop::Entries::load();
    let plan_env = PlanEnv::live(&config, &entries);
    let has_uwsm_app = plan_env.has_uwsm_app;

    // Plan every window before reserving any space ID, dropping spaces with
    // nothing to launch so they don't take IDs or count as restored.
    let now = state::now();
    let mut spaces: Vec<Restoring> = Vec::new();
    for saved in &session.spaces {
        let mut launches: Vec<Option<Launch>> = Vec::with_capacity(saved.windows.len());
        for window in &saved.windows {
            match plan(window, &plan_env) {
                Ok(launch) => launches.push(Some(launch)),
                Err(skip) => {
                    eprintln!("space: skipped {}: {skip}", window_label(window));
                    launches.push(None);
                }
            }
        }
        let Some(first_tab) = saved
            .windows
            .iter()
            .zip(&launches)
            .find_map(|(w, l)| l.as_ref().map(|_| w.tab))
        else {
            continue;
        };
        let id = if saved.home {
            HOME.to_string()
        } else {
            fresh_space(&hypr, first_tab, saved.id.as_deref())?
        };
        let order = now + spaces.len() as u64;
        spaces.push(Restoring::new(
            saved.clone(),
            id,
            first_tab,
            launches,
            order,
            now,
        ));
    }

    // Strike every space off `session-previous.json` before the first start so
    // an interrupted restore never opens anything twice.
    session.spaces.clear();
    session::set_previous(&state_dir, &session)?;

    let start = hypr.active_workspace()?;
    let events = hypr.events()?;
    let mut opened: HashSet<String> = HashSet::new();
    let mut landed = false;

    // Open translucent icon placeholders for all planned slots from one `qs -p`
    // process so tabs can reveal immediately while slow apps are still starting.
    let has_terminals = spaces
        .iter()
        .any(|s| s.slots.iter().any(|slot| matches!(slot.launch, Some(Launch::Terminal { .. }))));
    let terminal_entry = has_terminals.then(launch::terminal_entry).flatten();
    let placeholder_specs: Vec<placeholder::Spec> = spaces
        .iter()
        .flat_map(|space| {
            space
                .saved
                .windows
                .iter()
                .zip(&space.slots)
                .filter_map(|(window, slot)| {
                    slot.launch.as_ref()?;
                    Some(placeholder::spec(
                        &slot.token,
                        window,
                        terminal_entry.as_deref(),
                        &entries,
                    ))
                })
        })
        .collect();
    let mut placeholder_rule = None;
    let mut waiting_placeholders = false;
    let mut placeholders_remaining = 0usize;
    if !placeholder_specs.is_empty() && launch::on_path("qs") {
        let rule = placeholder::Rule::enable(&hypr, HIDDEN);
        match placeholder::open(&hypr, HIDDEN, &placeholder_specs) {
            Ok(()) => {
                placeholder_rule = Some(rule);
                waiting_placeholders = true;
                placeholders_remaining = placeholder_specs.len();
            }
            Err(e) => {
                eprintln!("space: warning: {e:#}");
                drop(rule);
            }
        }
    }
    let placeholder_deadline = Instant::now() + placeholder::TIMEOUT;
    let mut drain_deadline: Option<Instant> = None;

    let mut class_lanes = LaneRules {
        hypr: &hypr,
        lanes: build_class_lanes(&spaces),
    };
    for lane in &mut class_lanes.lanes {
        lane.enable_rule(&hypr);
    }

    let mut terminals = TerminalLane::default();
    terminals.start_all(
        &hypr,
        &mut spaces,
        &mut opened,
        has_uwsm_app,
        waiting_placeholders,
    );
    let start_instant = Instant::now();
    for lane in &mut class_lanes.lanes {
        lane.start_next(
            &hypr,
            &mut spaces,
            &mut opened,
            has_uwsm_app,
            waiting_placeholders,
            start_instant,
        );
    }

    loop {
        let now = Instant::now();
        if waiting_placeholders && now >= placeholder_deadline {
            waiting_placeholders = false;
            if let Some(rule) = &mut placeholder_rule {
                rule.disable();
            }
            for space in &mut spaces {
                for key in space.tabs() {
                    if !space.shown_tabs.contains(&key)
                        && space
                            .saved
                            .windows
                            .iter()
                            .zip(&space.slots)
                            .any(|(w, s)| w.tab == key && s.shown().is_some())
                    {
                        space.reveal_tab(&hypr, key);
                    }
                }
            }
        }
        terminals.check(&hypr, &mut spaces, &mut opened, waiting_placeholders, now);
        for lane in &mut class_lanes.lanes {
            lane.check(
                &hypr,
                &mut spaces,
                &mut opened,
                has_uwsm_app,
                waiting_placeholders,
                now,
            );
        }
        if !landed
            && let Some(active) = spaces.iter().find(|s| s.saved.active)
        {
            landed = go_back(&hypr, &start, &opened, active.back().as_deref(), false)?;
        }

        let work_due = terminals
            .due()
            .into_iter()
            .chain(class_lanes.lanes.iter().filter_map(|l| l.due(&spaces)))
            .min();
        let placeholder_due = if !waiting_placeholders || placeholders_remaining == 0 {
            None
        } else if work_due.is_some() {
            Some(placeholder_deadline)
        } else {
            let drain = *drain_deadline
                .get_or_insert_with(|| (now + PLACEHOLDER_DRAIN).min(placeholder_deadline));
            if now >= drain {
                waiting_placeholders = false;
                if let Some(rule) = &mut placeholder_rule {
                    rule.disable();
                }
                None
            } else {
                Some(drain)
            }
        };
        let Some(until) = work_due.into_iter().chain(placeholder_due).min() else {
            break;
        };
        let mut left = until.saturating_duration_since(now);
        if !terminals.started.is_empty() {
            left = left.min(POLL);
        }
        let event = match events.recv_timeout(left) {
            Ok(event) => event,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                std::thread::sleep(left);
                continue;
            }
        };
        let Some((address, workspace, class, title)) = window_opened(&event) else {
            continue;
        };
        if placeholder::is_placeholder(&class, &title) {
            if let Some(token) = placeholder::token_of_title(&title)
                && let Some((s, n)) = spaces
                    .iter()
                    .enumerate()
                    .find_map(|(s, space)| Some((s, space.slot_by_token(token)?)))
            {
                placeholders_remaining = placeholders_remaining.saturating_sub(1);
                if placeholders_remaining == 0
                    && let Some(rule) = &mut placeholder_rule
                {
                    rule.disable();
                }
                if workspace == HIDDEN && waiting_placeholders {
                    spaces[s].placeholder_opened(
                        &hypr,
                        n,
                        address,
                        &mut opened,
                        waiting_placeholders,
                    );
                } else if let Err(e) = hypr.dispatch(&hypr::close_window(&address)) {
                    eprintln!("space: warning: {e:#}");
                }
            }
            continue;
        }
        let opened_win = OpenedWindow {
            token: token_of(&hypr, &address),
            address,
            workspace,
        };
        if let Matched::Place((s, n)) =
            match_window(&opened_win, &spaces, &mut class_lanes.lanes, Instant::now())
        {
            terminals.take((s, n));
            spaces[s].finish_slot(
                &hypr,
                n,
                Some(opened_win.address),
                &mut opened,
                waiting_placeholders,
            );
        }
    }

    // Drop placeholder and class rules before final stray cleanup.
    drop(placeholder_rule);
    drop(class_lanes);

    for space in &mut spaces {
        space.prune_closed(&hypr);
        for key in space.tabs() {
            if !space.shown_tabs.contains(&key) {
                space.reveal_tab(&hypr, key);
            }
        }
        if space.slots.iter().any(|slot| slot.address.is_some()) {
            space.note_restored(&hypr)?;
            space.describe()?;
        } else if !space.saved.home {
            let workspace = session_workspace(&space.id, space.reserved_tab);
            reserve::release(&paths::reserved_dir(), &workspace);
        }
        if space.saved.active && !landed {
            landed = go_back(&hypr, &start, &opened, space.back().as_deref(), true)?;
        }
    }

    bring_out_late(&hypr, &mut spaces, &mut opened);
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

/// Ephemeral marker created while waiting for a restored terminal window.
/// `space shell --exec` removes it if the command exits before mapping a
/// window, letting `space restore` stop waiting for it immediately.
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

// ---------------------------------------------------------------------------
// 4. Stray safety net
// ---------------------------------------------------------------------------

/// Whether an event says a window opened on a hidden restore workspace.
pub(crate) fn opens_out_of_sight(event: &str) -> bool {
    window_opened(event).is_some_and(|(_, on, ..)| is_hidden(&on))
}

/// Brings windows left on `special:omarchy-spaces*` to where you are and turns
/// off any leftover `omarchy-spaces-restore-*` window rules, once nobody holds
/// the restore lock. Returns `false` if a restore is currently running.
pub(crate) fn bring_out_strays(hypr: &Hypr) -> bool {
    match session::lock_restore(&paths::state_dir()) {
        Ok(None) => false,
        Ok(Some(_restoring)) => {
            if let Err(e) = hypr.eval(&hypr::disable_rules_with_prefix(RESTORE_RULE_PREFIX)) {
                eprintln!("space: warning: {e:#}");
            }
            bring_out_late(hypr, &mut [], &mut HashSet::new());
            true
        }
        Err(e) => {
            eprintln!("space: warning: {e:#}");
            true
        }
    }
}

/// Moves windows still sitting on hidden workspaces: placeholders are closed,
/// windows whose token matches an unclaimed place move onto their tab with a
/// full arrange, and any other window moves to the active workspace.
fn bring_out_late(hypr: &Hypr, spaces: &mut [Restoring], opened: &mut HashSet<String>) {
    let (Ok(clients), Ok(here)) = (hypr.clients(), hypr.active_workspace()) else {
        return;
    };
    let here = hypr::selector_for(&hypr.workspaces().unwrap_or_default(), &here.name);
    for client in clients.iter().filter(|c| is_hidden(&c.workspace.name)) {
        if placeholder::is_placeholder(&client.class, &client.title) {
            if let Err(e) = hypr.dispatch(&hypr::close_window(&client.address)) {
                eprintln!("space: warning: {e:#}");
            }
            continue;
        }
        let found = u32::try_from(client.pid)
            .ok()
            .and_then(|pid| terminal::given(pid, shell::RESTORE))
            .and_then(|token| {
                spaces
                    .iter()
                    .enumerate()
                    .find_map(|(s, space)| Some((s, space.unclaimed_by_token(&token)?)))
            });
        match found {
            Some((s, n)) => {
                spaces[s].finish_slot(hypr, n, Some(client.address.clone()), opened, false)
            }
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

/// Arranges a restored tab's windows as they were, moving any `remove`d
/// placeholders back to `HIDDEN` and any window not yet on the tab onto it in
/// the same animation-free script. Only real windows (`real`) are scheduled to
/// re-enable animations.
fn arrange(
    hypr: &Hypr,
    id: &str,
    key: u8,
    saved: &session::Space,
    shown: &[Option<String>],
    real: &[Option<String>],
    remove: &[String],
) -> Result<()> {
    let default = session::Layout::default();
    let was = saved.layouts.get(&key).unwrap_or(&default);
    let name = session_workspace(id, key);
    let target = live_selector(hypr, id, key);
    let clients = hypr.clients().unwrap_or_default();
    let mut moves: Vec<(String, String)> = remove
        .iter()
        .map(|addr| (addr.clone(), HIDDEN.to_string()))
        .collect();
    let mut animate = Vec::new();
    for (n, saved_win) in saved.windows.iter().enumerate() {
        if saved_win.tab != key {
            continue;
        }
        let Some(address) = shown.get(n).and_then(|a| a.as_deref()) else {
            continue;
        };
        let already_there = clients
            .iter()
            .any(|c| c.address == address && c.workspace.name == name);
        if !already_there {
            moves.push((address.to_string(), target.clone()));
            if real.get(n).and_then(|a| a.as_deref()) == Some(address) {
                animate.push(address.to_string());
            }
        }
    }

    let monitors = hypr.monitors().unwrap_or_default();
    let workspace = hypr.workspaces()?.into_iter().find(|ws| ws.name == name);
    if workspace.is_none() && moves.is_empty() {
        return Ok(());
    }
    let (layout, on) = match workspace {
        Some(workspace) => (Some(workspace.layout), Some(workspace.monitor)),
        None => (hypr.option_word("general:layout"), None),
    };
    // On the monitor whose tab it is, whichever its connector is now. `home`'s
    // are where Omarchy has them.
    let blocks = Blocks::load();
    let target_monitor = blocks
        .monitor(key)
        .or(was.monitor.as_deref())
        .filter(|_| !saved.home)
        .filter(|monitor| on.as_deref() != Some(*monitor))
        .filter(|monitor| monitors.iter().any(|m| m.name == *monitor));

    let window = |n: &usize| shown.get(*n).cloned().flatten();
    let mut tab = layout::Tab {
        tiles: was
            .tiles
            .as_ref()
            .filter(|_| layout.as_deref() == Some("dwindle"))
            .and_then(|tiles| tiles.filter_map(&window)),
        focused: was.focused.as_ref().and_then(window),
        moves,
        monitor: target_monitor.map(|m| (target.clone(), m.to_string())),
        animate,
        ..Default::default()
    };
    let monitor_name = target_monitor.or(on.as_deref());
    let monitor = monitor_name
        .and_then(|name| monitors.iter().find(|m| m.name == name))
        .or_else(|| monitors.iter().find(|m| m.focused));
    for (n, saved_win) in saved.windows.iter().enumerate() {
        let Some(address) = window(&n).filter(|_| saved_win.tab == key) else {
            continue;
        };
        if let Some(rect) = saved_win.floating {
            tab.floating
                .insert(address.clone(), on_monitor(rect, monitor));
        }
        match saved_win.fullscreen {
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
    use crate::commands::wait_for_window_or_abort;
    use space_session::{Restore, WindowReport};

    fn test_entries() -> desktop::Entries {
        desktop::Entries::from_entries([
            desktop::Entry {
                id: "chromium".into(),
                exec: Some("/usr/bin/chromium %U".into()),
                ..Default::default()
            },
            desktop::Entry {
                id: "files".into(),
                startup_wm_class: Some("Files".into()),
                exec: Some("/usr/bin/files %U".into()),
                ..Default::default()
            },
            desktop::Entry {
                id: "org.pwmt.zathura".into(),
                exec: Some("/usr/bin/zathura %f".into()),
                ..Default::default()
            },
            desktop::Entry {
                id: "hidden-app".into(),
                hidden: true,
                exec: Some("/usr/bin/hidden".into()),
                ..Default::default()
            },
        ])
    }

    fn test_plan_env<'a>(
        config: &'a Config,
        entries: &'a desktop::Entries,
        existing_dirs: &'a [&'a str],
    ) -> PlanEnv<'a> {
        PlanEnv {
            config,
            entries,
            browsers: crate::browser::ADAPTERS,
            home: PathBuf::from("/home/u"),
            dir_exists: Box::new(move |p| {
                p.to_str().is_some_and(|s| existing_dirs.contains(&s))
            }),
            as_root: false,
            has_uwsm_app: true,
            opens_itself: Some(Box::new(|_| false)),
        }
    }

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

    #[test]
    fn plans_all_window_kinds_and_skip_reasons() {
        let entries = test_entries();
        let config = Config::default();
        let dirs = ["/home/u", "/work"];

        // Desktop-entry app.
        let app_win = session::Window {
            tab: 1,
            kind: session::WindowKind::App(session::App {
                class: "Files".into(),
                entry: Some("files".into()),
                restore: None,
            }),
            address: String::new(),
            floating: None,
            fullscreen: 0,
        };
        let env = test_plan_env(&config, &entries, &dirs);
        assert_eq!(
            plan(&app_win, &env),
            Ok(Launch::DesktopEntry {
                id: "files".into(),
                class: ClassPattern::exact("Files"),
            })
        );

        // Hidden desktop entry skips.
        let hidden_win = session::Window {
            kind: session::WindowKind::App(session::App {
                class: "Hidden".into(),
                entry: Some("hidden-app".into()),
                restore: None,
            }),
            ..app_win.clone()
        };
        assert_eq!(
            plan(&hidden_win, &env),
            Err(Skip::NoDesktopEntry("hidden-app".into()))
        );

        // `restore.apps = false` skips desktop-entry apps, NOT reported `restore`.
        let mut no_apps = Config::default();
        no_apps.restore.apps = false;
        let env_no_apps = test_plan_env(&no_apps, &entries, &dirs);
        assert_eq!(plan(&app_win, &env_no_apps), Err(Skip::TurnedOff));

        let reported_win = session::Window {
            kind: session::WindowKind::App(session::App {
                class: "org.pwmt.zathura".into(),
                entry: Some("org.pwmt.zathura".into()),
                restore: Some(Restore {
                    argv: vec!["/usr/local/bin/zathura-resume".into(), "/work/a.pdf".into()],
                    in_shell: false,
                    cwd: Some(PathBuf::from("/work")),
                }),
            }),
            ..app_win.clone()
        };
        assert_eq!(
            plan(&reported_win, &env_no_apps),
            Ok(Launch::App {
                argv: vec!["/usr/local/bin/zathura-resume".into(), "/work/a.pdf".into()],
                cwd: Some(PathBuf::from("/work")),
                class: ClassPattern::exact("org.pwmt.zathura"),
            })
        );

        // Gone cwd skips reported app.
        let gone_cwd = session::Window {
            kind: session::WindowKind::App(session::App {
                class: "org.pwmt.zathura".into(),
                entry: None,
                restore: Some(Restore {
                    argv: vec!["/usr/local/bin/zathura-resume".into()],
                    in_shell: false,
                    cwd: Some(PathBuf::from("/gone")),
                }),
            }),
            ..app_win.clone()
        };
        assert_eq!(plan(&gone_cwd, &env), Err(Skip::CwdGone("/gone".into())));

        // Root skips reported app.
        let mut env_root = test_plan_env(&config, &entries, &dirs);
        env_root.as_root = true;
        assert_eq!(plan(&reported_win, &env_root), Err(Skip::AsRoot));

        // Without `uwsm-app`, desktop-entry source is off.
        let mut env_no_uwsm = test_plan_env(&config, &entries, &dirs);
        env_no_uwsm.has_uwsm_app = false;
        assert_eq!(plan(&app_win, &env_no_uwsm), Err(Skip::TurnedOff));

        // Browser: opens_itself skips, otherwise becomes Launch::App with argv.
        let browser_win = session::Window {
            kind: session::WindowKind::Browser(Browser {
                name: "chromium".into(),
                class: "chromium".into(),
                profile: Some("Default".into()),
                app: false,
                urls: vec!["https://a/".into(), "https://b/".into()],
                tab: 1,
            }),
            ..app_win
        };
        assert_eq!(
            plan(&browser_win, &env),
            Ok(Launch::App {
                argv: vec![
                    "/usr/bin/chromium".into(),
                    "--profile-directory=Default".into(),
                    "--new-window".into(),
                    "https://b/".into(),
                    "https://a/".into(),
                ],
                cwd: None,
                class: ClassPattern::exact("chromium"),
            })
        );
        let mut env_self = test_plan_env(&config, &entries, &dirs);
        env_self.opens_itself = Some(Box::new(|_| true));
        assert_eq!(
            plan(&browser_win, &env_self),
            Err(Skip::OpensItself("chromium".into()))
        );
    }

    #[test]
    fn launch_command_renders_terminal_app_and_desktop_entry() {
        let config = Config::default();
        let entries = test_entries();
        let dirs = ["/home/u", "/work"];
        let env = test_plan_env(&config, &entries, &dirs);

        // Remote terminal restore uses exec and $HOME.
        let remote = session::Window {
            tab: 1,
            kind: session::WindowKind::Terminal(session::Terminal {
                folder: Some(Folder::here("/nonexistent-remote-host/srv/api")),
                restore: Some(Restore::new(vec![
                    "space-rex".into(),
                    "attach".into(),
                    "hal-1:pane-7".into(),
                ])),
                ..Default::default()
            }),
            address: String::new(),
            floating: None,
            fullscreen: 0,
        };
        let launch = plan(&remote, &env).unwrap();
        let cmd = launch_command(&launch, "s1", "tok-1", true);
        assert!(cmd.contains("cd -- '/home/u'"), "{cmd}");
        assert!(cmd.contains("SPACES_RESTORE='tok-1'"), "{cmd}");
        assert!(cmd.contains("SPACES_RUN="), "{cmd}");
        assert!(cmd.contains("space-rex"), "{cmd}");
        assert!(!cmd.contains("--in-shell"), "{cmd}");

        // In-shell terminal restore uses `--in-shell --resume` and its cwd.
        let in_shell = session::Window {
            kind: session::WindowKind::Terminal(session::Terminal {
                folder: Some(Folder::here("/")),
                restore: Some(Restore {
                    argv: vec!["lazygit".into()],
                    in_shell: true,
                    cwd: Some(PathBuf::from("/work")),
                }),
                ..Default::default()
            }),
            ..remote.clone()
        };
        let launch = plan(&in_shell, &env).unwrap();
        let cmd = launch_command(&launch, "s1", "tok-in", true);
        assert!(cmd.contains("cd -- '/work'"), "{cmd}");
        assert!(cmd.contains(" shell --in-shell --resume"), "{cmd}");

        // Gone cwd on terminal falls back to plain shell.
        let gone_cwd = session::Window {
            kind: session::WindowKind::Terminal(session::Terminal {
                folder: Some(Folder::here("/work")),
                restore: Some(Restore {
                    argv: vec!["lazygit".into()],
                    in_shell: true,
                    cwd: Some(PathBuf::from("/gone")),
                }),
                ..Default::default()
            }),
            ..remote.clone()
        };
        let launch = plan(&gone_cwd, &env).unwrap();
        let cmd = launch_command(&launch, "s1", "tok-gone", true);
        assert!(!cmd.contains("SPACES_RUN="), "{cmd}");
        assert!(!cmd.contains("--in-shell"), "{cmd}");

        // Root terminal skips restore.
        let mut env_root = test_plan_env(&config, &entries, &dirs);
        env_root.as_root = true;
        let launch = plan(&remote, &env_root).unwrap();
        let cmd = launch_command(&launch, "s1", "tok-root", true);
        assert!(!cmd.contains("SPACES_RUN="), "{cmd}");

        // App launch quotes argv and cds into cwd.
        let app_launch = Launch::App {
            argv: vec!["/bin/zathura".into(), "/work/it's here.pdf".into()],
            cwd: Some(PathBuf::from("/work")),
            class: ClassPattern::exact("org.pwmt.zathura"),
        };
        let cmd = launch_command(&app_launch, "s1", "tok-a", true);
        assert_eq!(
            cmd,
            "cd -- '/work' && export SPACES_RESTORE='tok-a' && exec setsid uwsm-app -- '/bin/zathura' '/work/it'\\''s here.pdf'"
        );

        // DesktopEntry launches by `<id>.desktop` via uwsm-app.
        let de_launch = Launch::DesktopEntry {
            id: "org.gnome.Nautilus".into(),
            class: ClassPattern::exact("org.gnome.Nautilus"),
        };
        assert_eq!(
            launch_command(&de_launch, "s1", "tok-d", true),
            "export SPACES_RESTORE='tok-d' && exec setsid uwsm-app -- 'org.gnome.Nautilus.desktop'"
        );
    }

    #[test]
    fn match_window_claims_by_token_then_identical_lane_places() {
        let files_launch = Launch::DesktopEntry {
            id: "files".into(),
            class: ClassPattern::exact("Files"),
        };
        let browser_a = Launch::App {
            argv: vec!["chromium".into(), "https://a/".into()],
            cwd: None,
            class: ClassPattern::exact("chromium"),
        };
        let browser_b = Launch::App {
            argv: vec!["chromium".into(), "https://b/".into()],
            cwd: None,
            class: ClassPattern::exact("chromium"),
        };
        let dummy_win = session::Window {
            tab: 1,
            kind: session::WindowKind::App(session::App::default()),
            address: String::new(),
            floating: None,
            fullscreen: 0,
        };
        let mut spaces = vec![Restoring::new(
            session::Space {
                windows: vec![dummy_win.clone(), dummy_win.clone(), dummy_win.clone(), dummy_win],
                ..Default::default()
            },
            "s1".into(),
            1,
            vec![
                Some(files_launch.clone()),
                Some(files_launch.clone()),
                Some(browser_a.clone()),
                Some(browser_b.clone()),
            ],
            1,
            1,
        )];
        let mut lanes = build_class_lanes(&spaces);
        assert_eq!(lanes.len(), 2);

        let now = Instant::now();
        // Start first place in each lane.
        let p0 = lanes[0].queued.pop_front().unwrap();
        lanes[0].in_flight = Some(InFlight {
            place: p0,
            launch: files_launch.clone(),
            started_at: now,
            last_window_at: None,
            filled: false,
        });
        let p2 = lanes[1].queued.pop_front().unwrap();
        lanes[1].in_flight = Some(InFlight {
            place: p2,
            launch: browser_a.clone(),
            started_at: now,
            last_window_at: None,
            filled: false,
        });

        // First Files window arrives with token -> claims (0, 0).
        let tok0 = spaces[0].slots[0].token.clone();
        let w1 = OpenedWindow {
            address: "0x1".into(),
            workspace: lanes[0].workspace.clone(),
            token: Some(tok0.clone()),
        };
        assert_eq!(match_window(&w1, &spaces, &mut lanes, now), Matched::Place((0, 0)));
        spaces[0].slots[0].address = Some("0x1".into());

        // Second Files window from the same start carries the SAME token (now
        // already claimed) -> falls back to lane and claims identical queued (0, 1)!
        let w2 = OpenedWindow {
            address: "0x2".into(),
            workspace: lanes[0].workspace.clone(),
            token: Some(tok0),
        };
        assert_eq!(match_window(&w2, &spaces, &mut lanes, now), Matched::Place((0, 1)));
        spaces[0].slots[1].address = Some("0x2".into());
        assert!(lanes[0].queued.is_empty());

        // Third extra Files window has no remaining identical place -> Unmatched (safety net).
        let w3 = OpenedWindow {
            address: "0x3".into(),
            workspace: lanes[0].workspace.clone(),
            token: None,
        };
        assert_eq!(match_window(&w3, &spaces, &mut lanes, now), Matched::Unmatched);

        // Browser A opens without token (running instance) -> fills in-flight (0, 2).
        let b1 = OpenedWindow {
            address: "0x4".into(),
            workspace: lanes[1].workspace.clone(),
            token: None,
        };
        assert_eq!(match_window(&b1, &spaces, &mut lanes, now), Matched::Place((0, 2)));
        spaces[0].slots[2].address = Some("0x4".into());

        // Extra browser window must NOT steal Browser B (different URLs -> Launch !=).
        let b_extra = OpenedWindow {
            address: "0x5".into(),
            workspace: lanes[1].workspace.clone(),
            token: None,
        };
        assert_eq!(
            match_window(&b_extra, &spaces, &mut lanes, now),
            Matched::Unmatched
        );
        assert_eq!(lanes[1].queued.len(), 1);
    }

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
        let found = wait_for_window_or_abort(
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
