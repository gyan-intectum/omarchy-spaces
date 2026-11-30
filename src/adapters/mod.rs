//! Adapters: how each kind of window is saved, and opened again after a
//! restart. They're asked in turn (`ADAPTERS`), and the first that takes a
//! window has it: a terminal's, Chromium's, else another app's. A window none
//! takes isn't saved. A browser's adapter also says how its browser notes what
//! its windows hold (`crate::browser::BrowserAdapter`), and is named here
//! alone.

mod app;
mod browser;
pub(crate) mod chromium;
mod terminal;

use std::time::Duration;

use crate::browser::{BrowserAdapter, Browsers};
use crate::config::Config;
use crate::live::{Live, SpaceWindow};
use crate::session::{self, WindowKind};

/// In the order they're asked: the app adapter, which takes any app's windows,
/// last.
pub(crate) static ADAPTERS: &[&dyn Adapter] =
    &[&terminal::TERMINAL, &chromium::CHROMIUM, &app::APP];

/// How a kind of window is saved, and opened again. What isn't said is as an
/// app's windows are: each started again on its own, out of sight, told by
/// its token, else its class, and put in its place in turn.
pub(crate) trait Adapter: Sync {
    /// What to save of a window in a space, if it's this adapter's.
    fn save(&self, window: &SpaceWindow, seen: &Seen) -> Option<WindowKind>;

    /// Whether a window in a space it doesn't `save` is its still, as one its
    /// browser hasn't noted yet, so no other adapter takes it.
    fn claims(&self, _window: &SpaceWindow) -> bool {
        false
    }

    /// How its browser notes what its windows hold, if it's a browser's.
    fn browser(&self) -> Option<&dyn BrowserAdapter> {
        None
    }

    /// Whether a saved window is this adapter's to open.
    fn owns(&self, window: &session::Window) -> bool;

    /// Whether the config has its windows opened again.
    fn wanted(&self, _config: &Config) -> bool {
        true
    }

    /// The desktop entry of the app whose icon a saved window's placeholder
    /// shows, or `None` when it can't be opened.
    fn app(&self, window: &session::Window) -> Option<String>;

    /// What starts a saved window again on its own, in its space `id`.
    /// `space restore` gives what it starts a token to tell its window by.
    fn command(&self, window: &session::Window, config: &Config, id: &str) -> Option<String>;

    /// What it says it is, in a warning.
    fn name(&self, window: &session::Window) -> String;

    /// A saved window's class, as a rule's pattern, to tell it by where its
    /// process may not keep its token: windows of a class start a start at a
    /// time. `None` when its process keeps it, so all such windows start at
    /// once.
    fn pattern(&self, window: &session::Window) -> Option<String>;

    /// How long a start has to open a window, and to open more after it.
    fn timing(&self) -> (Duration, Duration) {
        (Duration::from_secs(10), Duration::from_millis(500))
    }
}

/// What saving a window can go by, as `space watch` has it now.
pub(crate) struct Seen<'a> {
    pub live: &'a Live,
    pub browsers: &'a Browsers,
    /// Every window in a space.
    pub windows: &'a [SpaceWindow],
}

/// The adapter that opens a saved window again, if any does.
pub(crate) fn of(window: &session::Window) -> Option<&'static dyn Adapter> {
    ADAPTERS
        .iter()
        .copied()
        .find(|adapter| adapter.owns(window))
}

/// Whether a window is likely a dialog of another: floating, while a window of
/// its process is tiled. Hyprland doesn't say.
pub(crate) fn looks_like_dialog(window: &SpaceWindow, windows: &[SpaceWindow]) -> bool {
    window.floating
        && windows
            .iter()
            .any(|other| other.place.pid == window.place.pid && !other.floating)
}
