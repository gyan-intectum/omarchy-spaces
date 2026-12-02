//! Starting windows and telling which saved place each one that opens is
//! for. Terminals all start at once (`TerminalLane`); other apps start one at
//! a time per class pattern, each on its own hidden workspace (`ClassLane`).
//! `match_window` claims a window by its token, else by its lane.

use std::collections::{HashSet, VecDeque};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use crate::browser::ClassPattern;
use crate::commands::session_workspace;
use crate::hypr::{self, Hypr};
use crate::shell;

use super::plan::{Launch, launch_command, window_label};
use super::restoring::Restoring;
use super::{HIDDEN, RESTORE_RULE_PREFIX};

/// How long any launched window has to open before the engine gives up on it.
const OPEN_TIMEOUT: Duration = Duration::from_secs(20);

/// How long a class lane waits for extra windows from one start while it still
/// has queued places with an identical `Launch`.
const SETTLE: Duration = Duration::from_millis(500);

/// Coordinates of one saved window slot: `(space_index, window_index)`.
pub(super) type PlaceId = (usize, usize);

/// A newly opened window as seen by the matching function.
#[derive(Debug, Clone)]
pub(super) struct OpenedWindow {
    pub(super) address: String,
    pub(super) workspace: String,
    pub(super) token: Option<String>,
}

/// Result of matching a newly opened window against planned places.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Matched {
    Place(PlaceId),
    Unmatched,
}

/// Decides which planned place a newly opened window belongs to:
/// 1. Token first: if `window.token` matches an unclaimed place, claim it.
/// 2. Class lane fallback: otherwise, find the class lane owning
///    `window.workspace` with an in-flight start. Take the in-flight place if
///    still empty, else the first queued place whose `Launch` equals it.
/// 3. Otherwise `Matched::Unmatched` (handled by the safety net).
pub(super) fn match_window(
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
    if let Some(pos) = lane
        .queued
        .iter()
        .position(|&(s, n)| spaces[s].slots[n].launch.as_ref() == Some(&in_flight.launch))
    {
        let place = lane.queued.remove(pos).unwrap();
        in_flight.last_window_at = Some(now);
        return Matched::Place(place);
    }
    Matched::Unmatched
}

/// Started terminal waiting on `HIDDEN`.
pub(super) struct StartedTerminal {
    pub(super) place: PlaceId,
    pub(super) deadline: Instant,
    pub(super) guard: RestoreWaitingGuard,
}

/// All planned terminals, started all at once on `HIDDEN`.
#[derive(Default)]
pub(super) struct TerminalLane {
    pub(super) started: Vec<StartedTerminal>,
}

impl TerminalLane {
    pub(super) fn start_all(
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

    pub(super) fn take(&mut self, place: PlaceId) {
        self.started.retain(|t| t.place != place);
    }

    pub(super) fn check(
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

    pub(super) fn due(&self) -> Option<Instant> {
        self.started.iter().map(|t| t.deadline).min()
    }
}

pub(super) struct InFlight {
    pub(super) place: PlaceId,
    pub(super) launch: Launch,
    pub(super) started_at: Instant,
    pub(super) last_window_at: Option<Instant>,
    pub(super) filled: bool,
}

/// One class pattern's lane: its own hidden workspace, its own Hyprland rule,
/// and at most one launch in flight at a time.
pub(super) struct ClassLane {
    pub(super) pattern: ClassPattern,
    pub(super) workspace: String,
    pub(super) rule_name: String,
    pub(super) rule_on: bool,
    pub(super) in_flight: Option<InFlight>,
    pub(super) queued: VecDeque<PlaceId>,
}

impl ClassLane {
    pub(super) fn has_identical_queued(&self, launch: &Launch, spaces: &[Restoring]) -> bool {
        self.queued
            .iter()
            .any(|&(s, n)| spaces[s].slots[n].launch.as_ref() == Some(launch))
    }

    pub(super) fn enable_rule(&mut self, hypr: &Hypr) {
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

    pub(super) fn disable_rule(&mut self, hypr: &Hypr) {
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

    pub(super) fn start_next(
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
            let cmd = launch_command(
                &launch,
                &spaces[s].id,
                &spaces[s].slots[n].token,
                has_uwsm_app,
            );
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

    pub(super) fn check(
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
                    || in_flight.last_window_at.is_none_or(|at| now >= at + SETTLE);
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

    pub(super) fn due(&self, spaces: &[Restoring]) -> Option<Instant> {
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
pub(super) struct LaneRules<'a> {
    pub(super) hypr: &'a Hypr,
    pub(super) lanes: Vec<ClassLane>,
}

impl Drop for LaneRules<'_> {
    fn drop(&mut self) {
        for lane in &mut self.lanes {
            lane.disable_rule(self.hypr);
        }
    }
}

pub(super) fn build_class_lanes(spaces: &[Restoring]) -> Vec<ClassLane> {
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

/// Ephemeral marker created while waiting for a restored terminal window.
/// `space shell --exec` removes it if the command exits before mapping a
/// window, letting `space restore` stop waiting for it immediately.
pub(super) struct RestoreWaitingGuard {
    pub(super) path: Option<PathBuf>,
}

impl RestoreWaitingGuard {
    pub(super) fn create(token: &str) -> Self {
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

    pub(super) fn exited_early(&self) -> bool {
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session;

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
                windows: vec![
                    dummy_win.clone(),
                    dummy_win.clone(),
                    dummy_win.clone(),
                    dummy_win,
                ],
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
        assert_eq!(
            match_window(&w1, &spaces, &mut lanes, now),
            Matched::Place((0, 0))
        );
        spaces[0].slots[0].address = Some("0x1".into());

        // Second Files window from the same start carries the SAME token (now
        // already claimed) -> falls back to lane and claims identical queued (0, 1)!
        let w2 = OpenedWindow {
            address: "0x2".into(),
            workspace: lanes[0].workspace.clone(),
            token: Some(tok0),
        };
        assert_eq!(
            match_window(&w2, &spaces, &mut lanes, now),
            Matched::Place((0, 1))
        );
        spaces[0].slots[1].address = Some("0x2".into());
        assert!(lanes[0].queued.is_empty());

        // Third extra Files window has no remaining identical place -> Unmatched (safety net).
        let w3 = OpenedWindow {
            address: "0x3".into(),
            workspace: lanes[0].workspace.clone(),
            token: None,
        };
        assert_eq!(
            match_window(&w3, &spaces, &mut lanes, now),
            Matched::Unmatched
        );

        // Browser A opens without token (running instance) -> fills in-flight (0, 2).
        let b1 = OpenedWindow {
            address: "0x4".into(),
            workspace: lanes[1].workspace.clone(),
            token: None,
        };
        assert_eq!(
            match_window(&b1, &spaces, &mut lanes, now),
            Matched::Place((0, 2))
        );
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
}
