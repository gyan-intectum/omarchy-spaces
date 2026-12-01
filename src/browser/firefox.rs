//! Firefox. It notes what its windows hold every few seconds, in its profile:
//! `sessionstore-backups/recovery.jsonlz4` while it runs, and
//! `sessionstore.jsonlz4` once it has quit. Private windows aren't in them.
//!
//! Each window closed while others are open, as Omarchy closes them one by
//! one before a restart, it keeps among its recently closed windows instead,
//! and doesn't open again. So Spaces keeps its own copy of the file, as it
//! saves the windows (`keep`), and gives it back before it starts (`put_back`).

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

use super::{Browser, BrowserAdapter, ClassPattern, Noted, REGULAR, SessionFile, Window};
use crate::desktop;
use crate::paths;
use crate::state;

const NAME: &str = "firefox";
const PROFILE_LOCK: &str = ".parentlock";

pub static FIREFOX: Firefox = Firefox;

pub struct Firefox;

impl BrowserAdapter for Firefox {
    fn owns_browser(&self, name: &str) -> bool {
        name == NAME
    }

    fn owns_window_class(&self, class: &str) -> bool {
        class == NAME
    }

    fn session_files(&self, pid: u32) -> Vec<SessionFile> {
        session_files(pid)
    }

    fn read_session(&self, file: &SessionFile) -> Vec<Noted> {
        read(file)
    }

    fn window_group(&self, _window: &Window) -> u8 {
        REGULAR
    }

    fn web_app_site<'a>(&self, _class: &'a str) -> Option<&'a str> {
        None
    }

    fn page_title(&self, class: &str, title: &str) -> Option<String> {
        page_title(class, title)
    }

    fn class_pattern(&self, _browser: &Browser) -> ClassPattern {
        ClassPattern::exact(NAME)
    }

    fn browser_command(
        &self,
        browser: &Browser,
        entries: &desktop::Entries,
    ) -> Option<Vec<String>> {
        command(browser, entries)
    }

    fn opens_itself(&self, browser: &Browser) -> bool {
        opens_itself(browser)
    }

    fn restoring(&self, browser: &Browser) -> Vec<Noted> {
        restoring(browser)
    }

    fn keep(&self, browser: &Browser, kept: &Path) -> Result<()> {
        keep(browser, kept)
    }

    fn put_back(&self, browser: &Browser, kept: &Path) -> Result<()> {
        put_back(browser, kept)
    }

    fn start(&self, browser: &Browser, entries: &desktop::Entries) -> Option<Vec<String>> {
        start(browser, entries)
    }
}

/// What it puts after the title of the page a window shows.
const BRAND: &str = " — Mozilla Firefox";

/// The page a window shows, from its title: `<page> — <profile> — Mozilla
/// Firefox`, or without the profile when Firefox's profile manager isn't in
/// use. `None` for a window on no page yet.
fn page_title(class: &str, title: &str) -> Option<String> {
    (class == NAME)
        .then(|| page_of(title, profiles_named()))
        .flatten()
}

fn page_of(title: &str, profile_named: bool) -> Option<String> {
    let rest = title.strip_suffix(BRAND)?;
    let page = if profile_named {
        rest.rsplit_once(" — ")?.0
    } else {
        rest
    };
    Some(page.to_string()).filter(|page| !page.is_empty())
}

/// Whether Firefox's profile manager is in use, which names the profile in
/// each window's title.
fn profiles_named() -> bool {
    [".mozilla/firefox", ".config/mozilla/firefox"]
        .iter()
        .any(|dir| paths::home().join(dir).join("Profile Groups").is_dir())
}

/// The profile a process has locked, if it's a Firefox.
fn profile_of(pid: u32) -> Option<PathBuf> {
    std::fs::read_dir(format!("/proc/{pid}/fd"))
        .ok()?
        .filter_map(|fd| std::fs::read_link(fd.ok()?.path()).ok())
        .find(|target| target.file_name().is_some_and(|name| name == PROFILE_LOCK))
        .and_then(|lock| Some(lock.parent()?.to_path_buf()))
}

fn session_files(pid: u32) -> Vec<SessionFile> {
    profile_of(pid)
        .and_then(|profile| session_file(&profile))
        .into_iter()
        .collect()
}

/// The profile's session file, the one it opens its windows again from as it
/// starts: the one it wrote as it quit, else, as after a crash, the one it
/// kept writing. A running Firefox has moved the first aside.
fn session_file(profile: &Path) -> Option<SessionFile> {
    let path = [
        "sessionstore.jsonlz4",
        "sessionstore-backups/recovery.jsonlz4",
    ]
    .iter()
    .map(|file| profile.join(file))
    .find(|path| path.is_file())?;
    Some(SessionFile {
        path,
        name: NAME,
        profile: profile.to_string_lossy().into_owned(),
        group: REGULAR,
    })
}

fn read(file: &SessionFile) -> Vec<Noted> {
    std::fs::read(&file.path)
        .ok()
        .and_then(|data| decompress(&data))
        .and_then(|text| serde_json::from_slice(&text).ok())
        .map(|session| parse(&session, &file.profile))
        .unwrap_or_default()
}

const MAGIC: &[u8] = b"mozLz40\0";

/// `mozLz40\0`, the size it unpacks to, then an LZ4 block.
fn compress(text: &[u8]) -> Option<Vec<u8>> {
    let mut data = MAGIC.to_vec();
    data.extend(u32::try_from(text.len()).ok()?.to_le_bytes());
    data.extend(lz4_flex::block::compress(text));
    Some(data)
}

fn decompress(data: &[u8]) -> Option<Vec<u8>> {
    let rest = data.strip_prefix(MAGIC)?;
    let (size, block) = rest.split_at_checked(4)?;
    let size = u32::from_le_bytes(size.try_into().ok()?) as usize;
    lz4_flex::block::decompress(block, size).ok()
}

/// The page each of a window's tabs is on, as (URL, title).
fn pages(window: &serde_json::Value) -> Vec<(String, String)> {
    let tabs = window["tabs"].as_array().into_iter().flatten();
    tabs.filter_map(|tab| {
        let index = tab["index"].as_u64()?.checked_sub(1)?;
        let entry = &tab["entries"][index as usize];
        let url = entry["url"].as_str()?.to_string();
        let title = entry["title"].as_str().unwrap_or_default().to_string();
        Some((url, title))
    })
    .collect()
}

/// Its windows, in the order it opens them again, each with the page each
/// tab is on.
fn parse(session: &serde_json::Value, profile: &str) -> Vec<Noted> {
    let windows = session["windows"].as_array().into_iter().flatten();
    windows
        .enumerate()
        .filter_map(|(id, window)| {
            let pages = pages(window);
            let tab = (window["selected"].as_u64().unwrap_or(1) as usize)
                .saturating_sub(1)
                .min(pages.len().checked_sub(1)?);
            Some(Noted {
                id: i32::try_from(id).ok()?,
                title: pages[tab].1.clone(),
                browser: Browser {
                    name: NAME.into(),
                    class: NAME.into(),
                    profile: Some(profile.into()),
                    app: false,
                    urls: pages.into_iter().map(|(url, _)| url).collect(),
                    tab,
                },
            })
        })
        .collect()
}

/// Whether the profile opens its last windows itself as it starts: it's set
/// to, and isn't running.
fn opens_itself(browser: &Browser) -> bool {
    let Some(profile) = browser.profile.as_deref().map(Path::new) else {
        return false;
    };
    // `user.js` is read after `prefs.js`, and wins.
    let pages: Vec<String> = ["prefs.js", "user.js"]
        .iter()
        .filter_map(|file| std::fs::read_to_string(profile.join(file)).ok())
        .flat_map(|text| text.lines().map(str::to_string).collect::<Vec<_>>())
        .filter_map(|line| pref_value(&line, "browser.startup.page"))
        .collect();
    pages.last().is_some_and(|page| page == "3") && !is_running(profile)
}

/// What a `user_pref("<name>", <value>);` line sets the pref to.
fn pref_value(line: &str, name: &str) -> Option<String> {
    let rest = line
        .trim()
        .strip_prefix("user_pref(")?
        .strip_prefix(&format!("\"{name}\""))?;
    let value = rest.trim_start().strip_prefix(',')?.trim();
    Some(value.strip_suffix(");")?.trim().to_string())
}

/// Whether a Firefox has the profile now. Its `lock` links to `<host>:+<pid>`,
/// left behind if it crashed.
fn is_running(profile: &Path) -> bool {
    std::fs::read_link(profile.join("lock")).is_ok_and(|lock| {
        let lock = lock.to_string_lossy();
        let pid = lock.rsplit('+').next().and_then(|pid| pid.parse().ok());
        pid.and_then(profile_of)
            .is_some_and(|locked| locked == profile)
    })
}

/// The windows it opens again itself as it starts, as it last noted them.
fn restoring(browser: &Browser) -> Vec<Noted> {
    browser
        .profile
        .as_deref()
        .and_then(|profile| session_file(Path::new(profile)))
        .map(|file| read(&file))
        .unwrap_or_default()
}

/// Copies the profile's session file to `kept`, when it has written it since.
fn keep(browser: &Browser, kept: &Path) -> Result<()> {
    let Some(file) = browser
        .profile
        .as_deref()
        .and_then(|profile| session_file(Path::new(profile)))
    else {
        return Ok(());
    };
    let modified = |path: &Path| fs::metadata(path).and_then(|m| m.modified()).ok();
    if modified(kept) >= modified(&file.path) {
        return Ok(());
    }
    state::copy_private(&file.path, kept)
}

/// Puts `kept` in place as the file it opens its windows from as it starts,
/// each window titled its own (`titled_apart`). One it wrote as it quit is
/// kept beside it, as `sessionstore.jsonlz4.spaces`.
fn put_back(browser: &Browser, kept: &Path) -> Result<()> {
    let Some(profile) = browser.profile.as_deref().map(Path::new) else {
        return Ok(());
    };
    if !kept.is_file() || !profile.is_dir() {
        return Ok(());
    }
    let file = profile.join("sessionstore.jsonlz4");
    if file.is_file() {
        let aside = profile.join("sessionstore.jsonlz4.spaces");
        fs::rename(&file, &aside).with_context(|| format!("can't move {}", file.display()))?;
    }
    let data = fs::read(kept).with_context(|| format!("can't read {}", kept.display()))?;
    let data = titled_apart(&data).unwrap_or(data);
    state::write_private(&file, &data)
}

/// The session in `data` with each window whose page's noted title another
/// window shares, or that has none, titled with its place: `<title> [<n>]`.
/// Firefox shows that title until the page loads, so restoring can tell the
/// window by it. `None` when every window has a title of its own already.
fn titled_apart(data: &[u8]) -> Option<Vec<u8>> {
    let mut session: serde_json::Value = serde_json::from_slice(&decompress(data)?).ok()?;
    let windows = session["windows"].as_array_mut()?;
    let shown = |window: &serde_json::Value| -> Option<(usize, usize)> {
        let tabs = window["tabs"].as_array()?;
        let tab = (window["selected"].as_u64().unwrap_or(1) as usize)
            .saturating_sub(1)
            .min(tabs.len().checked_sub(1)?);
        let entry = tabs[tab]["index"].as_u64()?.checked_sub(1)? as usize;
        Some((tab, entry))
    };
    let titles: Vec<Option<String>> = windows
        .iter()
        .map(|window| {
            let (tab, entry) = shown(window)?;
            let entry = &window["tabs"][tab]["entries"][entry];
            Some(entry["title"].as_str().unwrap_or_default().to_string())
        })
        .collect();
    let mut changed = false;
    for (n, window) in windows.iter_mut().enumerate() {
        let Some(title) = &titles[n] else {
            continue;
        };
        let shared = titles
            .iter()
            .filter(|other| other.as_ref() == Some(title))
            .count()
            > 1;
        if !title.is_empty() && !shared {
            continue;
        }
        let Some((tab, entry)) = shown(window) else {
            continue;
        };
        let titled = format!("{title} [{}]", n + 1);
        window["tabs"][tab]["entries"][entry]["title"] = titled.trim_start().into();
        changed = true;
    }
    changed.then(|| compress(&serde_json::to_vec(&session).ok()?))?
}

/// The command that starts it, to open its last windows itself.
fn start(browser: &Browser, entries: &desktop::Entries) -> Option<Vec<String>> {
    let profile = browser.profile.as_deref()?;
    let program = entries.program(NAME)?;
    Some(vec![program, "--profile".into(), profile.into()])
}

/// The command that opens a saved window again, on the page that showed, or
/// a new one when it has no pages. When the profile is running already, that
/// Firefox opens it.
fn command(browser: &Browser, entries: &desktop::Entries) -> Option<Vec<String>> {
    let mut argv = vec![entries.program(NAME)?];
    if let Some(profile) = &browser.profile {
        argv.extend(["--profile".into(), profile.clone()]);
    }
    argv.push("--new-window".into());
    if !browser.urls.is_empty() {
        let url = browser.urls.get(browser.tab).filter(|url| is_url(url))?;
        argv.push(url.clone());
    }
    Some(argv)
}

/// Whether it's a page, and can't be taken for an option.
fn is_url(url: &str) -> bool {
    ["http://", "https://", "file://", "about:"]
        .iter()
        .any(|scheme| url.starts_with(scheme))
        && !url.chars().any(char::is_control)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_its_windows_in_order() {
        let session = serde_json::json!({ "windows": [
            { "selected": 2, "tabs": [
                { "index": 1, "entries": [{ "url": "https://a/", "title": "A" }] },
                { "index": 2, "entries": [
                    { "url": "https://b/", "title": "B" },
                    { "url": "https://c/", "title": "C" },
                ] },
            ] },
            { "selected": 1, "tabs": [] },
            { "selected": 1, "tabs": [
                { "index": 1, "entries": [{ "url": "about:blank" }] },
            ] },
        ] });
        let noted = parse(&session, "/p");
        assert_eq!(noted.len(), 2);
        assert_eq!((noted[0].id, noted[0].title.as_str()), (0, "C"));
        assert_eq!(noted[0].browser.urls, ["https://a/", "https://c/"]);
        assert_eq!(noted[0].browser.tab, 1);
        assert_eq!(noted[0].browser.profile.as_deref(), Some("/p"));
        assert_eq!((noted[1].id, noted[1].title.as_str()), (2, ""));
    }

    #[test]
    fn keeps_a_copy_and_puts_it_back() {
        let dir = tempfile::tempdir().unwrap();
        let profile = dir.path().join("profile");
        fs::create_dir_all(profile.join("sessionstore-backups")).unwrap();
        let recovery = profile.join("sessionstore-backups/recovery.jsonlz4");
        fs::write(&recovery, "all open").unwrap();
        let kept = dir.path().join("kept");
        let browser = Browser {
            name: NAME.into(),
            class: NAME.into(),
            profile: Some(profile.to_string_lossy().into()),
            app: false,
            urls: Vec::new(),
            tab: 0,
        };
        keep(&browser, &kept).unwrap();
        assert_eq!(fs::read_to_string(&kept).unwrap(), "all open");
        // As it quits, having had windows closed one by one.
        fs::write(profile.join("sessionstore.jsonlz4"), "some closed").unwrap();
        put_back(&browser, &kept).unwrap();
        let read = |file: &str| fs::read_to_string(profile.join(file)).unwrap();
        assert_eq!(read("sessionstore.jsonlz4"), "all open");
        assert_eq!(read("sessionstore.jsonlz4.spaces"), "some closed");
    }

    #[test]
    fn titles_windows_apart() {
        let window = |title: Option<&str>| {
            let mut entry = serde_json::json!({ "url": "https://a/" });
            if let Some(title) = title {
                entry["title"] = title.into();
            }
            serde_json::json!({ "selected": 1, "tabs": [{ "index": 1, "entries": [entry] }] })
        };
        let session = serde_json::json!({ "windows": [
            window(Some("Jira")),
            window(Some("Toggl")),
            window(Some("Jira")),
            window(None),
            { "selected": 1, "tabs": [] },
        ] });
        let data = compress(&serde_json::to_vec(&session).unwrap()).unwrap();
        let apart = titled_apart(&data).unwrap();
        let session = serde_json::from_slice(&decompress(&apart).unwrap()).unwrap();
        let titles: Vec<String> = parse(&session, "/p").into_iter().map(|n| n.title).collect();
        assert_eq!(titles, ["Jira [1]", "Toggl", "Jira [3]", "[4]"]);

        let session = serde_json::json!({ "windows": [window(Some("Jira"))] });
        let data = compress(&serde_json::to_vec(&session).unwrap()).unwrap();
        assert_eq!(titled_apart(&data), None, "titled apart already");
        assert_eq!(titled_apart(b"not a session"), None);
    }

    #[test]
    fn tells_the_page_from_the_window_title() {
        let title = "Notes — a — b — work — Mozilla Firefox";
        assert_eq!(page_of(title, true).as_deref(), Some("Notes — a — b"));
        assert_eq!(
            page_of(title, false).as_deref(),
            Some("Notes — a — b — work")
        );
        // On no page yet.
        assert_eq!(page_of("work — Mozilla Firefox", true), None);
        assert_eq!(page_of("Mozilla Firefox", false), None);
    }

    #[test]
    fn reads_a_pref() {
        let line = r#"user_pref("browser.startup.page", 3);"#;
        assert_eq!(pref_value(line, "browser.startup.page"), Some("3".into()));
        assert_eq!(pref_value(line, "browser.startup"), None);
    }

    #[test]
    fn unpacks_its_files() {
        let text = br#"{"windows":[]}"#;
        assert_eq!(
            decompress(&compress(text).unwrap()).as_deref(),
            Some(&text[..])
        );
    }

    #[test]
    fn opens_a_window_on_the_page_that_showed() {
        let browser = Browser {
            name: NAME.into(),
            class: NAME.into(),
            profile: Some("/p/it's".into()),
            app: false,
            urls: vec!["https://a/".into(), "https://b/".into()],
            tab: 1,
        };
        let entries = desktop::Entries::from_entries([desktop::Entry {
            id: NAME.into(),
            exec: Some("/usr/lib/firefox/firefox %u".into()),
            ..Default::default()
        }]);
        assert_eq!(
            command(&browser, &entries).unwrap(),
            [
                "/usr/lib/firefox/firefox",
                "--profile",
                "/p/it's",
                "--new-window",
                "https://b/"
            ]
        );
        assert_eq!(
            start(&browser, &entries).unwrap(),
            ["/usr/lib/firefox/firefox", "--profile", "/p/it's"]
        );
        let new = Browser {
            profile: None,
            urls: Vec::new(),
            ..browser.clone()
        };
        assert_eq!(
            command(&new, &entries).unwrap(),
            ["/usr/lib/firefox/firefox", "--new-window"]
        );
        let unopenable = Browser {
            urls: vec!["javascript:x".into()],
            tab: 0,
            ..browser.clone()
        };
        assert_eq!(command(&unopenable, &entries), None);
        let none = desktop::Entries::from_entries([]);
        assert_eq!(command(&browser, &none), None, "not installed");
    }
}
