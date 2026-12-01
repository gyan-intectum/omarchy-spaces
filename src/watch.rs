//! `space watch`: the monitors with their tabs, and the spaces (`view.rs`),
//! printed again, one line of JSON each time, whenever they change. The shell plugin draws the bar and the sidebar from
//! it and nothing else, so where you are is decided here alone, each line
//! being the whole of it: the plugin must not put it together from Hyprland's
//! events too, which reach it in another order.
//!
//! Hyprland says when windows and workspaces change, on its event socket, so
//! its state is read again then, and every `SLOW` for what it doesn't say: a
//! window resized, which the saved session (`session.rs`) has. Going somewhere
//! shows at once, and again once the burst it's part of has settled. When
//! Hyprland can't be read, what it last said stands. Nothing
//! says what the terminals' shells do, so those are read from `/proc`,
//! which costs a few small reads: the active space's every `FAST`, the rest
//! every `SLOW`, and all of them at once when a window's title changes, as
//! terminals retitle themselves on `cd` and when a command starts.
//!
//! An agent's `done` shows until you focus its window: then its turn is
//! seen. What agents note has no turns: those are told apart here
//! (`status::Turns`), and a new watch starts over. With `--sounds`, as the
//! plugin runs it, it plays a sound, if the config has them on, when an agent
//! starts needing you or finishes while you aren't looking (`sound.rs`).
//!
//! It exits when Hyprland's event socket closes, when nobody reads what it
//! prints, and when its binary has been replaced (`cargo install`), so that
//! whatever started it can start it again: the plugin restarts it.

use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::path::Path;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Result, bail};

use crate::browser::{self, Browsers};
use crate::config::Config;
use crate::desktop;
use crate::hypr::Hypr;
use crate::live;
use crate::paths;
use crate::restore;
use crate::session;
use crate::spaces::Store;
use crate::state::{self, Last};
use crate::{events, kitty, sound, status, terminal, view};

/// How often the active space's terminals' shells are read.
const FAST: Duration = Duration::from_millis(200);
/// How often every other terminal's shell is read, and the binary checked.
const SLOW: Duration = Duration::from_secs(2);
/// How long to let a burst of events settle before reading again: opening a
/// window sends several.
const SETTLE: Duration = Duration::from_millis(20);
/// How long after `space watch` starts a saved `session-previous.json` keeps
/// `restoring` true while waiting for the plugin's `space restore --auto` to
/// begin.
const PENDING_RESTORE: Duration = Duration::from_secs(30);

/// What wakes the watch.
enum Message {
    Hyprland(String),
    HyprlandGone,
}

pub fn watch(sounds: bool) -> Result<()> {
    let hypr = Hypr::from_env()?;
    let (send, messages) = mpsc::channel();
    let events = hypr.events()?;
    std::thread::spawn(move || {
        for event in events {
            if send.send(Message::Hyprland(event)).is_err() {
                return;
            }
        }
        let _ = send.send(Message::HyprlandGone);
    });
    let state_dir = paths::state_dir();
    let status_dir = paths::status_dir();

    // What spaces.json held before the snapshot was taken.
    let mut known = Store::load(&state_dir)?.spaces;
    let mut snapshot = live::snapshot(&hypr)?;
    // What each window's shell was doing when last read, by address.
    let mut shells: HashMap<String, (terminal::Place, Option<terminal::Shell>)> = HashMap::new();
    let mut reports_by_window: HashMap<String, Option<space_session::WindowReport>> =
        HashMap::new();
    let mut kitty = kitty::Reader::default();
    let mut last = Last::load(&state_dir)?;
    // Saving the session is a convenience; the watch goes on without it.
    let mut saver = session::Saver::new(&state_dir, &hypr.instance)
        .inspect_err(|e| eprintln!("space: warning: {e:#}"))
        .ok();
    // Browser windows that showed a new tab since their browser last noted
    // them, with what it noted: taken to have more than one tab until it
    // notes them again, so their tabs on the bar say so at once.
    let mut new_tabs: HashMap<String, browser::Shown> = HashMap::new();
    // What the browser's windows hold, from before this watch to start with.
    let mut browsers = Browsers::new(
        saver
            .as_mut()
            .map(|saver| restore::known_browsers(&saver.before()))
            .unwrap_or_default(),
        browser::ADAPTERS,
    );
    let mut desktop_entries = desktop::Cache::load();
    let mut last_seen = stamp(&state_dir.join("last"));
    // The turn each agent was on when you last looked at it.
    let mut seen: HashMap<String, u64> = HashMap::new();
    // What each agent was last doing, to ring on a change.
    let mut words: HashMap<String, String> = HashMap::new();
    // When each window's effective status last changed (Unix ms).
    let mut status_since: HashMap<String, (status::Status, u64)> = HashMap::new();
    let mut seeded = false;
    let mut turns = status::Turns::default();
    // `None` until the config can be read.
    let mut config = read_config();
    let mut config_seen = stamp(&paths::config_file());
    let mut focused = hypr.active_window_address()?;
    let mut read_all = true;
    let mut restore_wait = RestoreWait::new(&state_dir, Instant::now());
    let mut was_restoring = false;
    let mut slow_at = Instant::now();
    // When to read again after a switch shown before its burst settled.
    let mut again_at: Option<Instant> = None;
    let mut printed = String::new();
    let mut out = std::io::stdout().lock();
    // What `space events` reads. A convenience too: the watch goes on
    // without it, and without it when another watch already serves them,
    // retrying on the slow tick so an overlapping restart takes over cleanly.
    let mut hub = serve_hub();
    // Whether a window opened on a hidden restore workspace, to bring out (and
    // clear any leftover restore rules) once no restore holds the lock.
    let mut strays = false;

    loop {
        let now = Instant::now();
        let restore_enabled = config.as_ref().is_none_or(|c| c.restore.enabled);
        let restoring =
            restore_wait.restoring(restore::running(), restore_enabled, &state_dir, now);
        let restore_ended = was_restoring && !restoring;
        was_restoring = restoring;
        if restore_ended {
            read_all = true;
            refresh(&hypr, &mut snapshot);
        }
        if now >= slow_at {
            read_all = true;
            slow_at = now + SLOW;
            if replaced() {
                return Ok(());
            }
            if hub.is_none() {
                hub = serve_hub();
            }
            // Hyprland has no event for a window resized or a split turned.
            if !restore_ended {
                refresh(&hypr, &mut snapshot);
            }
            desktop_entries.refresh();
            browsers.refresh(&snapshot.browser_windows, now);
        }

        // What the terminals' shells are doing: the active space's now, and
        // new ones', the rest when due.
        let live_addresses: HashSet<String> = snapshot
            .space_windows
            .iter()
            .map(|w| w.address.clone())
            .collect();
        shells.retain(|address, _| live_addresses.contains(address));
        reports_by_window.retain(|address, _| live_addresses.contains(address));
        let refresh_all = read_all;
        for window in &snapshot.space_windows {
            let known = shells.get(&window.address);
            if refresh_all
                || snapshot.active() == Some(window.space.as_str())
                || known.is_none_or(|(place, _)| *place != window.place)
            {
                let before = known.and_then(|(_, shell)| Some(shell.as_ref()?.pid));
                let shell = terminal::shell(window.place, before);
                if shell.is_none() {
                    let rep = terminal::window_report(window.place);
                    reports_by_window.insert(window.address.clone(), rep);
                } else {
                    reports_by_window.remove(&window.address);
                }
                shells.insert(window.address.clone(), (window.place, shell));
            }
        }
        read_all = false;

        // OSC 7501 status from Kitty's remote-control sockets (Omarchy sets
        // `listen_on unix:${XDG_RUNTIME_DIR}/omarchy-kitty-{kitty_pid}`).
        let live_pids: HashSet<u32> = snapshot.space_windows.iter().map(|w| w.place.pid).collect();
        kitty.retain(&live_pids);
        let mut refreshed_kitty = HashSet::new();
        for window in &snapshot.space_windows {
            let pid = window.place.pid;
            if (refresh_all
                || snapshot.active() == Some(window.space.as_str())
                || kitty.has_status(pid)
                || !kitty.is_known(pid))
                && refreshed_kitty.insert(pid)
            {
                kitty.refresh(pid);
            }
        }

        // Visits change from other `space` commands.
        let visited = stamp(&state_dir.join("last"));
        if visited != last_seen {
            last = Last::load(&state_dir)?;
            last_seen = visited;
        }
        let configured = stamp(&paths::config_file());
        if configured != config_seen {
            // Halfway through a change, or mistaken, what it last said stands.
            config = read_config().or(config);
            config_seen = configured;
        }

        let mut live = live::live_from_with_reports(
            &snapshot,
            |window| shells.get(&window.address)?.1.clone(),
            |window| reports_by_window.get(&window.address)?.clone(),
        );
        live.apply_kitty(&snapshot, &kitty);
        live.browsers = browsers.shown();
        count_new_tabs(&mut new_tabs, &mut live.browsers, &snapshot.space_windows);
        let reports = status::read_reports(&status_dir, true);
        live.apply_reports(&snapshot, &reports, true);
        turns.follow(live.agents_mut());
        // The agent in the window you're looking at is seen, as is a
        // space-level report for the space you're in.
        if let Some(focused) = &focused {
            for (window, agent) in live.agents() {
                if window == focused {
                    seen.insert(agent.process.clone(), agent.turn);
                }
            }
        }
        if let Some(active) = snapshot.active() {
            for (space, agent) in live.space_agents() {
                if space == active {
                    seen.insert(agent.process.clone(), agent.turn);
                }
            }
        }
        // A change in what an agent is doing may call for a sound. Statuses
        // already present when `watch` starts don't ring.
        for (window, agent) in live.agents() {
            let before = words.insert(agent.process.clone(), agent.word.clone());
            if !sounds || !seeded {
                continue;
            }
            let looking = focused.as_deref() == Some(window);
            let before = before.as_deref().unwrap_or("");
            if let Some(config) = &config
                && let Some(alert) = sound::alert(before, &agent.word, looking)
            {
                sound::play(config, alert);
            }
        }
        for (space, agent) in live.space_agents() {
            let before = words.insert(agent.process.clone(), agent.word.clone());
            if !sounds || !seeded {
                continue;
            }
            let looking = snapshot.active() == Some(space);
            let before = before.as_deref().unwrap_or("");
            if let Some(config) = &config
                && let Some(alert) = sound::alert(before, &agent.word, looking)
            {
                sound::play(config, alert);
            }
        }
        seeded = true;
        let live_keys: HashSet<String> = live
            .agents()
            .chain(live.space_agents())
            .map(|(_, a)| a.process.clone())
            .collect();
        seen.retain(|key, _| live_keys.contains(key));
        words.retain(|key, _| live_keys.contains(key));
        live.set_statuses(|agent| seen.get(&agent.process) == Some(&agent.turn));
        let status_changed = update_status_since(&mut status_since, &live.statuses, state::now());

        let mut store = Store::lock(&state_dir)?;
        // Another command changed the spaces, perhaps naming a tab that the
        // snapshot is too old to have, whose name it would then drop.
        if store.spaces != known {
            known = std::mem::take(&mut store.spaces);
            drop(store);
            snapshot = live::snapshot(&hypr)?;
            read_all = true;
            continue;
        }
        let rows = live::rows(&mut store, Some(&live), &last);
        if let Err(e) = store.save() {
            eprintln!("space: warning: {e:#}");
        }
        known = store.saved().clone();
        let session = restore::session_of(
            &hypr.instance,
            &rows,
            &live,
            &snapshot,
            &browsers,
            desktop_entries.entries(),
            &saver
                .as_mut()
                .map(session::Saver::before)
                .unwrap_or_default(),
        );
        // Unlocked before printing, which waits for the reader.
        drop(store);
        if let Some(saver) = &mut saver {
            let browsers = session.browsers();
            match saver.update(session, Instant::now()) {
                // What the browsers hold is kept along with what's saved.
                Ok(true) => browser::keep(&browsers, &session::current_browsers(&state_dir)),
                Ok(false) => {}
                Err(e) => eprintln!("space: warning: {e:#}"),
            }
        }
        if let Some(hub) = &hub {
            hub.publish(events::State::of(&snapshot, &live, &rows, restoring));
        }
        let json = serde_json::to_string(&view::state(&snapshot, &live, &rows, &status_changed))?;
        if json != printed {
            // Nobody reading any more: done.
            if writeln!(out, "{json}").and_then(|()| out.flush()).is_err() {
                return Ok(());
            }
            printed = json;
        }

        // Wait for something to happen, then let the burst settle.
        let mut changed = Change::Nothing;
        let idle_until = Instant::now() + FAST;
        let idle_until = again_at.map_or(idle_until, |at| at.min(idle_until));
        let mut settled_at: Option<Instant> = None;
        loop {
            // A switch takes in only what has already come with it.
            let until = match settled_at {
                Some(_) if changed == Change::Place => Instant::now(),
                Some(at) => at,
                None => idle_until,
            };
            let wait = until.saturating_duration_since(Instant::now());
            let message = match messages.recv_timeout(wait) {
                Ok(message) => message,
                Err(RecvTimeoutError::Timeout) => break,
                Err(RecvTimeoutError::Disconnected) => bail!("Hyprland's events stopped"),
            };
            settled_at.get_or_insert_with(|| Instant::now() + SETTLE);
            match message {
                Message::Hyprland(event) => {
                    strays |= restore::opens_out_of_sight(&event);
                    changed = changed.max(Change::of(&event));
                    follow_title(&event, &mut snapshot);
                    let before = focused.clone();
                    follow(&event, &mut focused);
                    if focused != before {
                        changed = changed.max(Change::Folders);
                    }
                }
                Message::HyprlandGone => bail!("Hyprland's events stopped"),
            }
        }
        if strays {
            strays = !restore::bring_out_strays(&hypr);
        }
        let now = Instant::now();
        let again = again_at.is_some_and(|at| at <= now);
        if again {
            again_at = None;
        }
        if again || changed >= Change::Windows {
            refresh(&hypr, &mut snapshot);
        }
        // Of a switch, only where you are now is read, to show it at once.
        if changed == Change::Place {
            again_at = Some(now + SETTLE);
        } else if again || changed != Change::Nothing {
            read_all = true;
        }
    }
}

/// Reads Hyprland again. When it can't be, what it last said stands, rather
/// than half of it: the next event or slow round reads it anew, and if it has
/// gone, its events end.
fn refresh(hypr: &Hypr, snapshot: &mut live::Snapshot) {
    match live::snapshot(hypr) {
        Ok(read) => *snapshot = read,
        Err(e) => eprintln!("space: warning: {e:#}"),
    }
}

/// What a Hyprland event can change about the spaces, least to most.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Change {
    Nothing,
    /// A title changed, which terminals do on `cd` and as a command starts:
    /// read their shells.
    Folders,
    /// Windows or workspaces came, went or moved: read Hyprland's state.
    Windows,
    /// You, or a monitor, went to another workspace: the same, at once.
    Place,
}

impl Change {
    fn of(event: &str) -> Self {
        let name = event.split_once(">>").map_or(event, |(name, _)| name);
        match name {
            "windowtitle" | "windowtitlev2" => Change::Folders,
            "workspace" | "workspacev2" | "focusedmon" | "focusedmonv2" => Change::Place,
            "openwindow" | "closewindow" | "movewindow" | "movewindowv2" | "createworkspace"
            | "createworkspacev2" | "destroyworkspace" | "destroyworkspacev2"
            | "renameworkspace" | "moveworkspace" | "moveworkspacev2" | "monitoradded"
            | "monitoraddedv2" | "monitorremoved" | "monitorremovedv2" | "changefloatingmode"
            | "configreloaded" => Change::Windows,
            _ => Change::Nothing,
        }
    }
}

/// Notes the focused window from Hyprland's events.
fn follow(event: &str, focused: &mut Option<String>) {
    if let Some(("activewindowv2", data)) = event.split_once(">>") {
        // The events give addresses without Hyprland's `0x`.
        let data = data.trim().trim_start_matches("0x");
        *focused = (!data.is_empty() && data != ",").then(|| format!("0x{data}"));
    }
}

/// Updates a window's live title in place from Hyprland's `windowtitlev2` event
/// (`<addr>,<title>`), so titles stay current without a full clients read.
fn follow_title(event: &str, snapshot: &mut live::Snapshot) {
    let Some(("windowtitlev2", data)) = event.split_once(">>") else {
        return;
    };
    let Some((raw_addr, title)) = data.split_once(',') else {
        return;
    };
    let addr = raw_addr.trim().trim_start_matches("0x");
    if addr.is_empty() {
        return;
    }
    let full = format!("0x{addr}");
    if let Some(window) = snapshot
        .space_windows
        .iter_mut()
        .find(|w| w.address == full)
    {
        window.title = title.to_string();
    }
}

/// Records the Unix ms timestamp when each window entered its current status
/// and returns a flat `address -> status_changed_at` map for `view::state`.
fn update_status_since(
    since: &mut HashMap<String, (status::Status, u64)>,
    statuses: &HashMap<String, status::Status>,
    now_ms: u64,
) -> HashMap<String, u64> {
    since.retain(|addr, _| statuses.contains_key(addr));
    for (addr, &status) in statuses {
        match since.get(addr) {
            Some((prev, _)) if *prev == status => {}
            _ => {
                since.insert(addr.clone(), (status, now_ms));
            }
        }
    }
    since
        .iter()
        .map(|(addr, &(_, at))| (addr.clone(), at))
        .collect()
}

/// Tracks whether a restore is running or about to start right after login.
///
/// At login, `space watch` can start serving `space events` moments before the
/// plugin runs `space restore --auto`. When `session-previous.json` is waiting
/// and `[restore] enabled` is on, report `restoring = true` until `space
/// restore` starts and finishes, the saved session disappears, restore is
/// turned off, or `PENDING_RESTORE` elapses.
struct RestoreWait {
    pending: bool,
    started_at: Instant,
}

impl RestoreWait {
    fn new(state_dir: &Path, now: Instant) -> Self {
        Self {
            pending: session::previous(state_dir).ok().flatten().is_some(),
            started_at: now,
        }
    }

    fn restoring(
        &mut self,
        running: bool,
        restore_enabled: bool,
        state_dir: &Path,
        now: Instant,
    ) -> bool {
        if running {
            self.pending = false;
            return true;
        }
        if self.pending
            && (!restore_enabled
                || now.duration_since(self.started_at) >= PENDING_RESTORE
                || session::previous(state_dir).ok().flatten().is_none())
        {
            self.pending = false;
        }
        self.pending
    }
}

/// Opens the events socket unless another watch is already serving there.
fn serve_hub() -> Option<events::Hub> {
    events::Hub::serve(&events::socket())
        .inspect_err(|e| eprintln!("space: warning: {e:#}"))
        .ok()
        .flatten()
}

/// The config, or `None` when it can't be read.
fn read_config() -> Option<Config> {
    Config::load()
        .inspect_err(|e| eprintln!("space: warning: {e:#}"))
        .ok()
}

/// When a file last changed, and its size, to notice another `space`
/// writing it.
fn stamp(path: &Path) -> Option<(SystemTime, u64)> {
    let meta = std::fs::metadata(path).ok()?;
    Some((meta.modified().ok()?, meta.len()))
}

/// Whether this program's binary has been replaced since it started, as
/// `cargo install` does: the kernel marks the running one deleted.
fn replaced() -> bool {
    std::fs::read_link("/proc/self/exe")
        .is_ok_and(|exe| exe.to_string_lossy().ends_with(" (deleted)"))
}

/// Has the browser windows in `shown` that show a new tab, which their browser
/// hasn't noted yet, count more than one tab until it notes them again.
/// `new_tabs` holds them between calls, with what was noted of each.
fn count_new_tabs(
    new_tabs: &mut HashMap<String, browser::Shown>,
    shown: &mut HashMap<String, browser::Shown>,
    windows: &[live::SpaceWindow],
) {
    new_tabs.retain(|address, _| shown.contains_key(address));
    for window in windows {
        let Some(shown) = shown.get_mut(&window.address) else {
            continue;
        };
        if browser::page_title(&window.class, &window.title).is_none() {
            new_tabs.insert(window.address.clone(), shown.clone());
        } else if new_tabs.get(&window.address) != Some(shown) {
            new_tabs.remove(&window.address);
        }
        if new_tabs.contains_key(&window.address) {
            shown.tabs = shown.tabs.max(2);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layout::Rect;

    #[test]
    fn counts_a_browser_window_on_a_new_tab_as_having_more() {
        let window = |title: &str| live::SpaceWindow {
            address: "0x1".into(),
            place: terminal::Place {
                pid: 1,
                nth: 0,
                of: 1,
            },
            space: "s1".into(),
            tab: Some(1),
            class: "firefox".into(),
            title: title.into(),
            rect: Rect::default(),
            floating: false,
            fullscreen: 0,
            grouped: Vec::new(),
            focus: 0,
        };
        let noted = |title: &str| browser::Shown {
            tabs: 1,
            title: title.into(),
        };
        let page = window("Docs — Default — Mozilla Firefox");
        let blank = window("Mozilla Firefox");
        let mut new_tabs = HashMap::new();
        let mut count = |window: &live::SpaceWindow, noted: browser::Shown| {
            let mut shown = HashMap::from([("0x1".to_string(), noted)]);
            count_new_tabs(&mut new_tabs, &mut shown, std::slice::from_ref(window));
            shown["0x1"].tabs
        };
        assert_eq!(count(&page, noted("Docs")), 1);
        assert_eq!(count(&blank, noted("Docs")), 2, "on a new tab");
        assert_eq!(count(&page, noted("Docs")), 2, "until it's noted again");
        assert_eq!(count(&page, noted("Next")), 1);
    }

    #[test]
    fn sorts_events_by_what_they_change() {
        assert_eq!(Change::of("windowtitlev2>>55a4,~/ren"), Change::Folders);
        assert_eq!(
            Change::of("openwindow>>55a4,s1:1,kitty,zsh"),
            Change::Windows
        );
        assert_eq!(Change::of("workspacev2>>-1337,s1:2"), Change::Place);
        assert_eq!(Change::of("focusedmonv2>>DP-1,11"), Change::Place);
        assert_eq!(Change::of("monitorremoved>>DP-1"), Change::Windows);
        assert_eq!(Change::of("activewindowv2>>55a4"), Change::Nothing);
        assert_eq!(Change::of("garbage"), Change::Nothing);
        assert!(Change::Place > Change::Windows && Change::Windows > Change::Folders);
        assert!(Change::Folders > Change::Nothing);
    }

    #[test]
    fn follows_the_focused_window() {
        let mut focused = None;
        follow("activewindowv2>>55a4", &mut focused);
        assert_eq!(focused.as_deref(), Some("0x55a4"));
        follow("openwindow>>66b5,s1:1,kitty,zsh", &mut focused);
        assert_eq!(focused.as_deref(), Some("0x55a4"));
        follow("activewindowv2>>", &mut focused);
        assert_eq!(focused, None);
    }

    #[test]
    fn tracks_when_each_window_status_changed() {
        let mut since = HashMap::new();
        let mut statuses = HashMap::from([("0x1".into(), status::Status::Working)]);
        assert_eq!(
            update_status_since(&mut since, &statuses, 1000).get("0x1"),
            Some(&1000)
        );
        // Same status keeps its original timestamp.
        assert_eq!(
            update_status_since(&mut since, &statuses, 2000).get("0x1"),
            Some(&1000)
        );
        // Status change updates the timestamp.
        statuses.insert("0x1".into(), status::Status::Waiting);
        assert_eq!(
            update_status_since(&mut since, &statuses, 3000).get("0x1"),
            Some(&3000)
        );
        // Cleared status is pruned.
        statuses.clear();
        assert!(update_status_since(&mut since, &statuses, 4000).is_empty());
        assert!(since.is_empty());
    }

    #[test]
    fn follows_window_title_updates_in_place() {
        let mut snapshot = live::Snapshot::default();
        snapshot.space_windows.push(live::SpaceWindow {
            address: "0x55a4".into(),
            place: terminal::Place {
                pid: 1,
                nth: 0,
                of: 1,
            },
            space: "s1".into(),
            tab: Some(1),
            class: "kitty".into(),
            title: "old".into(),
            rect: Default::default(),
            floating: false,
            fullscreen: 0,
            grouped: vec![],
            focus: 0,
        });
        follow_title("windowtitlev2>>55a4,fix, commas too", &mut snapshot);
        assert_eq!(snapshot.space_windows[0].title, "fix, commas too");
    }

    #[test]
    fn this_binary_is_not_replaced() {
        assert!(!replaced());
    }

    fn saved_previous(dir: &Path) {
        let saved = session::Session {
            instance: "before".into(),
            spaces: vec![session::Space {
                windows: vec![session::Window {
                    tab: 1,
                    kind: session::WindowKind::Terminal(session::Terminal::default()),
                    address: String::new(),
                    floating: None,
                    fullscreen: 0,
                }],
                ..Default::default()
            }],
        };
        session::set_previous(dir, &saved).unwrap();
    }

    #[test]
    fn restore_wait_holds_until_auto_restore_runs_expires_or_disables() {
        let dir = tempfile::tempdir().unwrap();
        let t0 = Instant::now();

        // Without a saved previous session, nothing is pending.
        let mut idle = RestoreWait::new(dir.path(), t0);
        assert!(!idle.restoring(false, true, dir.path(), t0));
        assert!(idle.restoring(true, true, dir.path(), t0));
        assert!(!idle.restoring(false, true, dir.path(), t0));

        // With a saved previous session and auto-restore enabled, pending holds
        // `restoring = true` before `space restore` starts, transitions cleanly
        // once it runs, and clears immediately when it finishes (even if a file
        // remained).
        saved_previous(dir.path());
        let mut wait = RestoreWait::new(dir.path(), t0);
        assert!(wait.restoring(false, true, dir.path(), t0));
        assert!(wait.restoring(true, true, dir.path(), t0 + Duration::from_secs(1)));
        assert!(!wait.restoring(false, true, dir.path(), t0 + Duration::from_secs(2)));

        // Turning `restore.enabled` off clears pending immediately.
        let mut disabled = RestoreWait::new(dir.path(), t0);
        assert!(!disabled.restoring(false, false, dir.path(), t0));

        // Removing `session-previous.json` clears pending without waiting.
        let mut consumed = RestoreWait::new(dir.path(), t0);
        assert!(consumed.restoring(false, true, dir.path(), t0));
        session::set_previous(dir.path(), &session::Session::default()).unwrap();
        assert!(!consumed.restoring(false, true, dir.path(), t0 + Duration::from_millis(50)));

        // If `space restore` never starts, pending expires after `PENDING_RESTORE`.
        saved_previous(dir.path());
        let mut expired = RestoreWait::new(dir.path(), t0);
        assert!(expired.restoring(
            false,
            true,
            dir.path(),
            t0 + PENDING_RESTORE - Duration::from_secs(1)
        ));
        assert!(!expired.restoring(false, true, dir.path(), t0 + PENDING_RESTORE));
    }
}
