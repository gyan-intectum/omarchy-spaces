//! Browsers' windows, to open again after a restart. How each browser notes
//! what its windows hold, and is told to open it, is its `BrowserAdapter`'s
//! alone to know: a file here, named in `ADAPTERS`. Windows of a browser
//! without one aren't opened again. Which of Hyprland's windows is which, the
//! titles tell, and for windows that share one, the order they were opened in.
//!
//! Closed one by one, as Omarchy does before a restart, a browser itself would
//! only bring back the last.

pub mod chromium;
pub mod firefox;

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use serde::{Deserialize, Serialize};

use crate::desktop;

pub static ADAPTERS: &[&dyn BrowserAdapter] = &[&chromium::CHROMIUM, &firefox::FIREFOX];

/// The group of a browser's regular windows (`BrowserAdapter::window_group`).
pub const REGULAR: u8 = 0;

/// How long a window must have gone without its browser noting it to be taken
/// for incognito. It notes them every few seconds.
const UNNOTED: Duration = Duration::from_secs(10);

/// Matches a window's Hyprland class: either an exact class or a Hyprland
/// regex (as Chromium web apps need, since their class follows the page they
/// open on).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ClassPattern(String);

impl ClassPattern {
    /// Matches only the exact window class `class`.
    pub fn exact(class: &str) -> Self {
        Self(format!("^{}$", regex_escape(class)))
    }

    /// Matches any window class matching the Hyprland regex `pattern`.
    pub fn regex(pattern: impl Into<String>) -> Self {
        Self(pattern.into())
    }

    /// The Hyprland window-rule regex.
    pub fn as_regex(&self) -> &str {
        &self.0
    }
}

/// Escapes `text` for a regular expression so it matches only itself.
pub fn regex_escape(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for c in text.chars() {
        if "\\.^$|?*+()[]{}".contains(c) {
            escaped.push('\\');
        }
        escaped.push(c);
    }
    escaped
}

/// Extension trait for browsers whose session files Spaces reads (Chromium and
/// Firefox now; Zen later).
pub trait BrowserAdapter: Sync {
    /// Whether this adapter handles a saved browser with this `name` (desktop
    /// entry ID).
    fn owns_browser(&self, name: &str) -> bool;
    /// Whether this adapter owns a live window class (including incognito,
    /// unnoted, or web-app windows, so capture skips them rather than falling
    /// through to desktop entry).
    fn owns_window_class(&self, class: &str) -> bool;
    /// The session files `pid` has open, if it belongs to this browser.
    fn session_files(&self, pid: u32) -> Vec<SessionFile>;
    /// What one session file says the browser's windows hold.
    fn read_session(&self, file: &SessionFile) -> Vec<Noted>;
    /// Separates window kinds that share a process (e.g. regular windows vs.
    /// web apps), so matching only pairs windows within the same group.
    fn window_group(&self, window: &Window) -> u8;
    /// The site name of a web-app window class, if this adapter knows it.
    fn web_app_site<'a>(&self, class: &'a str) -> Option<&'a str>;
    /// The title of the page a window of this class shows, from the window's
    /// title, if this adapter knows the class.
    fn page_title(&self, _class: &str, _title: &str) -> Option<String> {
        None
    }
    /// Hyprland window-rule class pattern for restoring a saved window.
    fn class_pattern(&self, browser: &Browser) -> ClassPattern;
    /// The command `argv` that opens a saved window again, or `None` when
    /// there's nothing to open or no program to open it with.
    fn browser_command(&self, browser: &Browser, entries: &desktop::Entries)
    -> Option<Vec<String>>;
    /// Whether opening its windows again is left to the browser.
    fn opens_itself(&self, browser: &Browser) -> bool;
    /// The windows the browser opens again itself as it starts, as it last
    /// noted them, in the order it opens them.
    fn restoring(&self, _browser: &Browser) -> Vec<Noted> {
        Vec::new()
    }
    /// Copies what the browser last noted of the profile's windows to `kept`,
    /// if it has noted more since, for `put_back` to open them from.
    fn keep(&self, _browser: &Browser, _kept: &Path) -> anyhow::Result<()> {
        Ok(())
    }
    /// Has the browser open the windows in `kept` as it next starts, in place
    /// of those it last noted.
    fn put_back(&self, _browser: &Browser, _kept: &Path) -> anyhow::Result<()> {
        Ok(())
    }
    /// The command `argv` that starts the browser to open its last windows
    /// itself, if Spaces is to start it and then put them where they were.
    fn start(&self, _browser: &Browser, _entries: &desktop::Entries) -> Option<Vec<String>> {
        None
    }
}

/// A session file a browser process has open.
pub struct SessionFile {
    pub path: PathBuf,
    pub name: &'static str,
    pub profile: String,
    pub group: u8,
}

/// What a browser window holds, as saved in `session.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Browser {
    /// Which browser, by its desktop entry: `chromium`, `google-chrome`, …
    pub name: String,
    /// The window's class: `chromium`, or a web app's
    /// `chrome-app.hey.com__-Default`.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub class: String,
    /// Its profile, if the browser uses one: `Default`, `Profile 1`, …
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    /// Whether it's a web app's, without tabs.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub app: bool,
    /// Its tabs, in order.
    pub urls: Vec<String>,
    /// The tab that shows.
    #[serde(default)]
    pub tab: usize,
}

impl Browser {
    fn adapter(&self) -> Option<&'static dyn BrowserAdapter> {
        ADAPTERS
            .iter()
            .copied()
            .find(|adapter| adapter.owns_browser(&self.name))
    }

    /// The command `argv` that opens it again, or `None` when there's nothing
    /// to open, or nothing to open it with.
    pub fn command(&self, entries: &desktop::Entries) -> Option<Vec<String>> {
        self.adapter()?.browser_command(self, entries)
    }

    /// The name of the file `keep` keeps its copy in.
    fn kept(&self) -> String {
        let profile = self.profile.as_deref().unwrap_or_default();
        format!("{}-{}", self.name, profile.replace('/', "%"))
    }
}

/// Keeps a copy in `dir` of what each browser last noted of its profile's
/// windows, as Spaces saves them, for `put_back`. A shutdown closing them one
/// by one doesn't reach it, as nothing gone is saved then. Copies of profiles
/// no longer in any space go.
pub fn keep(browsers: &[Browser], dir: &Path) {
    let kept: Vec<PathBuf> = browsers.iter().map(|b| dir.join(b.kept())).collect();
    for (browser, kept) in browsers.iter().zip(&kept) {
        if let Some(adapter) = browser.adapter()
            && let Err(e) = adapter.keep(browser, kept)
        {
            eprintln!("space: warning: {e:#}");
        }
    }
    let files = std::fs::read_dir(dir).into_iter().flatten().flatten();
    for file in files.filter(|file| !kept.contains(&file.path())) {
        if let Err(e) = std::fs::remove_file(file.path()) {
            eprintln!(
                "space: warning: can't remove {}: {e}",
                file.path().display()
            );
        }
    }
}

/// Has each of `browsers` that opens its last windows itself, and that Spaces
/// starts to put them where they were, open those in the copy `keep` made in
/// `dir` as it next starts, each with its history.
pub fn put_back(browsers: &[Browser], dir: &Path, entries: &desktop::Entries) {
    for browser in browsers {
        let Some(adapter) = browser.adapter() else {
            continue;
        };
        if !adapter.opens_itself(browser) || adapter.start(browser, entries).is_none() {
            continue;
        }
        if let Err(e) = adapter.put_back(browser, &dir.join(browser.kept())) {
            eprintln!("space: warning: {e:#}");
        }
    }
}

/// Whether a browser adapter handles the browser of this desktop entry name.
pub fn known(name: &str) -> bool {
    ADAPTERS.iter().any(|adapter| adapter.owns_browser(name))
}

/// The browser a process is, with its profile and no pages, if an adapter
/// knows it by the session files it has open: to open another window like
/// its regular ones.
pub fn of_process(pid: u32) -> Option<Browser> {
    ADAPTERS.iter().find_map(|adapter| {
        let file = adapter
            .session_files(pid)
            .into_iter()
            .find(|file| file.group == REGULAR)?;
        Some(Browser {
            name: file.name.to_string(),
            class: String::new(),
            profile: Some(file.profile),
            app: false,
            urls: Vec::new(),
            tab: 0,
        })
    })
}

/// The title of the page a browser window shows, from the window's title, if
/// any browser adapter knows its class.
pub fn page_title(class: &str, title: &str) -> Option<String> {
    ADAPTERS.iter().find_map(|a| a.page_title(class, title))
}

/// The site name of a web-app window's class, if any browser adapter knows it.
pub fn web_app_site(class: &str) -> Option<&str> {
    ADAPTERS.iter().find_map(|a| a.web_app_site(class))
}

/// A window of Hyprland's.
#[derive(Debug, Clone)]
pub struct Window {
    pub address: String,
    pub pid: u32,
    pub class: String,
    pub title: String,
    /// Goes up with each window opened.
    pub opened: u64,
}

/// A window as its browser notes it while running: what to save, plus its
/// runtime id and title for matching it to Hyprland's windows.
#[derive(Debug, Clone, PartialEq)]
pub struct Noted {
    pub id: i32,
    pub browser: Browser,
    pub title: String,
}

/// What a browser window shows, as its browser last noted it.
#[derive(Debug, Clone, PartialEq)]
pub struct Shown {
    pub tabs: usize,
    /// The title of the page it shows.
    pub title: String,
}

/// What the browser windows hold, kept current.
pub struct Browsers {
    adapters: &'static [&'static dyn BrowserAdapter],
    files: HashMap<PathBuf, (Option<SystemTime>, Vec<Noted>)>,
    by_address: HashMap<String, Browser>,
    /// Runtime window ids last matched to each Hyprland address.
    window_ids: HashMap<String, i32>,
    /// Windows a browser doesn't note though it notes all others, since when.
    unnoted: HashMap<String, Instant>,
    /// The title of the page each window shows, as its browser last noted it.
    titles: HashMap<String, String>,
    /// Process IDs currently observed as belonging to a known browser adapter.
    owned_pids: HashSet<u32>,
}

impl Default for Browsers {
    fn default() -> Self {
        Self::new(HashMap::new(), ADAPTERS)
    }
}

impl Browsers {
    /// Those known before this started, by address, using `adapters`.
    pub fn new(
        known: HashMap<String, Browser>,
        adapters: &'static [&'static dyn BrowserAdapter],
    ) -> Self {
        Self {
            adapters,
            files: HashMap::new(),
            by_address: known,
            window_ids: HashMap::new(),
            unnoted: HashMap::new(),
            titles: HashMap::new(),
            owned_pids: HashSet::new(),
        }
    }

    pub fn get(&self, address: &str) -> Option<&Browser> {
        self.by_address.get(address)
    }

    /// What each window shows, by address.
    pub fn shown(&self) -> HashMap<String, Shown> {
        self.by_address
            .iter()
            .map(|(address, browser)| {
                let shown = Shown {
                    tabs: browser.urls.len(),
                    title: self.titles.get(address).cloned().unwrap_or_default(),
                };
                (address.clone(), shown)
            })
            .collect()
    }

    /// Whether a live window belongs to a known browser adapter (even if
    /// incognito, unnoted, or on another data folder), so capture skips it
    /// rather than falling through to desktop entry.
    pub fn owns_window(&self, pid: u32, class: &str, entries: &desktop::Entries) -> bool {
        self.owned_pids.contains(&pid)
            || self.adapters.iter().any(|a| a.owns_window_class(class))
            || entries
                .of_class(class)
                .is_some_and(|id| self.adapters.iter().any(|a| a.owns_browser(id)))
    }

    /// Reads what changed. A window that can't be told now, as while it
    /// closes, keeps what it held.
    pub fn refresh(&mut self, windows: &[Window], now: Instant) {
        self.by_address
            .retain(|address, _| windows.iter().any(|w| w.address == *address));
        self.window_ids
            .retain(|address, _| windows.iter().any(|w| w.address == *address));
        self.unnoted
            .retain(|address, _| windows.iter().any(|w| w.address == *address));
        self.titles
            .retain(|address, _| windows.iter().any(|w| w.address == *address));
        let pids: HashSet<u32> = windows.iter().map(|w| w.pid).collect();
        let mut open = HashSet::new();
        let mut owned_pids = HashSet::new();
        for pid in pids {
            for &adapter in self.adapters {
                let files = adapter.session_files(pid);
                if files.is_empty() {
                    continue;
                }
                owned_pids.insert(pid);
                let groups: BTreeSet<u8> = files.iter().map(|file| file.group).collect();
                for group in groups {
                    let mut noted: Vec<Noted> = Vec::new();
                    for file in files.iter().filter(|file| file.group == group) {
                        open.insert(file.path.clone());
                        noted.extend(self.read(adapter, file).iter().cloned());
                    }
                    let windows: Vec<&Window> = windows
                        .iter()
                        .filter(|w| w.pid == pid && adapter.window_group(w) == group)
                        .collect();
                    let incognito: HashSet<String> = self
                        .unnoted
                        .iter()
                        .filter(|(_, since)| now.duration_since(**since) >= UNNOTED)
                        .map(|(address, _)| address.clone())
                        .collect();
                    let matched = match_up(&windows, &noted, &self.window_ids, &incognito);
                    let all = !noted.is_empty() && matched.len() == noted.len();
                    for window in windows {
                        let address = &window.address;
                        if matched.contains_key(address) || self.by_address.contains_key(address) {
                            self.unnoted.remove(address);
                        } else if all {
                            self.unnoted.entry(address.clone()).or_insert(now);
                        } else if !incognito.contains(address) {
                            self.unnoted.remove(address);
                        }
                    }
                    for (address, (id, browser)) in matched {
                        match noted.iter().find(|n| n.id == id) {
                            Some(n) => self.titles.insert(address.clone(), n.title.clone()),
                            None => self.titles.remove(&address),
                        };
                        self.window_ids.insert(address.clone(), id);
                        self.by_address.insert(address, browser);
                    }
                }
            }
        }
        self.files.retain(|path, _| open.contains(path));
        self.owned_pids = owned_pids;
    }

    fn read(&mut self, adapter: &dyn BrowserAdapter, file: &SessionFile) -> &[Noted] {
        let at = std::fs::metadata(&file.path)
            .and_then(|m| m.modified())
            .ok();
        let entry = self.files.entry(file.path.clone()).or_default();
        if entry.0 != at || at.is_none() {
            *entry = (at, adapter.read_session(file));
        }
        &entry.1
    }
}

/// What a browser puts after the titles of its windows: ` - Chromium`, or
/// ` — Mozilla Firefox`. It's
/// the same after each, so the least of what follows a page's title there.
fn suffix(windows: &[&Window], noted: &[Noted]) -> String {
    windows
        .iter()
        .flat_map(|w| {
            noted
                .iter()
                .filter(|n| !n.title.is_empty())
                .filter_map(|n| w.title.strip_prefix(&n.title))
        })
        .filter(|rest| rest.starts_with(" - ") || rest.starts_with(" — "))
        .min_by_key(|rest| rest.len())
        .unwrap_or_default()
        .to_string()
}

/// Which of Hyprland's windows hold what: by a title only one of each has,
/// else as before, else by the order they were opened in, when that leaves
/// as many of each, the `incognito` ones aside.
fn match_up(
    windows: &[&Window],
    noted: &[Noted],
    before: &HashMap<String, i32>,
    incognito: &HashSet<String>,
) -> HashMap<String, (i32, Browser)> {
    let suffix = suffix(windows, noted);
    let mut windows: Vec<&Window> = windows.to_vec();
    let mut noted: Vec<&Noted> = noted.iter().collect();
    let mut matched = HashMap::new();

    let titled = |w: &Window, n: &Noted| {
        let title = w.title.strip_suffix(&suffix).unwrap_or(&w.title);
        !n.title.is_empty() && (title == n.title || w.title == n.title)
    };
    let by_title: Vec<(String, i32)> = windows
        .iter()
        .filter_map(|w| {
            let mut same = noted.iter().filter(|n| titled(w, n));
            let one = same.next()?;
            let alone = same.next().is_none()
                && windows.iter().filter(|other| titled(other, one)).count() == 1;
            alone.then(|| (w.address.clone(), one.id))
        })
        .collect();
    let mut take =
        |pairs: Vec<(String, i32)>, windows: &mut Vec<&Window>, noted: &mut Vec<&Noted>| {
            for (address, id) in pairs {
                if let Some(i) = noted.iter().position(|n| n.id == id) {
                    let mut browser = noted.remove(i).browser.clone();
                    if let Some(i) = windows.iter().position(|w| w.address == address) {
                        browser.class = windows.remove(i).class.clone();
                    }
                    matched.insert(address, (id, browser));
                }
            }
        };
    take(by_title, &mut windows, &mut noted);

    let as_before = windows
        .iter()
        .filter_map(|w| Some((w.address.clone(), *before.get(&w.address)?)))
        .collect();
    take(as_before, &mut windows, &mut noted);

    windows.retain(|w| !incognito.contains(&w.address));
    if windows.len() == noted.len() {
        windows.sort_by_key(|w| w.opened);
        noted.sort_by_key(|n| n.id);
        let in_order = windows
            .iter()
            .zip(&noted)
            .map(|(w, n)| (w.address.clone(), n.id))
            .collect();
        take(in_order, &mut windows, &mut noted);
    }
    matched
}

#[cfg(test)]
mod tests {
    use super::*;

    pub fn browser(urls: &[&str], tab: usize) -> Browser {
        Browser {
            name: "chromium".into(),
            class: String::new(),
            profile: Some("Default".into()),
            app: false,
            urls: urls.iter().map(|u| u.to_string()).collect(),
            tab,
        }
    }

    #[test]
    fn escapes_class_regexes() {
        assert_eq!(
            ClassPattern::exact("md.obsidian.Obsidian").as_regex(),
            "^md\\.obsidian\\.Obsidian$"
        );
        assert_eq!(ClassPattern::exact("a+b(c)").as_regex(), "^a\\+b\\(c\\)$");
    }

    #[test]
    fn tells_windows_by_title_then_by_before_then_by_order() {
        let window = |address: &str, title: &str, opened| Window {
            address: address.into(),
            pid: 1,
            class: "chromium".into(),
            title: title.into(),
            opened,
        };
        let noted = |id, title: &str| Noted {
            id,
            browser: browser(&["https://x/"], 0),
            title: title.into(),
        };
        let pair = |windows: &[&Window], all: &[Noted], before: &HashMap<String, i32>| {
            let mut found: Vec<(String, i32)> = match_up(windows, all, before, &HashSet::new())
                .into_iter()
                .map(|(address, (id, _))| (address, id))
                .collect();
            found.sort();
            found
        };
        let (a, b, c) = (
            window("a", "Mail - Chromium", 3),
            window("b", "New Tab - Chromium", 1),
            window("c", "New Tab - Chromium", 2),
        );
        let all = [noted(1, "Mail"), noted(2, "New Tab"), noted(3, "New Tab")];
        let none = HashMap::new();
        assert_eq!(
            pair(&[&a, &b, &c], &all, &none),
            [("a".into(), 1), ("b".into(), 2), ("c".into(), 3)]
        );
        let before = HashMap::from([("c".to_string(), 2)]);
        assert_eq!(
            pair(&[&a, &b, &c], &all, &before),
            [("a".into(), 1), ("b".into(), 3), ("c".into(), 2)]
        );
        // One of them is incognito: not noted, so not told apart.
        assert_eq!(pair(&[&a, &b, &c], &all[..2], &none), [("a".into(), 1)]);
        // Once it's known to be, it is.
        let found = match_up(
            &[&a, &b, &c],
            &all[..2],
            &none,
            &HashSet::from(["b".into()]),
        );
        assert_eq!(found["c"].0, 2);
    }

    #[test]
    fn tells_what_follows_the_titles_itself() {
        let window = |address: &str, class: &str, title: &str| Window {
            address: address.into(),
            pid: 1,
            class: class.into(),
            title: title.into(),
            opened: 0,
        };
        let noted = |id, title: &str| Noted {
            id,
            browser: browser(&["https://x/"], 0),
            title: title.into(),
        };
        // One page's title starts as another's does.
        let a = window("a", "google-chrome", "Mail - Inbox - Google Chrome");
        let b = window("b", "google-chrome", "Mail - Google Chrome");
        let all = [noted(1, "Mail"), noted(2, "Mail - Inbox")];
        let found = match_up(&[&a, &b], &all, &HashMap::new(), &HashSet::new());
        assert_eq!((found["a"].0, found["b"].0), (2, 1));
        assert_eq!(found["a"].1.class, "google-chrome");
    }

    #[test]
    fn chromium_class_patterns() {
        let mut b = browser(&["https://x/"], 0);
        assert_eq!(
            chromium::CHROMIUM.class_pattern(&b).as_regex(),
            "^chromium$"
        );
        b.class = "google-chrome".into();
        assert_eq!(
            chromium::CHROMIUM.class_pattern(&b).as_regex(),
            "^google-chrome$"
        );
        b.app = true;
        b.class = "brave-x.com__-Default".into();
        assert_eq!(
            chromium::CHROMIUM.class_pattern(&b).as_regex(),
            "^brave-(.+__.*|[a-p]{32})-.+$"
        );
        b.class = String::new();
        assert_eq!(
            chromium::CHROMIUM.class_pattern(&b).as_regex(),
            "^chrome-.+$"
        );
    }
}
