//! The matching engine: starting saved windows out of sight, and telling which
//! place each window that opens is for. It goes by each `Launch`'s
//! `identity()` alone, never by what kind of window it is:
//!
//! - Told by their token (`TokenLane`): all start at once, on `HIDDEN`.
//! - Told by their class (`ClassLane`): one at a time for each class pattern,
//!   on a hidden workspace of the pattern's own, under a window rule for it.
//!
//! The engine only starts windows and matches them. What becomes of a place
//! once it's filled or given up on is the caller's (`run`): `match_window`
//! says which place a window is for, and `start` and `check` which places it
//! gave up on.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use crate::browser::ClassPattern;
use crate::hypr::{self, Hypr};
use crate::shell;

use super::plan::{Identity, Launch};
use super::restoring::Restoring;
use super::{HIDDEN, RESTORE_RULE_PREFIX};

/// How long any launched window has to open before the engine gives up on it.
const OPEN_TIMEOUT: Duration = Duration::from_secs(20);

/// How long a class lane waits for extra windows from one start while it still
/// has queued places with an identical `Launch`.
const SETTLE: Duration = Duration::from_millis(500);

/// Coordinates of one saved window slot: `(space_index, window_index)`.
pub(super) type PlaceId = (usize, usize);

/// A saved window to start: its place, how it's launched, the token it's
/// given, and the shell command that starts it with that token.
pub(super) struct Start {
    pub(super) place: PlaceId,
    pub(super) launch: Launch,
    pub(super) token: String,
    pub(super) command: String,
}

/// A place the engine gave up on, and why.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct GaveUp {
    pub(super) place: PlaceId,
    pub(super) why: Why,
}

/// Why the engine gave up on a place.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Why {
    /// Hyprland wouldn't run its command.
    NotStarted,
    /// Its command ended before it opened a window.
    Exited,
    /// It opened no window in time.
    TimedOut,
    /// An earlier start of its class opened no window in time, so it isn't
    /// started.
    Cancelled,
}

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

/// Every lane of a restore. Its class rules are on from `new` until it's
/// dropped, including on early error returns.
pub(super) struct Lanes<'a> {
    hypr: &'a Hypr,
    tokens: TokenLane,
    classes: Vec<ClassLane>,
}

impl<'a> Lanes<'a> {
    /// Sorts `starts` into lanes by their launch's identity, and turns each
    /// class lane's rule on before anything starts.
    pub(super) fn new(hypr: &'a Hypr, starts: Vec<Start>) -> Self {
        let (tokens, mut classes) = sort(starts);
        for lane in &mut classes {
            lane.set_rule(hypr, true);
        }
        Self {
            hypr,
            tokens,
            classes,
        }
    }

    /// Starts what it can: everything told by its token, and the first of each
    /// class.
    pub(super) fn start(&mut self, now: Instant) -> Vec<GaveUp> {
        let mut gave_up = self.tokens.start_all(self.hypr, now);
        for lane in &mut self.classes {
            gave_up.extend(lane.start_next(self.hypr, now));
        }
        gave_up
    }

    /// Gives up on what has had its time or whose command has ended, and
    /// starts what's next.
    pub(super) fn check(&mut self, now: Instant) -> Vec<GaveUp> {
        let mut gave_up = self.tokens.check(now);
        for lane in &mut self.classes {
            gave_up.extend(lane.check(self.hypr, now));
        }
        gave_up
    }

    /// When it next has something to do, if it has anything left.
    pub(super) fn due(&self) -> Option<Instant> {
        self.tokens
            .due()
            .into_iter()
            .chain(self.classes.iter().filter_map(ClassLane::due))
            .min()
    }

    /// Whether it waits on a command that may end before its window opens,
    /// which only looking says.
    pub(super) fn polls(&self) -> bool {
        !self.tokens.started.is_empty()
    }

    /// Which place a window that opened is for (`match_window`). A place it
    /// matches is no longer waited for.
    pub(super) fn match_window(
        &mut self,
        window: &OpenedWindow,
        spaces: &[Restoring],
        now: Instant,
    ) -> Matched {
        let matched = match_window(window, spaces, &mut self.classes, now);
        if let Matched::Place(place) = matched {
            self.tokens.take(place);
        }
        matched
    }
}

impl Drop for Lanes<'_> {
    fn drop(&mut self) {
        for lane in &mut self.classes {
            lane.set_rule(self.hypr, false);
        }
    }
}

/// Splits `starts` by how their windows are told apart: by their token, or
/// by their class, with a lane for each class pattern.
fn sort(starts: Vec<Start>) -> (TokenLane, Vec<ClassLane>) {
    let mut tokens = TokenLane::default();
    let mut classes: Vec<ClassLane> = Vec::new();
    for start in starts {
        let pattern = match start.launch.identity() {
            Identity::Token => {
                tokens.queued.push(start);
                continue;
            }
            Identity::Class(pattern) => pattern.clone(),
        };
        match classes.iter_mut().find(|lane| lane.pattern == pattern) {
            Some(lane) => lane.queued.push_back(start),
            None => {
                let idx = classes.len() + 1;
                classes.push(ClassLane {
                    pattern,
                    workspace: format!("{HIDDEN}-{idx}"),
                    rule_name: format!("{RESTORE_RULE_PREFIX}{idx}"),
                    rule_on: false,
                    in_flight: None,
                    queued: VecDeque::from([start]),
                });
            }
        }
    }
    (tokens, classes)
}

/// Decides which planned place a newly opened window belongs to:
/// 1. Token first: if `window.token` names an unclaimed place, claim it.
/// 2. Class lane fallback, in the lane owning `window.workspace`. The start
///    that opened the window is the one its token names, else the one in
///    flight. The window takes that start's place if it's still empty, else
///    the first queued place whose `Launch` equals that start's. So an extra
///    window from an earlier start never takes the place of the start in
///    flight.
/// 3. Otherwise `Matched::Unmatched` (handled by the safety net).
pub(super) fn match_window(
    window: &OpenedWindow,
    spaces: &[Restoring],
    lanes: &mut [ClassLane],
    now: Instant,
) -> Matched {
    // The place its token names, filled or not: the start that opened it.
    let from = window.token.as_deref().and_then(|token| {
        spaces
            .iter()
            .enumerate()
            .find_map(|(s, space)| Some((s, space.slot_by_token(token)?)))
    });
    if let Some((s, n)) = from
        && spaces[s].slots[n].address.is_none()
    {
        for lane in lanes.iter_mut() {
            if let Some(in_flight) = &mut lane.in_flight
                && in_flight.place == (s, n)
            {
                in_flight.filled = true;
                in_flight.last_window_at = Some(now);
            }
        }
        return Matched::Place((s, n));
    }

    let Some(lane) = lanes
        .iter_mut()
        .find(|lane| lane.workspace == window.workspace)
    else {
        return Matched::Unmatched;
    };
    let in_flight = lane.in_flight.as_ref().map(|f| f.place);
    let Some(from) = from.or(in_flight) else {
        return Matched::Unmatched;
    };
    let launch = match &mut lane.in_flight {
        Some(in_flight) if in_flight.place == from => {
            if !in_flight.filled {
                in_flight.filled = true;
                in_flight.last_window_at = Some(now);
                return Matched::Place(from);
            }
            in_flight.launch.clone()
        }
        _ => match &spaces[from.0].slots[from.1].launch {
            Some(launch) => launch.clone(),
            None => return Matched::Unmatched,
        },
    };
    let Some(place) = lane.take_identical(&launch) else {
        return Matched::Unmatched;
    };
    if let Some(in_flight) = &mut lane.in_flight
        && in_flight.place == from
    {
        in_flight.last_window_at = Some(now);
    }
    Matched::Place(place)
}

/// A start told by its token, waiting on `HIDDEN`.
struct StartedToken {
    place: PlaceId,
    deadline: Instant,
    guard: RestoreWaitingGuard,
}

/// Every start told by its token, started all at once on `HIDDEN`.
#[derive(Default)]
struct TokenLane {
    queued: Vec<Start>,
    started: Vec<StartedToken>,
}

impl TokenLane {
    fn start_all(&mut self, hypr: &Hypr, now: Instant) -> Vec<GaveUp> {
        let on = format!("{HIDDEN} silent");
        let mut gave_up = Vec::new();
        for start in self.queued.drain(..) {
            let guard = RestoreWaitingGuard::create(&start.token);
            if let Err(e) = hypr.dispatch(&hypr::exec_on(&start.command, &on)) {
                eprintln!("space: warning: {e:#}");
                gave_up.push(GaveUp {
                    place: start.place,
                    why: Why::NotStarted,
                });
                continue;
            }
            self.started.push(StartedToken {
                place: start.place,
                deadline: now + OPEN_TIMEOUT,
                guard,
            });
        }
        gave_up
    }

    fn take(&mut self, place: PlaceId) {
        self.started.retain(|t| t.place != place);
    }

    fn check(&mut self, now: Instant) -> Vec<GaveUp> {
        let mut gave_up = Vec::new();
        self.started.retain(|started| {
            let why = if started.guard.exited_early() {
                Why::Exited
            } else if now >= started.deadline {
                Why::TimedOut
            } else {
                return true;
            };
            gave_up.push(GaveUp {
                place: started.place,
                why,
            });
            false
        });
        gave_up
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
pub(super) struct ClassLane {
    pattern: ClassPattern,
    workspace: String,
    rule_name: String,
    rule_on: bool,
    in_flight: Option<InFlight>,
    queued: VecDeque<Start>,
}

impl ClassLane {
    fn has_identical_queued(&self, launch: &Launch) -> bool {
        self.queued.iter().any(|start| start.launch == *launch)
    }

    /// Takes the first queued place whose launch equals `launch`, so it isn't
    /// started.
    fn take_identical(&mut self, launch: &Launch) -> Option<PlaceId> {
        let pos = self
            .queued
            .iter()
            .position(|start| start.launch == *launch)?;
        self.queued.remove(pos).map(|start| start.place)
    }

    fn set_rule(&mut self, hypr: &Hypr, enabled: bool) {
        if self.rule_on == enabled {
            return;
        }
        let rule = hypr::open_class_on(
            &self.rule_name,
            self.pattern.as_regex(),
            &format!("{} silent", self.workspace),
            enabled,
        );
        match hypr.eval(&rule) {
            Ok(()) => self.rule_on = enabled,
            Err(e) => eprintln!("space: warning: {e:#}"),
        }
    }

    /// Starts the next queued place, unless one is in flight. Done, it turns
    /// its rule off.
    fn start_next(&mut self, hypr: &Hypr, now: Instant) -> Vec<GaveUp> {
        let mut gave_up = Vec::new();
        while self.in_flight.is_none() {
            let Some(start) = self.queued.pop_front() else {
                self.set_rule(hypr, false);
                break;
            };
            if let Err(e) = hypr.dispatch(&hypr::exec(&start.command)) {
                eprintln!("space: warning: {e:#}");
                gave_up.push(GaveUp {
                    place: start.place,
                    why: Why::NotStarted,
                });
                continue;
            }
            self.in_flight = Some(InFlight {
                place: start.place,
                launch: start.launch,
                started_at: now,
                last_window_at: None,
                filled: false,
            });
        }
        gave_up
    }

    fn check(&mut self, hypr: &Hypr, now: Instant) -> Vec<GaveUp> {
        if let Some(in_flight) = &self.in_flight {
            if in_flight.filled {
                let settled = !self.has_identical_queued(&in_flight.launch)
                    || in_flight.last_window_at.is_none_or(|at| now >= at + SETTLE);
                if settled {
                    self.in_flight = None;
                }
            } else if now >= in_flight.started_at + OPEN_TIMEOUT {
                // An app that opens no window in time isn't started again for
                // this class's remaining places.
                let mut gave_up = vec![GaveUp {
                    place: in_flight.place,
                    why: Why::TimedOut,
                }];
                gave_up.extend(self.queued.drain(..).map(|start| GaveUp {
                    place: start.place,
                    why: Why::Cancelled,
                }));
                self.in_flight = None;
                self.set_rule(hypr, false);
                return gave_up;
            }
        }
        if self.in_flight.is_none() {
            return self.start_next(hypr, now);
        }
        Vec::new()
    }

    fn due(&self) -> Option<Instant> {
        let in_flight = self.in_flight.as_ref()?;
        if !in_flight.filled {
            return Some(in_flight.started_at + OPEN_TIMEOUT);
        }
        let last = in_flight.last_window_at.unwrap_or(in_flight.started_at);
        if self.has_identical_queued(&in_flight.launch) {
            Some(last + SETTLE)
        } else {
            Some(last)
        }
    }
}

/// Ephemeral marker created while waiting for a window told by its token.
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session;

    fn browser(url: &str) -> Launch {
        Launch::App {
            argv: vec!["chromium".into(), url.into()],
            cwd: None,
            class: ClassPattern::exact("chromium"),
        }
    }

    /// One space with a window for each of `launches`.
    fn space(launches: Vec<Launch>) -> Restoring {
        let window = session::Window {
            tab: 1,
            kind: session::WindowKind::App(session::App::default()),
            address: String::new(),
            floating: None,
            fullscreen: 0,
        };
        Restoring::new(
            session::Space {
                windows: vec![window; launches.len()],
                ..Default::default()
            },
            "s1".into(),
            1,
            launches.into_iter().map(Some).collect(),
            1,
            1,
        )
    }

    /// Each planned window of `spaces`, to start.
    fn starts(spaces: &[Restoring]) -> Vec<Start> {
        let mut starts = Vec::new();
        for (s, space) in spaces.iter().enumerate() {
            for (n, slot) in space.slots.iter().enumerate() {
                if let Some(launch) = &slot.launch {
                    starts.push(Start {
                        place: (s, n),
                        launch: launch.clone(),
                        token: slot.token.clone(),
                        command: String::new(),
                    });
                }
            }
        }
        starts
    }

    /// Puts a lane's next queued place in flight, as if just started.
    fn start_next(lane: &mut ClassLane, now: Instant) -> PlaceId {
        let start = lane.queued.pop_front().unwrap();
        lane.in_flight = Some(InFlight {
            place: start.place,
            launch: start.launch,
            started_at: now,
            last_window_at: None,
            filled: false,
        });
        start.place
    }

    fn opened(address: &str, lane: &ClassLane, token: Option<&str>) -> OpenedWindow {
        OpenedWindow {
            address: address.into(),
            workspace: lane.workspace.clone(),
            token: token.map(str::to_string),
        }
    }

    #[test]
    fn sorts_starts_into_lanes_by_identity() {
        let terminal = Launch::Terminal {
            dir: "/".into(),
            run: super::super::plan::TerminalRun::Plain,
        };
        let spaces = vec![space(vec![
            terminal.clone(),
            browser("https://a/"),
            terminal,
            browser("https://b/"),
        ])];
        let (tokens, classes) = sort(starts(&spaces));
        let told_by_token: Vec<PlaceId> = tokens.queued.iter().map(|s| s.place).collect();
        assert_eq!(told_by_token, [(0, 0), (0, 2)]);
        assert_eq!(classes.len(), 1, "one lane for chromium's class");
        assert_eq!(classes[0].queued.len(), 2);
    }

    #[test]
    fn match_window_claims_by_token_then_identical_lane_places() {
        let files_launch = Launch::DesktopEntry {
            id: "files".into(),
            class: ClassPattern::exact("Files"),
        };
        let mut spaces = vec![space(vec![
            files_launch.clone(),
            files_launch,
            browser("https://a/"),
            browser("https://b/"),
        ])];
        let (_, mut lanes) = sort(starts(&spaces));
        assert_eq!(lanes.len(), 2);

        let now = Instant::now();
        assert_eq!(start_next(&mut lanes[0], now), (0, 0));
        assert_eq!(start_next(&mut lanes[1], now), (0, 2));

        // First Files window arrives with token -> claims (0, 0).
        let tok0 = spaces[0].slots[0].token.clone();
        let w1 = opened("0x1", &lanes[0], Some(&tok0));
        assert_eq!(
            match_window(&w1, &spaces, &mut lanes, now),
            Matched::Place((0, 0))
        );
        spaces[0].slots[0].address = Some("0x1".into());

        // Second Files window from the same start carries the SAME token (now
        // already claimed) -> falls back to lane and claims identical queued (0, 1)!
        let w2 = opened("0x2", &lanes[0], Some(&tok0));
        assert_eq!(
            match_window(&w2, &spaces, &mut lanes, now),
            Matched::Place((0, 1))
        );
        spaces[0].slots[1].address = Some("0x2".into());
        assert!(lanes[0].queued.is_empty());

        // Third extra Files window has no remaining identical place -> Unmatched (safety net).
        let w3 = opened("0x3", &lanes[0], None);
        assert_eq!(
            match_window(&w3, &spaces, &mut lanes, now),
            Matched::Unmatched
        );

        // Browser A opens without token (running instance) -> fills in-flight (0, 2).
        let b1 = opened("0x4", &lanes[1], None);
        assert_eq!(
            match_window(&b1, &spaces, &mut lanes, now),
            Matched::Place((0, 2))
        );
        spaces[0].slots[2].address = Some("0x4".into());

        // Extra browser window must NOT steal Browser B (different URLs -> Launch !=).
        let b_extra = opened("0x5", &lanes[1], None);
        assert_eq!(
            match_window(&b_extra, &spaces, &mut lanes, now),
            Matched::Unmatched
        );
        assert_eq!(lanes[1].queued.len(), 1);
    }

    #[test]
    fn an_earlier_starts_late_window_never_takes_the_place_in_flight() {
        let mut spaces = vec![space(vec![
            browser("https://a/"),
            browser("https://b/"),
            browser("https://a/"),
        ])];
        let (_, mut lanes) = sort(starts(&spaces));
        let now = Instant::now();

        // A's window opens and claims its place; nothing queued is
        // identical to it but (0, 2), so the lane moves on once settled.
        assert_eq!(start_next(&mut lanes[0], now), (0, 0));
        let tok_a = spaces[0].slots[0].token.clone();
        let a = opened("0x1", &lanes[0], Some(&tok_a));
        assert_eq!(
            match_window(&a, &spaces, &mut lanes, now),
            Matched::Place((0, 0))
        );
        spaces[0].slots[0].address = Some("0x1".into());
        lanes[0].in_flight = None;
        assert_eq!(start_next(&mut lanes[0], now), (0, 1));

        // A opens a second window late, while B is in flight: it takes the
        // place identical to A's, not B's.
        let a_late = opened("0x2", &lanes[0], Some(&tok_a));
        assert_eq!(
            match_window(&a_late, &spaces, &mut lanes, now),
            Matched::Place((0, 2))
        );
        spaces[0].slots[2].address = Some("0x2".into());

        // And a third has nowhere to go, rather than taking B's.
        let a_later = opened("0x3", &lanes[0], Some(&tok_a));
        assert_eq!(
            match_window(&a_later, &spaces, &mut lanes, now),
            Matched::Unmatched
        );
        assert!(!lanes[0].in_flight.as_ref().unwrap().filled);

        // B's own window still finds its place.
        let tok_b = spaces[0].slots[1].token.clone();
        let b = opened("0x4", &lanes[0], Some(&tok_b));
        assert_eq!(
            match_window(&b, &spaces, &mut lanes, now),
            Matched::Place((0, 1))
        );
    }
}
