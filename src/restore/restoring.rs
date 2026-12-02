//! A space being restored: its saved places and what fills them, revealing
//! each tab whole once its windows (or their placeholders) are there, and
//! arranging it in one animation-free script.

use std::collections::{BTreeSet, HashMap, HashSet};

use anyhow::Result;

use crate::commands::{live_selector, remember, session_selector, session_workspace};
use crate::hypr::{self, Hypr};
use crate::layout::{self, Rect};
use crate::monitors::Blocks;
use crate::paths;
use crate::reserve;
use crate::session;
use crate::spaces::Store;

use super::HIDDEN;
use super::plan::Planned;

pub(super) struct Slot {
    pub(super) planned: Option<Planned>,
    pub(super) token: String,
    pub(super) address: Option<String>,
    pub(super) placeholder: Option<String>,
    pub(super) pending: bool,
}

impl Slot {
    /// The window currently representing this slot on screen: its real window,
    /// or its placeholder until the real window arrives.
    pub(super) fn shown(&self) -> Option<&str> {
        self.address.as_deref().or(self.placeholder.as_deref())
    }
}

/// A space being restored.
pub(super) struct Restoring {
    pub(super) saved: session::Space,
    pub(super) id: String,
    /// Tab keys already revealed onto their workspaces.
    pub(super) shown_tabs: HashSet<u8>,
    /// The workspace reserved by `fresh_space` (for releasing if nothing opens).
    pub(super) reserved_tab: u8,
    pub(super) slots: Vec<Slot>,
    /// Its place in the sidebar, unless it kept one from before the restart.
    pub(super) order: u64,
    /// When the restore started: a place given since is the watcher's.
    pub(super) since: u64,
}

impl Restoring {
    pub(super) fn new(
        saved: session::Space,
        id: String,
        reserved_tab: u8,
        planned: Vec<Option<Planned>>,
        order: u64,
        since: u64,
    ) -> Self {
        let pid = std::process::id();
        let slots = planned
            .into_iter()
            .enumerate()
            .map(|(n, planned)| Slot {
                pending: planned.is_some(),
                planned,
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

    pub(super) fn unclaimed_by_token(&self, token: &str) -> Option<usize> {
        self.slots
            .iter()
            .position(|slot| slot.address.is_none() && slot.token == token)
    }

    pub(super) fn slot_by_token(&self, token: &str) -> Option<usize> {
        self.slots.iter().position(|slot| slot.token == token)
    }

    pub(super) fn tab_ready(&self, key: u8, with_placeholders: bool) -> bool {
        !self.saved.windows.iter().zip(&self.slots).any(|(w, slot)| {
            w.tab == key && slot.pending && (!with_placeholders || slot.shown().is_none())
        })
    }

    pub(super) fn tabs(&self) -> BTreeSet<u8> {
        self.saved.windows.iter().map(|w| w.tab).collect()
    }

    /// The tab you were on.
    pub(super) fn back(&self) -> Option<String> {
        let first = self
            .saved
            .windows
            .iter()
            .zip(&self.slots)
            .find_map(|(w, s)| s.planned.as_ref().map(|_| w.tab))
            .or_else(|| self.saved.windows.first().map(|w| w.tab))?;
        Some(session_selector(
            &[],
            &self.id,
            self.saved.last.unwrap_or(first),
        ))
    }

    pub(super) fn addresses(&self) -> Vec<Option<String>> {
        self.slots.iter().map(|slot| slot.address.clone()).collect()
    }

    pub(super) fn shown_addresses(&self) -> Vec<Option<String>> {
        self.slots
            .iter()
            .map(|slot| slot.shown().map(str::to_string))
            .collect()
    }

    /// Accepts a placeholder window for slot `n`, or closes it immediately if
    /// the real window already arrived or the tab has already been revealed.
    pub(super) fn placeholder_opened(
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
    pub(super) fn finish_slot(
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
    pub(super) fn reveal_tab(&mut self, hypr: &Hypr, key: u8) {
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
    pub(super) fn prune_closed(&mut self, hypr: &Hypr) {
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
    pub(super) fn arrange(&self, hypr: &Hypr, key: u8, remove: &[String]) {
        let shown = self.shown_addresses();
        let real = self.addresses();
        if let Err(e) = arrange(hypr, &self.id, key, &self.saved, &shown, &real, remove) {
            eprintln!("space: warning: {e:#}");
        }
    }

    /// Notes opened windows for `watch`, remapping layout indices to only the
    /// windows that actually opened.
    pub(super) fn note_restored(&self, hypr: &Hypr) -> Result<()> {
        let mut restored = self.saved.clone();
        let mut kept = Vec::new();
        let mut remap = HashMap::new();
        for (i, (mut window, slot)) in restored.windows.into_iter().zip(&self.slots).enumerate() {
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
    pub(super) fn describe(&self) -> Result<()> {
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

/// Arranges a restored tab's windows as they were, moving any `remove`d
/// placeholders back to `HIDDEN` and any window not yet on the tab onto it in
/// the same animation-free script. Only real windows (`real`) are scheduled to
/// re-enable animations.
pub(super) fn arrange(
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
        animate: animate.clone(),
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
    tab.refresh = animate
        .into_iter()
        .filter(|a| !tab.floating.contains_key(a) && !tab.fullscreen.contains_key(a))
        .collect();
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
