//! What browsers' adapters do alike as window adapters: save a window by what
//! it holds, as its browser notes it (`crate::browser`), and open it again on
//! it. One whose browser opens its last windows itself is left to that.

use std::time::Duration;

use super::{Adapter, Seen};
use crate::browser::BrowserAdapter;
use crate::config::Config;
use crate::launch;
use crate::live::SpaceWindow;
use crate::session::{self, WindowKind};

/// How long a browser has to show its window: it may be starting.
const TIMEOUT: Duration = Duration::from_secs(20);

impl<T: BrowserAdapter> Adapter for T {
    fn save(&self, window: &SpaceWindow, seen: &Seen) -> Option<WindowKind> {
        let browser = seen.browsers.get(&window.address)?;
        self.owns_browser(&browser.name)
            .then(|| WindowKind::Browser(browser.clone()))
    }

    fn claims(&self, window: &SpaceWindow) -> bool {
        // Its windows' class is its name, as `Google-chrome` is, or a web
        // app's.
        self.owns_browser(&window.class.to_lowercase())
            || self.web_app_site(&window.class).is_some()
    }

    fn browser(&self) -> Option<&dyn BrowserAdapter> {
        Some(self)
    }

    fn owns(&self, window: &session::Window) -> bool {
        window.browser().is_some_and(|b| self.owns_browser(&b.name))
    }

    fn wanted(&self, config: &Config) -> bool {
        config.restore.browsers
    }

    fn app(&self, window: &session::Window) -> Option<String> {
        let browser = window.browser()?;
        if self.opens_itself(browser) {
            let name = &browser.name;
            eprintln!("space: warning: {name} opens its last windows itself; leaving it to that");
            return None;
        }
        let reopens = self
            .browser_command(browser, launch::app_launcher())
            .is_some();
        // A web app's window tells its own desktop entry, by its class.
        reopens.then(|| match browser.app && !browser.class.is_empty() {
            true => browser.class.clone(),
            false => browser.name.clone(),
        })
    }

    fn command(&self, window: &session::Window, _config: &Config, _id: &str) -> Option<String> {
        self.browser_command(window.browser()?, launch::app_launcher())
    }

    fn name(&self, window: &session::Window) -> String {
        window.browser().map(|b| b.name.clone()).unwrap_or_default()
    }

    fn pattern(&self, window: &session::Window) -> Option<String> {
        Some(self.class_pattern(window.browser()?))
    }

    fn timing(&self) -> (Duration, Duration) {
        // One start opens one window.
        (TIMEOUT, Duration::ZERO)
    }
}
