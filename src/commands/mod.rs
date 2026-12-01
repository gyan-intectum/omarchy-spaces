//! The commands. None of them keeps state about windows: each asks Hyprland
//! where things are, then dispatches. What Hyprland can't hold about a space,
//! its name and the terminal it follows, is in the store (`spaces.rs`).

pub mod browser;
pub mod space;
pub mod status;
pub mod tab;
pub mod window;

pub use crate::restore::restore;
pub use browser::open_browser;
pub use space::{
    NewOptions, close, current, go, go_nth, icon, ls, meta_get, meta_rm, meta_set, new, rename,
    reorder, step,
};
pub use status::{StatusTarget, status_clear, status_set};
pub use tab::{
    NewTabOptions, Target, close_tab, go_to_named_tab, go_to_tab, new_tab_cmd, rename_tab,
    renumber, reorder_tab, send_tab,
};
pub use window::{go_to_window, list_windows, send_window, window_to_tab};

use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::Serialize;

use crate::context;
use crate::hypr::{self, Hypr};
use crate::launch;
use crate::live;
use crate::name::{self, HOME};
use crate::paths;
use crate::reserve;
use crate::shell;
use crate::spaces::Store;
use crate::state::{self, Last};
use crate::terminal;

/// How long a new space or tab waits for its terminal before going there
/// anyway, where the terminal then shows up when it can.
const OPEN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);

/// Which space `space window send` and `space tab send` send to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SpaceTarget {
    /// What it's called, or its id; `home` for the plain workspaces.
    Named(String),
    Next,
    Prev,
}

impl SpaceTarget {
    pub fn of(raw: &str) -> Self {
        match raw {
            "next" => SpaceTarget::Next,
            "prev" => SpaceTarget::Prev,
            _ => SpaceTarget::Named(raw.to_string()),
        }
    }
}

/// Options for `space terminal`.
#[derive(Debug, Default)]
pub struct TerminalOptions {
    pub space: Option<String>,
    pub beside: Option<String>,
    pub silent: bool,
    pub json: bool,
    pub exec: bool,
    pub command: Vec<String>,
}

#[derive(Debug, Serialize)]
struct CreatedTerminal {
    version: u32,
    space: String,
    tab: Option<String>,
    dir: PathBuf,
    window: Option<String>,
}

/// `space terminal [-s <space> | --beside <window>] [--silent] [--json] [--exec] [-- <cmd...>]`:
/// opens a terminal in the folder you are in, the target space's, or beside an
/// existing window on its tab.
pub fn open_terminal(opts: TerminalOptions) -> Result<()> {
    if opts.exec && opts.command.is_empty() {
        bail!("--exec requires a command after --");
    }
    let encoded_run = if opts.command.is_empty() {
        None
    } else {
        Some(shell::encode_run(&opts.command)?)
    };

    if opts.beside.is_none() && !opts.silent && !opts.json {
        let (dir, space_id) = match Hypr::from_env() {
            Ok(hypr) => match opts.space {
                Some(target) => {
                    let (rows, _) = live::load_rows(Some(&hypr))?;
                    let id = live::resolve(&rows, &target)?;
                    let dir = live::space_folder(&hypr, &id)?;
                    (dir, Some(id))
                }
                None => live::caller_folder(&hypr)?,
            },
            Err(e) if opts.space.is_some() => return Err(e),
            Err(_) => (paths::home(), None),
        };
        let dir = terminal::launch_dir(Some(&dir), opts.exec);
        let mut env: Vec<(&str, &str)> = Vec::new();
        if let Some(id) = space_id.as_deref() {
            env.push((context::SPACE_ID_ENV, id));
        }
        let command = match encoded_run.as_deref() {
            Some(encoded) => {
                env.push((shell::RUN, encoded));
                if opts.exec {
                    launch::exec_terminal()
                } else {
                    launch::in_shell_terminal()
                }
            }
            None => launch::terminal(),
        };
        return terminal::launch_env(&command, &dir, &env);
    }

    let hypr = Hypr::from_env()?;
    let active = hypr.active_workspace()?;
    let here = name::locate(active.id, &active.name);

    let (space_id, tab_key, workspace, dir, focus_before) =
        if let Some(beside) = opts.beside.as_deref() {
            let clients = hypr.clients()?;
            let Some(client) = clients
                .iter()
                .find(|c| c.address.eq_ignore_ascii_case(beside))
            else {
                bail!("no window '{beside}'");
            };
            if client.workspace.name.is_empty() || client.workspace.name.starts_with("special:") {
                bail!("window '{}' isn't on a space tab", client.address);
            }
            let loc = name::locate(client.workspace.id, &client.workspace.name);
            let space_id = loc.space().to_string();
            let tab_key = loc.key();
            let workspace = client.workspace.name.clone();
            let window_dir = terminal::places(&clients)
                .get(&client.address)
                .and_then(|place| terminal::shell_folder(*place))
                .map(|folder| folder.path().to_path_buf())
                .filter(|dir| dir.is_dir());
            let dir = match window_dir {
                Some(dir) => dir,
                None if space_id != HOME => live::space_folder(&hypr, &space_id)?,
                None => live::here_folder(&hypr)?,
            };
            let focus_before =
                (!opts.silent && workspace == active.name).then(|| client.address.clone());
            (space_id, tab_key, workspace, dir, focus_before)
        } else if let Some(target) = opts.space.as_deref() {
            let (rows, _) = live::load_rows(Some(&hypr))?;
            let space_id = live::resolve(&rows, target)?;
            let dir = live::space_folder(&hypr, &space_id)?;
            let (tab_key, workspace) = if here.space() == space_id {
                (here.key(), active.name.clone())
            } else {
                let last = Last::load(&paths::state_dir())?;
                let key = space::landing_tab(&hypr, &last, &active, &space_id)?;
                (Some(key), session_workspace(&space_id, key))
            };
            (space_id, tab_key, workspace, dir, None)
        } else {
            let (snapshot, live) = live::inspect(&hypr)?;
            if let Some(caller) = context::resolve(&snapshot, Some(&live)) {
                let dir = match caller.window.as_deref().and_then(|window| {
                    live.terminals
                        .get(&caller.space)
                        .and_then(|list| list.iter().find(|t| t.address == window))
                        .and_then(|t| t.shell.launch_folder())
                        .map(Path::to_path_buf)
                }) {
                    Some(dir) => dir,
                    None => live::space_folder(&hypr, &caller.space)?,
                };
                let (tab_key, workspace) = if let Some(key) = caller.tab_key {
                    (Some(key), session_workspace(&caller.space, key))
                } else if here.space() == caller.space {
                    (here.key(), active.name.clone())
                } else {
                    let last = Last::load(&paths::state_dir())?;
                    let key = space::landing_tab(&hypr, &last, &active, &caller.space)?;
                    (Some(key), session_workspace(&caller.space, key))
                };
                (caller.space, tab_key, workspace, dir, None)
            } else {
                let dir = live::here_folder(&hypr)?;
                (
                    here.space().to_string(),
                    here.key(),
                    active.name.clone(),
                    dir,
                    None,
                )
            }
        };

    let dir = terminal::launch_dir(Some(&dir), opts.exec);
    if let Some(addr) = focus_before {
        let _ = hypr.dispatch(&hypr::focus_window(&addr));
    }
    let env = [(context::SPACE_ID_ENV, space_id.as_str())];
    let window = open_terminal_then(
        &hypr,
        &dir,
        &workspace,
        &env,
        &opts.command,
        opts.exec,
        || {
            if opts.silent || workspace == active.name {
                return Ok(());
            }
            if here.space() != space_id
                && let Some(left_at) = here.key()
            {
                remember(here.space(), left_at);
            }
            if let Some(key) = tab_key {
                focus(&hypr, &space_id, key)?;
                remember(&space_id, key);
                Ok(())
            } else {
                let on = hypr::selector_for(&hypr.workspaces().unwrap_or_default(), &workspace);
                hypr.dispatch(&hypr::focus_workspace(&on))
            }
        },
    )?;

    if opts.json {
        let mut out = std::io::stdout().lock();
        serde_json::to_writer_pretty(
            &mut out,
            &CreatedTerminal {
                version: 1,
                tab: tab_key.map(|key| name::tab_id(&space_id, key)),
                space: space_id,
                dir,
                window,
            },
        )?;
        writeln!(out)?;
    }
    Ok(())
}

/// Resolves an optional space argument: explicit target, else the caller's
/// space (from `/proc` or `SPACE_ID`), else the focused space.
pub(super) fn target_space(
    target: Option<String>,
    rows: &[live::Row],
    seen: Option<&live::Seen>,
) -> Result<String> {
    if let Some(target) = target {
        return live::resolve(rows, &target);
    }
    if let Some((snapshot, live)) = seen
        && let Some(caller) = context::resolve(snapshot, Some(live))
    {
        return Ok(caller.space);
    }
    Ok(rows
        .iter()
        .find(|r| r.active)
        .map(|r| r.id.clone())
        .unwrap_or_else(|| HOME.to_string()))
}

/// Canonicalizes a directory argument and verifies it exists and is a folder.
pub(super) fn resolve_dir(dir: PathBuf) -> Result<PathBuf> {
    let cwd = std::env::current_dir().context("can't read the current folder")?;
    let dir = cwd.join(dir);
    let dir =
        std::fs::canonicalize(&dir).with_context(|| format!("no folder {}", paths::tilde(&dir)))?;
    if !dir.is_dir() {
        bail!("{} is not a folder", paths::tilde(&dir));
    }
    Ok(dir)
}

/// An id for a new space whose first terminal opens on tab `key`, reserved
/// until that terminal is up: the one it `had`, if it's being restored.
pub(crate) fn fresh_space(hypr: &Hypr, key: u8, had: Option<&str>) -> Result<String> {
    let (id, _) = reserve::reserve(&paths::reserved_dir(), |reserved| {
        let mut taken = live::snapshot(hypr)?.spaces();
        taken.extend(reserved.iter().map(|(space, _)| space.clone()));
        let mut store = Store::lock(&paths::state_dir())?;
        let id = match had.filter(|had| store.claim_id(had, &taken)) {
            Some(had) => had.to_string(),
            None => store.fresh_id(&taken),
        };
        store.save()?;
        Ok((id, key))
    })?;
    Ok(id)
}

/// The command from `[new_space]` or `[new_tab]` to open a new space or tab
/// with, in place of the terminal. A command of your own (`-- <cmd...>`, so
/// `--exec` too) wins over it, and so does `--silent`: a tab with no window
/// yet only lasts while you are on it, so it has to be gone to.
pub(super) fn opens_with(
    configured: Option<String>,
    given: &[String],
    silent: bool,
) -> Option<String> {
    configured.filter(|_| given.is_empty() && !silent)
}

/// Runs what a new space or tab opens with, in the space's folder with
/// `SPACE_ID`, `SPACE_DIR` (the folder it opens in) and `SPACE_TAB` set. An
/// empty command opens nothing: it is for an empty space or tab.
///
/// You are on `workspace` by now, so it is live and saved. Hyprland runs the
/// command, with an exec rule that places the windows it starts itself on
/// `workspace`, even if you leave at once, and it is the command's parent, so
/// nothing waits for its output. The rule leaves their animations be: nothing
/// waits for them to turn them back on, as `open_terminal_then` does. Without
/// exec rules, it is run on its own, and its windows open where you are.
pub(super) fn run_on_new(
    hypr: &Hypr,
    command: &str,
    dir: &Path,
    workspace: &str,
    space: &str,
    tab: &str,
) -> Result<()> {
    if command.trim().is_empty() {
        return Ok(());
    }
    let here = dir.to_string_lossy();
    let env = [
        (context::SPACE_ID_ENV, space),
        (context::SPACE_DIR_ENV, here.as_ref()),
        (context::SPACE_TAB_ENV, tab),
    ];
    // A shell of its own, so that a `&` in the command doesn't leave the
    // folder and the variables behind.
    let run = terminal::command_in(
        &format!("exec sh -c {}", terminal::shell_quote(command)),
        dir,
        &env,
    );
    let on = hypr::selector_for(&hypr.workspaces().unwrap_or_default(), workspace);
    if hypr
        .dispatch(&hypr::exec_animated_on(&run, &format!("{on} silent")))
        .is_err()
    {
        terminal::launch_env(command, dir, &env)?;
    }
    Ok(())
}

/// Opens a terminal in `dir` on `workspace` (a space's tab) while you stay
/// where you are, then goes there with `arrive` once its window is up, so you
/// never see the tab empty. Hyprland places it by an exec rule, which follows
/// the process it starts down to the terminal. The rule also skips its
/// pop-in, which would otherwise still be fading it in from nothing as you
/// arrive; once you're there it animates like any other window. The tab,
/// if reserved, is released once its window is up.
pub(super) fn open_terminal_then(
    hypr: &Hypr,
    dir: &Path,
    workspace: &str,
    env: &[(&str, &str)],
    run: &[String],
    exec: bool,
    arrive: impl FnOnce() -> Result<()>,
) -> Result<Option<String>> {
    if exec && run.is_empty() {
        bail!("--exec requires a command after --");
    }
    let encoded_run = if run.is_empty() {
        None
    } else {
        Some(shell::encode_run(run)?)
    };
    let dir = terminal::launch_dir(Some(dir), exec);
    let mut full_env = env.to_vec();
    let launcher = match encoded_run.as_deref() {
        Some(encoded) => {
            full_env.push((shell::RUN, encoded));
            if exec {
                launch::exec_terminal()
            } else {
                launch::in_shell_terminal()
            }
        }
        None => launch::terminal(),
    };
    let events = hypr.events().ok();
    let command = terminal::command_in(&launcher, &dir, &full_env);
    let on = hypr::selector_for(&hypr.workspaces().unwrap_or_default(), workspace);
    let placed = hypr
        .dispatch(&hypr::exec_on(&command, &format!("{on} silent")))
        .is_ok();
    let window = match (placed, events) {
        (true, Some(events)) => wait_for_window(&events, workspace, OPEN_TIMEOUT, |_| true),
        (true, None) => None,
        (false, _) => {
            terminal::launch_env(&launcher, &dir, &full_env)?;
            None
        }
    };
    if window.is_some() {
        reserve::release(&paths::reserved_dir(), workspace);
    }
    arrive()?;
    if let Some(address) = &window
        && let Err(e) = hypr.dispatch(&hypr::animate_again(address))
    {
        eprintln!("space: warning: {e:#}");
    }
    Ok(window)
}

/// Waits until a window that `ours` accepts by its address opens on
/// `workspace` (Hyprland's `openwindow` event: address, workspace, class,
/// title) and returns its address, or `None` once `timeout` passes.
pub(crate) fn wait_for_window(
    events: &std::sync::mpsc::Receiver<String>,
    workspace: &str,
    timeout: std::time::Duration,
    ours: impl Fn(&str) -> bool,
) -> Option<String> {
    wait_for_window_or_abort(events, workspace, timeout, ours, || false)
}

/// Like `wait_for_window`, stopping early when `abort` returns `true`
/// (checked periodically while waiting for Hyprland events).
pub(crate) fn wait_for_window_or_abort(
    events: &std::sync::mpsc::Receiver<String>,
    workspace: &str,
    timeout: std::time::Duration,
    ours: impl Fn(&str) -> bool,
    abort: impl Fn() -> bool,
) -> Option<String> {
    const POLL: std::time::Duration = std::time::Duration::from_millis(50);
    let deadline = std::time::Instant::now() + timeout;
    while let Some(left) = deadline.checked_duration_since(std::time::Instant::now()) {
        if abort() {
            return None;
        }
        match events.recv_timeout(left.min(POLL)) {
            Ok(event) => {
                if let Some(data) = event.strip_prefix("openwindow>>") {
                    let mut fields = data.split(',');
                    if let (Some(address), Some(on)) = (fields.next(), fields.next())
                        && on == workspace
                    {
                        let address = format!("0x{}", address.trim_start_matches("0x"));
                        if ours(&address) {
                            return Some(address);
                        }
                    }
                }
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return None,
        }
    }
    None
}

/// Waits for any other step to the next or previous space or tab to finish,
/// until it's dropped. Each is from where you are, so two keypresses handled
/// at once would both go from the same place, and one be lost.
pub(super) fn take_turn() -> Result<std::fs::File> {
    state::lock(&paths::state_dir(), ".step.lock")
}

/// Held by the commands that can end a tab while they run, until it's
/// dropped. `space renumber`, which Hyprland runs as a tab ends, waits for
/// it, so whatever they note about the tabs, by their numbers, is renumbered
/// along with them rather than after.
pub(super) fn hold_tabs() -> Result<std::fs::File> {
    state::lock(&paths::state_dir(), ".tabs.lock")
}

/// `order` with `item` taken out and put back at `index`, or last.
pub(super) fn moved<T: PartialEq>(mut order: Vec<T>, item: T, index: usize) -> Vec<T> {
    order.retain(|other| *other != item);
    let index = index.min(order.len());
    order.insert(index, item);
    order
}

/// Focuses a space's tab. In `home`, that is Omarchy's own workspace on the
/// focused monitor, or the plain workspace outside Omarchy.
pub(super) fn focus(hypr: &Hypr, space: &str, key: u8) -> Result<()> {
    focus_with(hypr, space, key, false)
}

/// Like `focus`, leaving the pointer where it is when `no_warp`.
pub(super) fn focus_with(hypr: &Hypr, space: &str, key: u8, no_warp: bool) -> Result<()> {
    let dispatch = |expression: &str| {
        if no_warp {
            hypr.dispatch_no_warp(expression)
        } else {
            hypr.dispatch(expression)
        }
    };
    if space == HOME {
        dispatch(&format!("o.workspaces.focus({})", name::slot_of(key)))
            .or_else(|_| dispatch(&hypr::focus_workspace(&key.to_string())))
    } else {
        let selector = selector(&hypr.workspaces()?, space, key);
        dispatch(&hypr::focus_workspace(&selector))
    }
}

/// `key`, or, if it'd be a new tab whose number is a renamed tab's address, so
/// that going to it would find that tab, the next free one in its block:
/// `space renumber` numbers it as the next tab.
pub(super) fn fresh_key(workspaces: &[hypr::Workspace], space: &str, key: u8) -> u8 {
    if space == HOME {
        return key;
    }
    let usable = |key: u8| {
        let name = name::workspace_name(space, key);
        workspaces.iter().any(|ws| ws.name == name) || hypr::name_is_free(workspaces, &name)
    };
    let block = name::block_of(key);
    (key..=u8::MAX)
        .take_while(|next| name::block_of(*next) == block)
        .find(|next| usable(*next))
        .unwrap_or(key)
}

/// Hyprland's selector for a space's tab, found by its name as `workspaces`
/// have it now (see `hypr::selector_for`). It's also how a tab that isn't
/// there yet is made, so it skips a number that's a renamed tab's address
/// (`fresh_key`): every command that goes to a tab or puts a window on one
/// does so by this.
pub(super) fn selector(workspaces: &[hypr::Workspace], space: &str, key: u8) -> String {
    let key = fresh_key(workspaces, space, key);
    hypr::selector_for(workspaces, &name::workspace_name(space, key))
}

/// Hyprland's selector for a tab, as a session has it.
pub(crate) fn session_selector(workspaces: &[hypr::Workspace], space: &str, tab: u8) -> String {
    hypr::selector_for(workspaces, &session_workspace(space, tab))
}

/// `session_selector`, by the workspaces Hyprland has now.
pub(crate) fn live_selector(hypr: &Hypr, space: &str, tab: u8) -> String {
    session_selector(&hypr.workspaces().unwrap_or_default(), space, tab)
}

/// Hyprland's name for a tab, as a session has it.
pub(crate) fn session_workspace(space: &str, tab: u8) -> String {
    if space == HOME {
        tab.to_string()
    } else {
        name::workspace_name(space, tab)
    }
}

/// Records the tab the active space is on. Failing to is only a warning: the
/// switch itself has happened.
pub(crate) fn remember(space: &str, key: u8) {
    if let Err(e) = Last::update(&paths::state_dir(), |last| last.set(space, key)) {
        eprintln!("space: warning: {e:#}");
    }
}

/// Forgets where a space was left, as it's gone.
pub(super) fn forget(space: &str) {
    if let Err(e) = Last::update(&paths::state_dir(), |last| last.remove(space)) {
        eprintln!("space: warning: {e:#}");
    }
}
