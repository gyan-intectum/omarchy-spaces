//! `space browser`: a browser window for the space you are in, in the browser
//! and profile its windows are in. What each space last had is kept in
//! `~/.local/state/omarchy-spaces/browser.json`.
//!
//! With `space browser --hook` (`hook.rs`) it also opens the links other apps
//! ask for, in the space you are in: as a tab of the space's browser window
//! when it has one, else in a window of its own, whichever space the browser's
//! last window was in.

use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow, bail};

use crate::browser::{self, Browser};
use crate::hypr::{self, Client, Hypr};
use crate::launch;
use crate::live;
use crate::name::{self, HOME};
use crate::paths;
use crate::state;
use crate::terminal::{self, shell_quote};

/// How long to wait for Hyprland to have focused the window a link is to
/// open in.
const FOCUS_WAIT: Duration = Duration::from_secs(1);

/// How long the browser takes to note that its window has focus: Chromium
/// opens a link in the window it last noted as active.
const FOCUS_SETTLE: Duration = Duration::from_millis(250);

/// A window of a browser: its process's browser, and its profile if that is
/// known. Chromium has all its profiles in a process, so the window's own is
/// told by its title (`Known::profile_of`), which the session files lag
/// behind: a title they don't have yet says nothing.
struct Window<'a> {
    client: &'a Client,
    /// The browser, with no profile, of its process.
    browser: Browser,
    /// With its profile, when sure.
    known: Option<Browser>,
}

/// `space browser [<url>]`: a window of the browser and profile of the space's
/// most recently focused browser window, else of those it last had, else of
/// Omarchy's default browser. A link goes in a tab of that window when the
/// space has one. A link is never dropped: if that can't be done, Omarchy's
/// browser opens it, and if that can't, a notification says so.
pub fn open_browser(url: Option<String>) -> Result<()> {
    let Some(link) = url.as_deref() else {
        // The app launcher's "Browser" is this: a window of the space's, else
        // Omarchy's browser, and a notification if neither opens.
        if let Err(e) = open_in_space(None) {
            eprintln!("space: {e:#}: opening Omarchy's browser");
            if let Err(e) = launch_omarchy(None, &paths::home()) {
                notify(&e);
                return Err(e);
            }
        }
        return Ok(());
    };
    if link.starts_with('-') {
        let e = anyhow!("{link:?} isn't a link");
        notify(&e);
        return Err(e);
    }
    if let Err(e) = open_in_space(Some(link)) {
        eprintln!("space: {e:#}: opening the link with Omarchy's browser");
        if let Err(e) = launch_omarchy(Some(link), &paths::home()) {
            notify(&e);
            return Err(e);
        }
    }
    Ok(())
}

/// Says in a notification that a link wasn't opened, as `omarchy-launch-browser`
/// does of a browser it can't find.
fn notify(error: &anyhow::Error) {
    let _ = Command::new("omarchy-notification-send")
        .args([
            "-u",
            "critical",
            "--app-name",
            "Spaces",
            "Couldn't open a link",
        ])
        .arg(format!("{error:#}"))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

fn open_in_space(url: Option<&str>) -> Result<()> {
    let hypr = Hypr::from_env()?;
    // A link comes from another app, whose window tells the space it's in.
    let (dir, space) = match url {
        Some(_) => live::app_caller_folder(&hypr)?,
        None => live::caller_folder(&hypr)?,
    };
    let space = space.unwrap_or_else(|| HOME.to_string());

    let file = paths::state_dir().join("browser.json");
    let mut had: BTreeMap<String, Browser> =
        serde_json::from_str(&state::read_optional(&file)?).unwrap_or_default();
    let clients = hypr.clients()?;
    let windows = browser_windows(&clients, &space, browser::known_process);
    let browser = match recent_browser(&windows, had.get(&space)) {
        Some(browser) => {
            // What it is sure of only: not to forget a profile for want of one.
            if browser.profile.is_some() && had.get(&space) != Some(&browser) {
                had.insert(space, browser.clone());
                state::write_atomic(&file, &serde_json::to_string_pretty(&had)?)?;
            }
            Some(browser)
        }
        None => had.get(&space).cloned().or_else(default_browser),
    };

    let launcher = launch::app_launcher();
    if let (Some(url), Some(browser)) = (url, &browser)
        && let Some(window) = tab_window(&windows, browser)
        && let Some(command) = with_pages(browser, &[url]).tab_command(launcher)
        // Not where the browser would put it, if it isn't there yet: then
        // a window of its own, in the space you are in.
        && focus(&hypr, &window.address).unwrap_or(false)
    {
        return terminal::launch(&command, &dir);
    }

    let command = match browser
        .map(|browser| with_pages(&browser, url.as_slice()))
        .and_then(|browser| browser.command(launcher))
    {
        Some(command) => command,
        None => omarchy_command(url)?,
    };
    terminal::launch(&command, &dir)
}

fn with_pages(browser: &Browser, urls: &[&str]) -> Browser {
    Browser {
        urls: urls.iter().map(|url| url.to_string()).collect(),
        tab: 0,
        ..browser.clone()
    }
}

/// The space's windows of a browser an adapter knows, the most recently
/// focused first. Not those on special workspaces, such as a scratchpad. A
/// process is looked at once.
fn browser_windows<'a>(
    clients: &'a [Client],
    space: &str,
    identify: impl Fn(u32) -> browser::Known,
) -> Vec<Window<'a>> {
    let mut windows: Vec<&Client> = clients
        .iter()
        .filter(|client| {
            client.workspace.id >= 0
                && !client.workspace.name.starts_with("special")
                && name::locate(client.workspace.id, &client.workspace.name).space() == space
        })
        .collect();
    // Windows that never had focus say -1, and go last.
    windows.sort_by_key(|client| u64::try_from(client.focus).unwrap_or(u64::MAX));
    let mut processes: HashMap<u32, browser::Known> = HashMap::new();
    windows
        .into_iter()
        .filter_map(|client| {
            let pid = u32::try_from(client.pid).ok()?;
            let process = processes.entry(pid).or_insert_with(|| identify(pid));
            let first = process.profiles().first()?;
            let same = clients
                .iter()
                .filter(|c| c.pid == client.pid && c.title == client.title)
                .count();
            // A web app has no profile to tell, nor tabs.
            let known = if browser::is_web_app(&client.class) {
                None
            } else {
                process.profile_of(&client.class, &client.title, same)
            };
            Some(Window {
                client,
                browser: Browser {
                    profile: None,
                    ..first.clone()
                },
                known,
            })
        })
        .collect()
}

/// The browser and profile for a window of the space's: those of its most
/// recently focused window that is sure of its profile, else those the space
/// last had if it's of that browser, else the browser with no profile, for it
/// to choose.
fn recent_browser(windows: &[Window], had: Option<&Browser>) -> Option<Browser> {
    let first = windows.first()?;
    if let Some(known) = windows
        .iter()
        .filter(|w| w.browser.name == first.browser.name)
        .find_map(|w| w.known.as_ref())
    {
        return Some(known.clone());
    }
    Some(
        had.filter(|had| had.name == first.browser.name)
            .cloned()
            .unwrap_or_else(|| first.browser.clone()),
    )
}

/// The window to open a link as a tab in: the space's most recently focused
/// regular window known to be of this browser and profile. Not a web app's
/// window, which has no tabs, though the browser's process is the same; nor a
/// floating one or developer tools, which are popups, Picture-in-Picture and
/// the like (a window you float yourself isn't one to take a tab); nor one
/// whose profile isn't known, for a tab opened for a profile goes to the
/// window of it the browser last had focus in. `None` when there is none, and
/// the link is to have a window.
fn tab_window<'a>(windows: &[Window<'a>], browser: &Browser) -> Option<&'a Client> {
    windows
        .iter()
        .find(|w| {
            !browser::is_web_app(&w.client.class)
                && !w.client.floating
                && !w.client.title.starts_with("DevTools")
                && w.known.as_ref().is_some_and(|known| {
                    known.name == browser.name && known.profile == browser.profile
                })
        })
        .map(|w| w.client)
}

/// Goes to a window, and waits until the browser has noticed, as it opens a
/// link in the window it last had focus in. Whether it has focus: a window
/// that has it already needs neither.
fn focus(hypr: &Hypr, address: &str) -> Result<bool> {
    let focused = || hypr.active_window_address().ok().flatten();
    if focused().as_deref() == Some(address) {
        return Ok(true);
    }
    hypr.dispatch(&hypr::focus_window(address))?;
    let end = Instant::now() + FOCUS_WAIT;
    while focused().as_deref() != Some(address) {
        if Instant::now() >= end {
            return Ok(false);
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    std::thread::sleep(FOCUS_SETTLE);
    Ok(true)
}

/// Omarchy's default browser's desktop entry, `google-chrome.desktop`.
fn default_entry() -> Option<String> {
    let output = Command::new("omarchy-cmd-default-browser").output().ok()?;
    let entry = String::from_utf8(output.stdout).ok()?;
    Some(entry.trim().to_string()).filter(|entry| !entry.is_empty())
}

/// Whether this entry, as the default browser, would hand a link back to
/// `space browser`: it runs `space`, or is Omarchy's own that runs
/// `omarchy-launch-browser`, which has the default browser open it.
fn comes_back(entry: &str) -> bool {
    let program = entry
        .strip_suffix(".desktop")
        .and_then(browser::desktop::program);
    entry == "omarchy-browser.desktop" || program.is_some_and(|program| runs_space(&program))
}

fn runs_space(program: &str) -> bool {
    program == "space" || program.ends_with("/space")
}

/// Omarchy's default browser, in its default profile, if an adapter knows it.
fn default_browser() -> Option<Browser> {
    let entry = default_entry()?;
    let name = entry.strip_suffix(".desktop")?;
    browser::known(name).then(|| Browser {
        name: name.to_string(),
        class: String::new(),
        profile: None,
        app: false,
        urls: Vec::new(),
        tab: 0,
    })
}

/// What opens a page the way Omarchy does, in the real default browser: unless
/// that would come back to us.
fn omarchy_command(url: Option<&str>) -> Result<String> {
    if let Some(entry) = default_entry()
        && comes_back(&entry)
    {
        bail!(
            "Omarchy's default browser is {entry}, which would hand the link back to \
             `space browser`: choose a browser with `omarchy default browser`"
        );
    }
    let url = url.map(shell_quote).unwrap_or_default();
    Ok(format!(
        "{} omarchy-launch-browser {url}",
        launch::app_launcher()
    ))
}

fn launch_omarchy(url: Option<&str>, dir: &Path) -> Result<()> {
    terminal::launch(&omarchy_command(url)?, dir)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn client(address: &str, workspace: &str, class: &str, focus: i64) -> Client {
        serde_json::from_value(serde_json::json!({
            "address": address,
            // Kitty's own process; the browser's otherwise, web apps too.
            "pid": if class == "kitty" { 200 } else { 100 },
            "class": class,
            "title": format!("Page {address} - Google Chrome"),
            "focusHistoryID": focus,
            "workspace": { "id": 5, "name": workspace },
        }))
        .unwrap()
    }

    fn chrome(profile: &str) -> Browser {
        Browser {
            name: "google-chrome".into(),
            class: String::new(),
            profile: Some(profile.into()),
            app: false,
            urls: Vec::new(),
            tab: 0,
        }
    }

    /// What identifies a process: Chrome's is 100, with one profile.
    fn identify(pid: u32) -> browser::Known {
        if pid == 100 {
            // Each window's page is in its session file.
            let noted = ["0x1", "0x2", "0x3", "0x4", "0x5"]
                .iter()
                .map(|a| (chrome("Default"), format!("Page {a}")))
                .collect();
            browser::Known::new(vec![chrome("Default")], noted)
        } else {
            browser::Known::default()
        }
    }

    fn windows<'a>(clients: &'a [Client], space: &str) -> Vec<Window<'a>> {
        browser_windows(clients, space, identify)
    }

    fn address(window: Option<&Client>) -> Option<String> {
        window.map(|client| client.address.clone())
    }

    #[test]
    fn a_link_is_a_tab_in_the_most_recent_window_of_the_space() {
        let clients = [
            client("0x1", "s1:1", "kitty", 0),
            client("0x2", "s1:2", "google-chrome", 3),
            client("0x3", "s1:1", "google-chrome", 1),
            client("0x4", "s2:1", "google-chrome", 0),
            client("0x5", "s1:3", "google-chrome", -1),
        ];
        let windows = windows(&clients, "s1");
        // Of its tab, or another of the space, the one used last; never
        // another space's; one that never had focus last.
        assert_eq!(
            address(tab_window(&windows, &chrome("Default"))),
            Some("0x3".into())
        );
        assert_eq!(windows.len(), 3, "not the terminal");
        assert_eq!(windows.last().unwrap().client.address, "0x5");
    }

    #[test]
    fn a_link_gets_a_window_when_the_space_has_no_regular_one() {
        let clients = [
            // A web app's: the same process, with no tabs.
            client("0x1", "s1:1", "chrome-app.hey.com__-Default", 0),
            // Another space's.
            client("0x2", "s2:1", "google-chrome", 1),
            client("0x3", "s1:1", "kitty", 2),
        ];
        let here = windows(&clients, "s1");
        assert!(tab_window(&here, &chrome("Default")).is_none());
        // The browser the space follows can still come from the app's window.
        assert_eq!(here.len(), 1);
        assert!(windows(&clients, "s3").is_empty());
    }

    #[test]
    fn popups_floating_windows_and_scratchpads_take_no_tabs() {
        let mut clients = [
            client("0x1", "s1:1", "google-chrome", 0),
            client("0x2", "s1:1", "google-chrome", 1),
            client("0x3", "special:scratch", "google-chrome", 2),
            client("0x4", "s1:1", "google-chrome", 3),
        ];
        clients[0].floating = true;
        clients[1].title = "DevTools - example.com/".into();
        clients[2].workspace.id = -98;
        let here = windows(&clients, "s1");
        assert_eq!(here.len(), 3, "not the scratchpad's");
        assert_eq!(
            address(tab_window(&here, &chrome("Default"))),
            Some("0x4".into())
        );
    }

    #[test]
    fn a_link_stays_in_the_profile_the_space_follows() {
        let clients = [client("0x1", "s1:1", "google-chrome", 0)];
        let here = windows(&clients, "s1");
        assert!(tab_window(&here, &chrome("Default")).is_some());
        assert!(tab_window(&here, &chrome("Profile 1")).is_none());
        let mut firefox = chrome("Default");
        firefox.name = "firefox".into();
        assert!(tab_window(&here, &firefox).is_none());
    }

    /// One Chrome process with two profiles open, as it has them.
    fn two_profiles(titles: &[(&str, &str)]) -> browser::Known {
        browser::Known::new(
            vec![chrome("Default"), chrome("Profile 3")],
            titles
                .iter()
                .map(|(profile, title)| (chrome(profile), title.to_string()))
                .collect(),
        )
    }

    fn titled(mut client: Client, title: &str) -> Client {
        client.title = title.into();
        client
    }

    #[test]
    fn two_profiles_in_a_process_are_told_apart_by_title() {
        let clients = [
            titled(
                client("0x1", "s1:1", "google-chrome", 0),
                "Docs - Google Chrome",
            ),
            titled(
                client("0x2", "s1:2", "google-chrome", 1),
                "Mail - Google Chrome",
            ),
        ];
        let known = || two_profiles(&[("Default", "Mail"), ("Profile 3", "Docs")]);
        let here = browser_windows(&clients, "s1", |_| known());
        // The window used last is Profile 3's: it takes the tab, and the
        // profile is passed on.
        let recent = recent_browser(&here, Some(&chrome("Default"))).unwrap();
        assert_eq!(recent, chrome("Profile 3"));
        assert_eq!(address(tab_window(&here, &recent)), Some("0x1".into()));
        assert_eq!(
            address(tab_window(&here, &chrome("Default"))),
            Some("0x2".into())
        );
    }

    #[test]
    fn a_title_must_be_the_pages_whole_not_the_start_of_it() {
        let clients = [titled(
            client("0x1", "s1:1", "google-chrome", 0),
            "Mail - Inbox - Google Chrome",
        )];
        let here = browser_windows(&clients, "s1", |_| two_profiles(&[("Default", "Mail")]));
        assert!(here[0].known.is_none());
        // Nor another brand's.
        let clients = [titled(
            client("0x1", "s1:1", "google-chrome", 0),
            "Mail - Brave",
        )];
        let here = browser_windows(&clients, "s1", |_| two_profiles(&[("Default", "Mail")]));
        assert!(here[0].known.is_none());
    }

    #[test]
    fn a_title_more_windows_have_than_are_noted_is_not_told() {
        // Another space's window has the title too, and the files note one.
        let mut other = titled(
            client("0x2", "s2:1", "google-chrome", 1),
            "Docs - Google Chrome",
        );
        other.address = "0x2".into();
        let clients = [
            titled(
                client("0x1", "s1:1", "google-chrome", 0),
                "Docs - Google Chrome",
            ),
            other,
        ];
        let here = browser_windows(&clients, "s1", |_| two_profiles(&[("Profile 3", "Docs")]));
        assert!(here[0].known.is_none());
        let here = browser_windows(&clients, "s1", |_| {
            two_profiles(&[("Profile 3", "Docs"), ("Profile 3", "Docs")])
        });
        assert_eq!(here[0].known, Some(chrome("Profile 3")));
    }

    #[test]
    fn one_profile_is_no_surer_than_its_titles() {
        let clients = [client("0x1", "s1:1", "google-chrome", 0)];
        let one =
            |titles: Vec<(Browser, String)>| browser::Known::new(vec![chrome("Default")], titles);
        let here = browser_windows(&clients, "s1", |_| one(Vec::new()));
        assert!(
            here[0].known.is_none(),
            "the files may not list every profile"
        );
        assert!(tab_window(&here, &chrome("Default")).is_none());
    }

    #[test]
    fn a_web_app_is_of_no_profile_and_another_browser_is_not_the_recent_one() {
        let clients = [
            titled(
                client("0x1", "s1:1", "chrome-app.hey.com__-Default", 0),
                "Hey - Google Chrome",
            ),
            client("0x2", "s1:2", "google-chrome", 1),
        ];
        let here = browser_windows(&clients, "s1", |_| {
            browser::Known::new(
                vec![chrome("Default")],
                vec![
                    (chrome("Default"), "Hey".into()),
                    (chrome("Default"), "Page 0x2".into()),
                ],
            )
        });
        assert!(here[0].known.is_none());
        assert_eq!(here[1].known, Some(chrome("Default")));
        // The most recent window is Firefox's, whose windows aren't sure: not
        // Chrome's profile from an older one.
        let mut firefox = chrome("Default");
        firefox.name = "firefox".into();
        let windows = vec![
            Window {
                client: &clients[0],
                browser: Browser {
                    profile: None,
                    ..firefox
                },
                known: None,
            },
            Window {
                client: &clients[1],
                browser: Browser {
                    profile: None,
                    ..chrome("Default")
                },
                known: Some(chrome("Default")),
            },
        ];
        let recent = recent_browser(&windows, None).unwrap();
        assert_eq!((recent.name.as_str(), recent.profile), ("firefox", None));
    }

    #[test]
    fn a_window_the_files_cannot_tell_gets_a_new_window_in_a_profile_chosen() {
        let ambiguous = |title: &str| {
            let clients = [titled(client("0x1", "s1:1", "google-chrome", 0), title)];
            // "New Tab" is in both profiles, a page the files don't have yet
            // in neither.
            let known = || two_profiles(&[("Default", "New Tab"), ("Profile 3", "New Tab")]);
            let here = browser_windows(&clients, "s1", |_| known());
            let browser = recent_browser(&here, Some(&chrome("Profile 3")));
            let tab = tab_window(&here, &chrome("Profile 3")).map(|c| c.address.clone());
            (browser, tab)
        };
        for title in ["New Tab - Google Chrome", "Fresh page - Google Chrome"] {
            // The profile the space had; no tab for a guess.
            assert_eq!(
                ambiguous(title),
                (Some(chrome("Profile 3")), None),
                "{title}"
            );
        }
        // With nothing the space had: Chrome chooses, no profile is named.
        let clients = [client("0x1", "s1:1", "google-chrome", 0)];
        let here = browser_windows(&clients, "s1", |_| two_profiles(&[]));
        let mut any = chrome("Default");
        any.profile = None;
        assert_eq!(recent_browser(&here, None), Some(any));
        assert_eq!(recent_browser(&[], None), None);
    }

    #[test]
    fn a_process_is_looked_at_once() {
        let clients = [
            client("0x1", "s1:1", "google-chrome", 0),
            client("0x2", "s1:2", "google-chrome", 1),
            client("0x3", "s1:2", "kitty", 2),
        ];
        let looked = std::cell::Cell::new(0);
        let here = browser_windows(&clients, "s1", |pid| {
            looked.set(looked.get() + 1);
            identify(pid)
        });
        assert_eq!(
            (here.len(), looked.get()),
            (2, 2),
            "two processes, three windows"
        );
    }

    #[test]
    fn home_is_a_space_like_the_others() {
        let clients = [client("0x1", "2", "google-chrome", 0)];
        assert_eq!(windows(&clients, HOME).len(), 1);
        assert!(windows(&clients, "s1").is_empty());
    }

    #[test]
    fn never_opens_links_with_what_hands_them_back() {
        assert!(comes_back("omarchy-browser.desktop"));
        for program in ["space", "/home/m/.local/bin/space"] {
            assert!(runs_space(program));
        }
        for program in ["google-chrome-stable", "/usr/bin/aspace", "spacex"] {
            assert!(!runs_space(program));
        }
        // No such entry here: it runs nothing.
        assert!(!comes_back("no-such-browser-here.desktop"));
    }
}
