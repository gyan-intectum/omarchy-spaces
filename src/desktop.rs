//! Desktop entries: mapping a window's class to its desktop entry ID, and
//! reading what an entry runs, following XDG data-directory precedence.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::SystemTime;

use crate::paths;

/// Parsed fields from the `[Desktop Entry]` section of a `.desktop` file.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Entry {
    pub id: String,
    pub startup_wm_class: Option<String>,
    pub hidden: bool,
    pub terminal: bool,
    pub exec: Option<String>,
    pub icon: Option<String>,
}

/// Desktop entries indexed by ID, with higher-precedence XDG data directories
/// winning (so a user's `Hidden=true` masks the system's entry).
#[derive(Debug, Clone, Default)]
pub struct Entries {
    by_id: BTreeMap<String, Entry>,
}

impl Entries {
    /// Loads desktop entries from `$XDG_DATA_HOME` and `$XDG_DATA_DIRS`.
    pub fn load() -> Self {
        Self::from_dirs(&data_dirs())
    }

    /// Loads desktop entries from the given XDG data directories, in
    /// precedence order (highest first).
    pub fn from_dirs(dirs: &[PathBuf]) -> Self {
        let mut by_id = BTreeMap::new();
        for dir in dirs {
            let Ok(files) = std::fs::read_dir(dir.join("applications")) else {
                continue;
            };
            for file in files.flatten() {
                let Some(id) = file
                    .file_name()
                    .to_str()
                    .and_then(|name| name.strip_suffix(".desktop"))
                    .map(str::to_string)
                else {
                    continue;
                };
                if by_id.contains_key(&id) {
                    continue;
                }
                let Ok(text) = std::fs::read_to_string(file.path()) else {
                    continue;
                };
                by_id.insert(id.clone(), parse_entry(id, &text));
            }
        }
        Self { by_id }
    }

    /// Builds an in-memory set of entries (for unit tests).
    #[cfg(test)]
    pub fn from_entries(entries: impl IntoIterator<Item = Entry>) -> Self {
        let mut by_id = BTreeMap::new();
        for entry in entries {
            by_id.entry(entry.id.clone()).or_insert(entry);
        }
        Self { by_id }
    }

    /// The desktop entry ID matching a window's class: `StartupWMClass` first,
    /// then entry ID (both case-insensitive), skipping `Hidden=true` entries,
    /// `Terminal=true` entries, and `TerminalEmulator` categories.
    pub fn of_class(&self, class: &str) -> Option<&str> {
        if class.is_empty() {
            return None;
        }
        let usable = |entry: &&Entry| !entry.hidden && !entry.terminal;
        let by_wm_class = self.by_id.values().filter(usable).find(|entry| {
            entry
                .startup_wm_class
                .as_deref()
                .is_some_and(|wm| wm.eq_ignore_ascii_case(class))
        });
        let by_id = || {
            self.by_id
                .values()
                .filter(usable)
                .find(|entry| entry.id.eq_ignore_ascii_case(class))
        };
        by_wm_class.or_else(by_id).map(|entry| entry.id.as_str())
    }

    /// Whether `id` exists and is not `Hidden=true`.
    pub fn is_valid(&self, id: &str) -> bool {
        self.by_id.get(id).is_some_and(|entry| !entry.hidden)
    }

    /// The program (first argument of `Exec=`) of a non-hidden entry.
    pub fn program(&self, id: &str) -> Option<String> {
        let exec = self
            .by_id
            .get(id)
            .filter(|entry| !entry.hidden)?
            .exec
            .as_deref()?;
        first_exec_arg(exec)
    }

    /// The icon of a non-hidden entry, by its name in the icon theme or path.
    pub fn icon(&self, id: &str) -> Option<&str> {
        self.by_id
            .get(id)
            .filter(|entry| !entry.hidden)?
            .icon
            .as_deref()
    }
}

/// Caches desktop entries and reloads only when any `applications/` directory's
/// modification time changes.
#[derive(Debug, Default)]
pub struct Cache {
    entries: Entries,
    stamps: Vec<Option<SystemTime>>,
}

impl Cache {
    pub fn load() -> Self {
        let dirs = data_dirs();
        Self {
            stamps: app_dir_stamps(&dirs),
            entries: Entries::from_dirs(&dirs),
        }
    }

    pub fn refresh(&mut self) {
        let dirs = data_dirs();
        let stamps = app_dir_stamps(&dirs);
        if stamps != self.stamps {
            self.stamps = stamps;
            self.entries = Entries::from_dirs(&dirs);
        }
    }

    pub fn entries(&self) -> &Entries {
        &self.entries
    }
}

fn app_dir_stamps(dirs: &[PathBuf]) -> Vec<Option<SystemTime>> {
    dirs.iter()
        .map(|dir| {
            std::fs::metadata(dir.join("applications"))
                .and_then(|m| m.modified())
                .ok()
        })
        .collect()
}

/// Parses only the `[Desktop Entry]` section in one pass.
fn parse_entry(id: String, text: &str) -> Entry {
    let mut entry = Entry {
        id,
        ..Default::default()
    };
    let mut in_entry = false;
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            if line == "[Desktop Entry]" {
                in_entry = true;
                continue;
            }
            if in_entry {
                break;
            }
            continue;
        }
        if !in_entry {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim();
        let value = value.trim();
        match key {
            "StartupWMClass" if !value.is_empty() => {
                entry.startup_wm_class = Some(value.to_string());
            }
            "Hidden" => {
                entry.hidden = value == "true";
            }
            "Terminal" if value == "true" => {
                entry.terminal = true;
            }
            "Categories" if value.split(';').any(|cat| cat == "TerminalEmulator") => {
                entry.terminal = true;
            }
            "Exec" if !value.is_empty() => {
                entry.exec = Some(value.to_string());
            }
            "Icon" if !value.is_empty() => {
                entry.icon = Some(value.to_string());
            }
            _ => {}
        }
    }
    entry
}

/// First argument of a Desktop Entry `Exec=` line, handling double quotes and
/// backslash escapes per the XDG Desktop Entry spec.
fn first_exec_arg(exec: &str) -> Option<String> {
    let mut chars = exec.trim_start().chars();
    let first = chars.next()?;
    let mut out = String::new();
    if first == '"' {
        while let Some(c) = chars.next() {
            match c {
                '\\' => {
                    if let Some(escaped) = chars.next() {
                        out.push(escaped);
                    }
                }
                '"' => break,
                _ => out.push(c),
            }
        }
    } else {
        out.push(first);
        for c in chars {
            if c.is_whitespace() {
                break;
            }
            out.push(c);
        }
    }
    (!out.is_empty()).then_some(out)
}

fn data_dirs() -> Vec<PathBuf> {
    let home = std::env::var_os("XDG_DATA_HOME")
        .filter(|dir| !dir.is_empty())
        .map_or_else(|| paths::home().join(".local/share"), PathBuf::from);
    let system = std::env::var_os("XDG_DATA_DIRS")
        .filter(|dirs| !dirs.is_empty())
        .unwrap_or_else(|| "/usr/local/share:/usr/share".into());
    std::iter::once(home)
        .chain(std::env::split_paths(&system))
        .collect()
}

/// Convenience for reading an entry's program from a single directory in tests.
#[cfg(test)]
fn program_in(dir: &std::path::Path, id: &str) -> Option<String> {
    Entries::from_dirs(&[dir.to_path_buf()]).program(id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn write_entry(dir: &Path, id: &str, body: &str) {
        let apps = dir.join("applications");
        std::fs::create_dir_all(&apps).unwrap();
        std::fs::write(apps.join(format!("{id}.desktop")), body).unwrap();
    }

    #[test]
    fn reads_only_desktop_entry_section_and_programs() {
        let dir = tempfile::tempdir().unwrap();
        write_entry(
            dir.path(),
            "web",
            "[Desktop Entry]\nTryExec=no\nExec=/opt/web --flag %U\nIcon=web-browser\n\
             [Desktop Action new]\nExec=/opt/other\nIcon=other\nHidden=true\nTerminal=true\n",
        );
        write_entry(
            dir.path(),
            "spaced",
            "[Desktop Entry]\nExec=\"/opt/my app/bin\" %U\n",
        );
        let entries = Entries::from_dirs(&[dir.path().to_path_buf()]);
        assert_eq!(entries.program("web").as_deref(), Some("/opt/web"));
        assert_eq!(entries.icon("web"), Some("web-browser"));
        assert_eq!(entries.program("spaced").as_deref(), Some("/opt/my app/bin"));
        assert_eq!(entries.icon("spaced"), None);
        assert_eq!(program_in(dir.path(), "none"), None);
        assert!(entries.is_valid("web"), "action's Hidden=true is ignored");
        assert_eq!(entries.of_class("web"), Some("web"));
    }

    #[test]
    fn tells_an_apps_entry_by_class_and_skips_hidden_and_terminals() {
        let dir = tempfile::tempdir().unwrap();
        write_entry(
            dir.path(),
            "obsidian",
            "[Desktop Entry]\nExec=obsidian\nStartupWMClass=md.obsidian.Obsidian\n",
        );
        write_entry(
            dir.path(),
            "org.gnome.Nautilus",
            "[Desktop Entry]\nExec=nautilus\n",
        );
        write_entry(
            dir.path(),
            "gone",
            "[Desktop Entry]\nExec=gone\nHidden=true\n",
        );
        write_entry(
            dir.path(),
            "foot",
            "[Desktop Entry]\nExec=foot\nCategories=System;TerminalEmulator;\n",
        );
        write_entry(
            dir.path(),
            "htop",
            "[Desktop Entry]\nExec=htop\nTerminal=true\n",
        );
        let entries = Entries::from_dirs(&[dir.path().to_path_buf()]);
        assert_eq!(entries.of_class("md.obsidian.Obsidian"), Some("obsidian"));
        assert_eq!(
            entries.of_class("org.gnome.nautilus"),
            Some("org.gnome.Nautilus")
        );
        assert_eq!(entries.of_class("gone"), None);
        assert!(!entries.is_valid("gone"));
        assert_eq!(entries.of_class("foot"), None, "a terminal emulator");
        assert_eq!(entries.of_class("htop"), None, "Terminal=true");
        assert_eq!(entries.of_class("nothing"), None);
        assert_eq!(entries.of_class(""), None);
    }

    #[test]
    fn user_hidden_entry_masks_system_entry() {
        let user = tempfile::tempdir().unwrap();
        let system = tempfile::tempdir().unwrap();
        write_entry(
            system.path(),
            "files",
            "[Desktop Entry]\nExec=/usr/bin/files\nIcon=system-file-manager\nStartupWMClass=Files\n",
        );
        write_entry(
            user.path(),
            "files",
            "[Desktop Entry]\nHidden=true\n",
        );
        let entries = Entries::from_dirs(&[user.path().to_path_buf(), system.path().to_path_buf()]);
        assert!(!entries.is_valid("files"));
        assert_eq!(entries.of_class("Files"), None);
        assert_eq!(entries.of_class("files"), None);
        assert_eq!(entries.program("files"), None);
        assert_eq!(entries.icon("files"), None);
    }
}
