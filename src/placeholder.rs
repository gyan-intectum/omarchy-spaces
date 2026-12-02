//! Quickshell placeholder windows shown while `space restore` opens slow
//! windows: one `qs -p` process opens a translucent window with each app's
//! icon, so tabs can reveal immediately in their final layout and swap real
//! windows in without shifting tiles.

use std::time::Duration;

use anyhow::Result;
use serde::Serialize;

use crate::hypr::{self, Hypr};
use crate::launch;
use crate::paths;
use crate::terminal;

/// Embedded Quickshell script that opens one window per planned slot.
const QML: &str = include_str!("placeholder.qml");

/// Hyprland class of Quickshell windows.
pub const CLASS: &str = "org.quickshell";

/// Prefix of every placeholder window's title (`<prefix><slot-token>`).
pub const TITLE_PREFIX: &str = "omarchy-spaces placeholder ";

/// Hyprland rule name for steering newly spawned placeholder windows onto the
/// hidden workspace. Uses `omarchy-spaces-restore-` so `space watch` disables
/// it automatically if `space restore` is killed mid-run.
pub const RULE_NAME: &str = "omarchy-spaces-restore-placeholders";

/// How long to wait for placeholders to open before revealing tabs without
/// them.
pub const TIMEOUT: Duration = Duration::from_secs(10);

/// One placeholder entry passed to `placeholder.qml` via `SPACES_PLACEHOLDERS`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Spec {
    pub title: String,
    pub app: String,
    pub icon: String,
}

/// The window title for the placeholder belonging to `token`.
pub fn title(token: &str) -> String {
    format!("{TITLE_PREFIX}{token}")
}

/// The slot token encoded in a placeholder window's title, if it is one.
pub fn token_of_title(window_title: &str) -> Option<&str> {
    window_title.strip_prefix(TITLE_PREFIX)
}

/// Whether a window, by its class and title, is a restore placeholder.
pub fn is_placeholder(class: &str, window_title: &str) -> bool {
    class == CLASS && window_title.starts_with(TITLE_PREFIX)
}

/// Builds the placeholder specification for one planned window slot.
pub fn spec(token: &str, app: &str, icon: &str) -> Spec {
    Spec {
        title: title(token),
        app: app.to_string(),
        icon: icon.to_string(),
    }
}

/// Temporary Hyprland window rule placing newly spawned Quickshell windows on
/// `workspace` silently. Can be disabled as soon as all placeholders have
/// opened, and always disables on drop.
pub struct Rule<'a> {
    hypr: &'a Hypr,
    on: String,
    enabled: bool,
}

impl<'a> Rule<'a> {
    pub fn enable(hypr: &'a Hypr, workspace: &str) -> Self {
        let on = format!("{workspace} silent");
        let mut rule = Self {
            hypr,
            on,
            enabled: false,
        };
        let script = hypr::open_class_on(RULE_NAME, r"^org\.quickshell$", &rule.on, true);
        if let Err(e) = hypr.eval(&script) {
            eprintln!("space: warning: {e:#}");
        } else {
            rule.enabled = true;
        }
        rule
    }

    pub fn disable(&mut self) {
        if !self.enabled {
            return;
        }
        self.enabled = false;
        let script = hypr::open_class_on(RULE_NAME, r"^org\.quickshell$", &self.on, false);
        if let Err(e) = self.hypr.eval(&script) {
            eprintln!("space: warning: {e:#}");
        }
    }
}

impl Drop for Rule<'_> {
    fn drop(&mut self) {
        self.disable();
    }
}

/// Opens all planned placeholders out of sight on `workspace` from a single
/// `qs -p` process.
pub fn open(hypr: &Hypr, workspace: &str, specs: &[Spec]) -> Result<()> {
    let file = paths::runtime_dir().join("placeholder.qml");
    std::fs::create_dir_all(paths::runtime_dir())?;
    std::fs::write(&file, QML)?;
    let command = format!(
        "{} qs -p {}",
        launch::app_launcher(),
        terminal::shell_quote(&file.to_string_lossy())
    );
    let json = serde_json::to_string(specs)?;
    let env = [("SPACES_PLACEHOLDERS", json.as_str())];
    let command = terminal::command_in(&command, &paths::home(), &env);
    hypr.dispatch(&hypr::exec_on(&command, &format!("{workspace} silent")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identifies_placeholder_windows_and_tokens() {
        let t = title("42-s1-3");
        assert!(is_placeholder("org.quickshell", &t));
        assert!(!is_placeholder("kitty", &t));
        assert!(!is_placeholder("org.quickshell", "other popup"));
        assert_eq!(token_of_title(&t), Some("42-s1-3"));
        assert_eq!(token_of_title("other"), None);
    }

    #[test]
    fn builds_placeholder_spec() {
        assert_eq!(
            spec("1-s1-3", "files", "system-file-manager"),
            Spec {
                title: "omarchy-spaces placeholder 1-s1-3".into(),
                app: "files".into(),
                icon: "system-file-manager".into(),
            }
        );
    }
}
