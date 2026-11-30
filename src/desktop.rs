//! Desktop entries: what starts an app, and its icon, as the system has it.

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::SystemTime;

use crate::paths;

/// The program the app's desktop entry runs, as `omarchy-launch-browser` reads
/// it: yours before the system's.
pub fn program(name: &str) -> Option<String> {
    data_dirs().iter().find_map(|dir| program_in(dir, name))
}

/// The command the app's desktop entry runs, less what a launcher fills in
/// (`%U`, `%f`, …): yours before the system's.
pub fn command(name: &str) -> Option<String> {
    let exec = data_dirs()
        .iter()
        .find_map(|dir| key_in(dir, name, "Exec"))?;
    Some(without_field_codes(&exec))
}

/// The desktop entry of the app whose windows have `class`: the one that says
/// so (`StartupWMClass`), else the one by that name. Yours before the
/// system's. Not a terminal's: their windows are terminals.
pub fn of_class(class: &str) -> Option<String> {
    // Read again only once one of their folders changes.
    type Read = (Vec<Option<SystemTime>>, Vec<Entry>);
    static READ: Mutex<Option<Read>> = Mutex::new(None);
    let dirs = data_dirs();
    let changed: Vec<Option<SystemTime>> = dirs
        .iter()
        .map(|dir| {
            std::fs::metadata(dir.join("applications"))
                .and_then(|m| m.modified())
                .ok()
        })
        .collect();
    let mut read = READ.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    if read.as_ref().is_none_or(|(when, _)| *when != changed) {
        let mut entries: Vec<Entry> = Vec::new();
        for entry in dirs.iter().flat_map(|dir| entries_in(dir)) {
            if !entries.iter().any(|known| known.name == entry.name) {
                entries.push(entry);
            }
        }
        *read = Some((changed, entries));
    }
    let (_, entries) = read.as_ref()?;
    entry_of(entries, class)
}

/// A desktop entry, by its name, and the class of its app's windows if it
/// says.
struct Entry {
    name: String,
    class: Option<String>,
    /// Whether it's been taken away (`Hidden=true`), as one of yours can do
    /// to the system's.
    hidden: bool,
    terminal: bool,
}

fn entry_of(entries: &[Entry], class: &str) -> Option<String> {
    let says = entries.iter().find(|entry| {
        entry
            .class
            .as_deref()
            .is_some_and(|said| said.eq_ignore_ascii_case(class))
    });
    let named = || {
        entries
            .iter()
            .find(|entry| entry.name.eq_ignore_ascii_case(class))
    };
    says.or_else(named)
        .filter(|entry| !entry.hidden && !entry.terminal)
        .map(|entry| entry.name.clone())
}

fn entries_in(dir: &Path) -> Vec<Entry> {
    let Ok(files) = std::fs::read_dir(dir.join("applications")) else {
        return Vec::new();
    };
    files
        .flatten()
        .filter_map(|file| {
            let name = file
                .file_name()
                .to_str()?
                .strip_suffix(".desktop")?
                .to_string();
            Some(Entry {
                class: key_in(dir, &name, "StartupWMClass"),
                hidden: key_in(dir, &name, "Hidden").as_deref() == Some("true"),
                terminal: key_in(dir, &name, "Categories").is_some_and(|categories| {
                    categories.split(';').any(|c| c == "TerminalEmulator")
                }),
                name,
            })
        })
        .collect()
}

/// The command in an entry's `Exec`, less the field codes a launcher would
/// fill in.
fn without_field_codes(exec: &str) -> String {
    exec.split_whitespace()
        .filter(|word| !(word.len() == 2 && word.starts_with('%') && word != &"%%"))
        .map(|word| word.replace("%%", "%"))
        .collect::<Vec<_>>()
        .join(" ")
}

/// The icon of the app's desktop entry, by its name in the icon theme or its
/// path: yours before the system's.
pub fn icon(name: &str) -> Option<String> {
    data_dirs().iter().find_map(|dir| key_in(dir, name, "Icon"))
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

fn program_in(dir: &Path, name: &str) -> Option<String> {
    let exec = key_in(dir, name, "Exec")?;
    let program = exec.split_whitespace().next()?;
    Some(program.trim_matches('"').to_string())
}

/// A key's value in the app's own entry, before its actions'.
fn key_in(dir: &Path, name: &str, key: &str) -> Option<String> {
    let entry = dir.join(format!("applications/{name}.desktop"));
    let text = std::fs::read_to_string(entry).ok()?;
    let value = text
        .lines()
        .find_map(|line| line.strip_prefix(key)?.strip_prefix('='))?;
    Some(value.trim().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_what_an_entry_runs() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("applications")).unwrap();
        std::fs::write(
            dir.path().join("applications/web.desktop"),
            "[Desktop Entry]\nTryExec=no\nExec=/opt/web --flag %U\nIcon=web-browser\n\
             [Desktop Action new]\nExec=/opt/other\nIcon=other\n",
        )
        .unwrap();
        assert_eq!(program_in(dir.path(), "web"), Some("/opt/web".into()));
        assert_eq!(program_in(dir.path(), "none"), None);
        let icon = key_in(dir.path(), "web", "Icon");
        assert_eq!(icon.as_deref(), Some("web-browser"));
        assert_eq!(
            without_field_codes("/opt/web --flag %U --rate 50%% %f"),
            "/opt/web --flag --rate 50%"
        );
    }

    #[test]
    fn tells_an_apps_entry_by_its_windows_class() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("applications")).unwrap();
        let write = |name: &str, text: &str| {
            let file = dir.path().join(format!("applications/{name}.desktop"));
            std::fs::write(file, format!("[Desktop Entry]\n{text}")).unwrap();
        };
        write(
            "obsidian",
            "Exec=obsidian\nStartupWMClass=md.obsidian.Obsidian\n",
        );
        write("org.gnome.Nautilus", "Exec=nautilus\n");
        write("gone", "Exec=gone\nHidden=true\n");
        write("foot", "Exec=foot\nCategories=System;TerminalEmulator;\n");
        let entries = entries_in(dir.path());
        let of = |class| entry_of(&entries, class);
        assert_eq!(of("md.obsidian.Obsidian").as_deref(), Some("obsidian"));
        assert_eq!(
            of("org.gnome.nautilus").as_deref(),
            Some("org.gnome.Nautilus")
        );
        assert_eq!(of("gone"), None);
        assert_eq!(of("foot"), None, "a terminal");
        assert_eq!(of("nothing"), None);
    }
}
