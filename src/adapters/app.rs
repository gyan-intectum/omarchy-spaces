//! Any other app's windows: saved by the desktop entry their class names, and
//! opened again by starting the app as the launcher would, once for each.

use super::{Adapter, Seen, looks_like_dialog};
use crate::config::Config;
use crate::desktop;
use crate::launch;
use crate::live::SpaceWindow;
use crate::session::{self, WindowKind};

pub(super) static APP: App = App;

pub(super) struct App;

impl Adapter for App {
    fn save(&self, window: &SpaceWindow, seen: &Seen) -> Option<WindowKind> {
        if looks_like_dialog(window, seen.windows) {
            return None;
        }
        let entry = desktop::of_class(&window.class)?;
        Some(WindowKind::App(session::App {
            entry,
            class: window.class.clone(),
        }))
    }

    fn owns(&self, window: &session::Window) -> bool {
        window.app().is_some()
    }

    fn wanted(&self, config: &Config) -> bool {
        config.restore.apps
    }

    fn app(&self, window: &session::Window) -> Option<String> {
        let app = window.app()?;
        desktop::command(&app.entry).map(|_| app.entry.clone())
    }

    fn command(&self, window: &session::Window, _config: &Config, _id: &str) -> Option<String> {
        let command = desktop::command(&window.app()?.entry)?;
        Some(format!("{} {command}", launch::app_launcher()))
    }

    fn name(&self, window: &session::Window) -> String {
        window.app().map(|a| a.entry.clone()).unwrap_or_default()
    }

    fn pattern(&self, window: &session::Window) -> Option<String> {
        let class = &window.app()?.class;
        Some(format!("^{}$", regex_escape(class)))
    }
}

/// `text` for a regular expression, matching only itself.
fn regex_escape(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for c in text.chars() {
        if "\\.^$|?*+()[]{}".contains(c) {
            escaped.push('\\');
        }
        escaped.push(c);
    }
    escaped
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escapes_a_class_for_a_rule() {
        assert_eq!(
            regex_escape("md.obsidian.Obsidian"),
            "md\\.obsidian\\.Obsidian"
        );
        assert_eq!(regex_escape("a+b(c)"), "a\\+b\\(c\\)");
    }
}
