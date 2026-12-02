//! Quickshell placeholder windows shown while `space restore` opens slow
//! windows: one `qs -p` process opens a translucent window with each app's
//! icon, so tabs can reveal immediately in their final layout and swap real
//! windows in without shifting tiles.

use std::time::Duration;

use anyhow::Result;
use serde::Serialize;

use crate::desktop;
use crate::hypr::{self, Hypr};
use crate::launch;
use crate::paths;
use crate::session;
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

/// The desktop entry ID (or class) whose icon a saved window's placeholder
/// should display.
pub fn app_for(window: &session::Window, terminal_entry: Option<&str>) -> String {
    match &window.kind {
        session::WindowKind::Terminal(_) => terminal_entry.unwrap_or_default().to_string(),
        session::WindowKind::Browser(browser) => {
            if browser.app && !browser.class.is_empty() {
                browser.class.clone()
            } else {
                browser.name.clone()
            }
        }
        session::WindowKind::App(app) => app
            .entry
            .as_deref()
            .filter(|id| !id.is_empty())
            .unwrap_or(&app.class)
            .to_string(),
    }
}

/// Builds the placeholder specification for one planned window slot.
pub fn spec(
    token: &str,
    window: &session::Window,
    terminal_entry: Option<&str>,
    entries: &desktop::Entries,
) -> Spec {
    let app = app_for(window, terminal_entry);
    let icon = entries.icon(&app).unwrap_or_default().to_string();
    Spec {
        title: title(token),
        app,
        icon,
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
    use crate::browser::Browser;

    fn win(kind: session::WindowKind) -> session::Window {
        session::Window {
            tab: 1,
            kind,
            address: String::new(),
            floating: None,
            fullscreen: 0,
        }
    }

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
    fn picks_app_and_icon_for_each_window_kind() {
        let entries = desktop::Entries::from_entries([
            desktop::Entry {
                id: "kitty".into(),
                icon: Some("kitty".into()),
                ..Default::default()
            },
            desktop::Entry {
                id: "chromium".into(),
                icon: Some("chromium".into()),
                ..Default::default()
            },
            desktop::Entry {
                id: "files".into(),
                icon: Some("system-file-manager".into()),
                ..Default::default()
            },
        ]);

        let term = win(session::WindowKind::Terminal(session::Terminal::default()));
        assert_eq!(
            spec("1-s1-0", &term, Some("kitty"), &entries),
            Spec {
                title: "omarchy-spaces placeholder 1-s1-0".into(),
                app: "kitty".into(),
                icon: "kitty".into(),
            }
        );

        let browser = win(session::WindowKind::Browser(Browser {
            name: "chromium".into(),
            class: "chromium".into(),
            profile: None,
            app: false,
            urls: vec!["https://a/".into()],
            tab: 0,
        }));
        assert_eq!(spec("1-s1-1", &browser, None, &entries).icon, "chromium");

        let webapp = win(session::WindowKind::Browser(Browser {
            name: "chromium".into(),
            class: "chrome-example.com__-Default".into(),
            profile: None,
            app: true,
            urls: vec!["https://example.com/".into()],
            tab: 0,
        }));
        assert_eq!(
            spec("1-s1-2", &webapp, None, &entries).app,
            "chrome-example.com__-Default"
        );

        let app = win(session::WindowKind::App(session::App {
            class: "Files".into(),
            entry: Some("files".into()),
            restore: None,
        }));
        assert_eq!(
            spec("1-s1-3", &app, None, &entries),
            Spec {
                title: "omarchy-spaces placeholder 1-s1-3".into(),
                app: "files".into(),
                icon: "system-file-manager".into(),
            }
        );

        // Reported app without a desktop entry falls back to its window class.
        let reported = win(session::WindowKind::App(session::App {
            class: "org.pwmt.zathura".into(),
            entry: None,
            restore: None,
        }));
        assert_eq!(
            spec("1-s1-4", &reported, None, &entries).app,
            "org.pwmt.zathura"
        );
    }
}
