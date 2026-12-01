//! `space restore`: plans every saved window, opens placeholders, starts the
//! lanes, and feeds each window that opens to its place until all are done.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use anyhow::Result;

use crate::browser;
use crate::commands::{fresh_space, session_workspace};
use crate::config::Config;
use crate::desktop;
use crate::hypr::{self, Hypr};
use crate::launch;
use crate::monitors::Blocks;
use crate::name::{self, HOME};
use crate::paths;
use crate::placeholder;
use crate::reserve;
use crate::session;
use crate::shell;
use crate::state;
use crate::terminal;

use super::lanes::{GaveUp, Lanes, Matched, OpenedWindow, Start, Why};
use super::plan::{PlanEnv, Planned, launch_command, plan, window_label};
use super::restoring::Restoring;
use super::strays::bring_out_late;
use super::{HIDDEN, Running};

/// How often to check whether a restored terminal command exited before mapping
/// a window (`RestoreWaitingGuard`).
const POLL: Duration = Duration::from_millis(50);

/// How long to keep the placeholder rule alive after all real windows have
/// settled, so a `qs -p` process that lost the race to fast terminals still
/// lands on `HIDDEN` and gets closed immediately instead of popping up late.
const PLACEHOLDER_DRAIN: Duration = Duration::from_millis(500);

/// `space restore`: the spaces that were up before Hyprland last restarted,
/// with their ids, in new windows arranged as they were, or those of an earlier
/// session kept in `file`. Every space is struck off `session-previous.json`
/// before the first start so nothing can open twice. It takes you back to the
/// space you were in, unless you have started on something else.
pub fn restore(file: Option<PathBuf>, auto: bool) -> Result<()> {
    // A mistake in the config shouldn't cost you your spaces.
    let config = Config::load_or_default();
    if auto && !config.restore.enabled {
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
    // Given back the copies of their windows kept as they were saved, for
    // those started to open them themselves.
    browser::put_back(
        &session.browsers(),
        &session::previous_browsers(&state_dir),
        &entries,
    );
    let plan_env = PlanEnv::live(&entries);
    let has_uwsm_app = plan_env.has_uwsm_app;

    // Plan every window before reserving any space ID, dropping spaces with
    // nothing to launch so they don't take IDs or count as restored.
    let now = state::now();
    let mut spaces: Vec<Restoring> = Vec::new();
    for saved in &session.spaces {
        let mut planned: Vec<Option<Planned>> = Vec::with_capacity(saved.windows.len());
        for window in &saved.windows {
            match plan(window, &plan_env) {
                Ok(p) => planned.push(Some(p)),
                Err(skip) => {
                    eprintln!("space: skipped {}: {skip}", window_label(window));
                    planned.push(None);
                }
            }
        }
        let Some(first_tab) = saved
            .windows
            .iter()
            .zip(&planned)
            .find_map(|(w, p)| p.as_ref().map(|_| w.tab))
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
            planned,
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
    // The class of each window that opened, to tell the pages they go on to
    // show.
    let mut classes: HashMap<String, String> = HashMap::new();
    let mut landed = false;

    // Open translucent icon placeholders for all planned slots from one `qs -p`
    // process so tabs can reveal immediately while slow apps are still starting.
    let placeholder_specs: Vec<placeholder::Spec> = spaces
        .iter()
        .flat_map(|space| {
            space.slots.iter().filter_map(|slot| {
                let planned = slot.planned.as_ref()?;
                Some(placeholder::spec(&slot.token, &planned.app, &planned.icon))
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

    let mut lanes = Lanes::new(&hypr, starts(&spaces, has_uwsm_app));
    let gave_up = lanes.start(Instant::now());
    give_up(
        &hypr,
        &mut spaces,
        &mut opened,
        waiting_placeholders,
        gave_up,
    );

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
        let gave_up = lanes.check(now);
        give_up(
            &hypr,
            &mut spaces,
            &mut opened,
            waiting_placeholders,
            gave_up,
        );
        if !landed && let Some(active) = spaces.iter().find(|s| s.saved.active) {
            landed = go_back(&hypr, &start, &opened, active.back().as_deref(), false)?;
        }

        let work_due = lanes.due();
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
        if lanes.polls() {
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
        if let Some((address, title)) = window_retitled(&event) {
            let page = classes
                .get(&address)
                .and_then(|class| browser::page_title(class, &title));
            if let Some(page) = page
                && let Matched::Place((s, n)) = lanes.retitled(&address, &page)
            {
                spaces[s].finish_slot(&hypr, n, Some(address), &mut opened, waiting_placeholders);
            }
            continue;
        }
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
        classes.insert(address.clone(), class.clone());
        let opened_win = OpenedWindow {
            token: token_of(&hypr, &address),
            page: browser::page_title(&class, &title),
            address,
            workspace,
        };
        if let Matched::Place((s, n)) = lanes.match_window(&opened_win, Instant::now()) {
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
    drop(lanes);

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
    session::forget_previous_browsers(&state_dir)?;
    let count = spaces.len();
    let plural = if count == 1 { "" } else { "s" };
    println!("Restored {count} space{plural}");
    Ok(())
}

/// Every planned window, to start: the matching engine is handed its shell
/// command whole, so it never needs to know how one is put together.
fn starts(spaces: &[Restoring], has_uwsm_app: bool) -> Vec<Start> {
    let mut starts = Vec::new();
    for (s, space) in spaces.iter().enumerate() {
        for (n, slot) in space.slots.iter().enumerate() {
            let Some(planned) = &slot.planned else {
                continue;
            };
            starts.push(Start {
                place: (s, n),
                command: launch_command(&planned.launch, &space.id, &slot.token, has_uwsm_app),
                launch: planned.launch.clone(),
                token: slot.token.clone(),
            });
        }
    }
    starts
}

/// Gives up on the places the matching engine couldn't fill, saying so for
/// those that had their time.
fn give_up(
    hypr: &Hypr,
    spaces: &mut [Restoring],
    opened: &mut HashSet<String>,
    with_placeholders: bool,
    gave_up: Vec<GaveUp>,
) {
    for GaveUp { place: (s, n), why } in gave_up {
        if why == Why::TimedOut {
            let workspace = session_workspace(&spaces[s].id, spaces[s].saved.windows[n].tab);
            let label = spaces[s].slots[n]
                .planned
                .as_ref()
                .map_or("window", |p| p.label.as_str());
            eprintln!("space: warning: {label} didn't open a window on {workspace} in time");
        }
        spaces[s].finish_slot(hypr, n, None, opened, with_placeholders);
    }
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

/// The token the process of the window at `address` was given, if any.
pub(super) fn token_of(hypr: &Hypr, address: &str) -> Option<String> {
    let clients = hypr.clients().ok()?;
    let client = clients.iter().find(|c| c.address == address)?;
    terminal::given(u32::try_from(client.pid).ok()?, shell::RESTORE)
}

/// The address, workspace, class and title of a window that an event says
/// opened.
pub(super) fn window_opened(event: &str) -> Option<(String, String, String, String)> {
    let mut fields = event.strip_prefix("openwindow>>")?.splitn(4, ',');
    let address = format!("0x{}", fields.next()?.trim_start_matches("0x"));
    let on = fields.next()?.to_string();
    let class = fields.next()?.to_string();
    let title = fields.next().unwrap_or_default().to_string();
    Some((address, on, class, title))
}

/// The address and new title of a window that an event says was retitled.
fn window_retitled(event: &str) -> Option<(String, String)> {
    let (address, title) = event.strip_prefix("windowtitlev2>>")?.split_once(',')?;
    let address = format!("0x{}", address.trim_start_matches("0x"));
    Some((address, title.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_a_retitled_window() {
        assert_eq!(
            window_retitled("windowtitlev2>>55a4,Inbox, 2 — Mozilla Firefox"),
            Some(("0x55a4".into(), "Inbox, 2 — Mozilla Firefox".into()))
        );
        assert_eq!(window_retitled("windowtitle>>55a4"), None);
    }
}
