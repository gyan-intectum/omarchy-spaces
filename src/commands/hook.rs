//! `space browser --hook`: has links from other apps open in the space you are
//! in, by taking the place of Omarchy's `omarchy-browser.desktop`.
//!
//! Omarchy lists that entry as the handler of web links
//! (`~/.config/hyprland-mimeapps.list`), and it runs `omarchy-launch-browser`.
//! A copy of it in your own data folder runs `space browser` instead. Omarchy
//! never takes it for the default browser (`omarchy-cmd-default-browser` skips
//! it), so the real browser stays the default, Super+B and web apps are as they
//! were, and `omarchy-launch-browser`, which `space browser` falls back to,
//! can't lead back here. No setting of yours (`mimeapps.list`) is touched.
//!
//! What was there goes to `<state>/omarchy-browser.desktop.orig` (or a note
//! that there was nothing), for `--unhook` to put back exactly.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

use crate::browser::desktop;
use crate::paths;
use crate::state;

const ENTRY: &str = "omarchy-browser.desktop";

/// A line that says the entry is ours, as opposed to Omarchy's own.
const MARK: &str = "X-Omarchy-Spaces-Hook=true";

/// Where the entry that was there is kept, and the note that there was none.
const KEPT: &str = "omarchy-browser.desktop.orig";
const NONE: &str = "omarchy-browser.desktop.none";

pub fn hook() -> Result<()> {
    let entry = desktop::data_home().join("applications").join(ENTRY);
    let program = installed_path()?;
    let says = hook_in(&entry, &paths::state_dir(), &program)?;
    println!("{says}");
    Ok(())
}

pub fn unhook() -> Result<()> {
    let entry = desktop::data_home().join("applications").join(ENTRY);
    let system = std::env::var_os("OMARCHY_PATH")
        .filter(|dir| !dir.is_empty())
        .map_or_else(|| PathBuf::from("/usr/share/omarchy"), PathBuf::from);
    println!("{}", unhook_in(&entry, &paths::state_dir(), &system)?);
    Ok(())
}

/// Where apps are to find `space`: the path it was run by, or else the first
/// on `PATH`, not what a link resolves to (a build folder, say).
fn installed_path() -> Result<PathBuf> {
    let invoked = std::env::args_os().next().map(PathBuf::from);
    let found = invoked
        .filter(|p| p.is_absolute() && p.is_file())
        .or_else(|| {
            let path = std::env::var_os("PATH")?;
            std::env::split_paths(&path)
                .map(|dir| dir.join("space"))
                .find(|p| p.is_absolute() && p.is_file())
        })
        .or_else(|| std::env::current_exe().ok())
        .context("can't tell where `space` is installed")?;
    Ok(found)
}

/// What the entry runs: this program by its path, as apps that open links
/// needn't have `~/.local/bin` on their path. One link to a process, after `--`
/// so that it can't be taken for an option.
fn exec(program: &Path) -> Result<String> {
    let path = program
        .to_str()
        .filter(|p| {
            p.starts_with('/')
                && p.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"/._-+".contains(&b))
        })
        .with_context(|| {
            format!(
                "{} has characters a desktop entry's Exec line needs quoting for: \
                 install `space` where its path is plain (such as ~/.local/bin)",
                program.display()
            )
        })?;
    Ok(format!("{path} browser -- %u"))
}

fn content(program: &Path) -> Result<String> {
    Ok(format!(
        "[Desktop Entry]\nVersion=1.0\nName=Browser\n\
         Comment=Open links in the browser window of the space you are in\n\
         Exec={}\nIcon=omarchy-browser\nTerminal=false\nType=Application\n\
         Categories=Network;WebBrowser;\n\
         MimeType=x-scheme-handler/http;x-scheme-handler/https;\n{MARK}\n",
        exec(program)?
    ))
}

fn is_ours(entry: &Path) -> bool {
    fs::read_to_string(entry).is_ok_and(|text| text.lines().any(|line| line == MARK))
}

fn hook_in(entry: &Path, state_dir: &Path, program: &Path) -> Result<String> {
    let text = content(program)?;
    let (kept, none): (PathBuf, PathBuf) = (state_dir.join(KEPT), state_dir.join(NONE));
    if !is_ours(entry) {
        // Whatever is there now is what to put back: Omarchy may have written
        // its own again since.
        let _ = fs::remove_file(&kept);
        let _ = fs::remove_file(&none);
        if entry.exists() {
            fs::create_dir_all(state_dir)?;
            fs::copy(entry, &kept)
                .with_context(|| format!("can't keep {} for later", entry.display()))?;
        } else {
            state::write_atomic(&none, "")?;
        }
    }
    state::write_atomic(entry, &text)?;
    Ok(format!(
        "Links from other apps now open in the space you are in, through {}.\n\
         Undo it with `space browser --unhook`. An Omarchy update may put its own entry back: \
         run `space browser --hook` again then.",
        entry.display()
    ))
}

fn unhook_in(entry: &Path, state_dir: &Path, system: &Path) -> Result<String> {
    let (kept, none) = (state_dir.join(KEPT), state_dir.join(NONE));
    if !is_ours(entry) {
        // Not ours: Omarchy's own is back, or was never replaced. What was kept
        // is of no use to it.
        let _ = fs::remove_file(&kept);
        let _ = fs::remove_file(&none);
        return Ok(format!("{} isn't Spaces', so it stays.", entry.display()));
    }
    let says = if kept.exists() {
        fs::rename(&kept, entry).or_else(|_| {
            fs::copy(&kept, entry)?;
            fs::remove_file(&kept)
        })?;
        format!("{} is as it was.", entry.display())
    } else if none.exists() {
        fs::remove_file(entry)?;
        format!("{} is gone, as it was before.", entry.display())
    } else {
        // Neither: what was there isn't known, so not that it was none.
        let own = system.join("applications").join(ENTRY);
        if own.is_file() {
            fs::copy(&own, entry)?;
            format!(
                "Nothing was kept, so {} is Omarchy's own, from {}.",
                entry.display(),
                own.display()
            )
        } else {
            return Ok(format!(
                "Nothing was kept and Omarchy's own isn't at {}, so {} stays as Spaces made it: \
                 delete it, or copy Omarchy's, to send links the old way.",
                own.display(),
                entry.display()
            ));
        }
    };
    let _ = fs::remove_file(&none);
    Ok(says)
}

#[cfg(test)]
mod tests {
    use super::*;

    const OMARCHY: &str = "[Desktop Entry]\nExec=omarchy-launch-browser %U\n";
    const SPACE: &str = "/h/.local/bin/space";

    fn dirs() -> (tempfile::TempDir, PathBuf, PathBuf, PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let entry = tmp.path().join("data/applications").join(ENTRY);
        fs::create_dir_all(entry.parent().unwrap()).unwrap();
        let state = tmp.path().join("state");
        let system = tmp.path().join("omarchy");
        (tmp, entry, state, system)
    }

    fn hook(entry: &Path, state: &Path) {
        hook_in(entry, state, Path::new(SPACE)).unwrap();
    }

    #[test]
    fn takes_the_place_of_the_entry_and_puts_it_back_exactly() {
        let (_tmp, entry, state, system) = dirs();
        fs::write(&entry, OMARCHY).unwrap();
        hook(&entry, &state);
        let text = fs::read_to_string(&entry).unwrap();
        assert!(
            text.contains("Exec=/h/.local/bin/space browser -- %u\n"),
            "{text}"
        );
        assert!(text.contains("x-scheme-handler/https"));
        // Again: what was kept stays Omarchy's, not ours.
        hook(&entry, &state);
        assert!(
            fs::read_to_string(&entry)
                .unwrap()
                .contains("browser -- %u")
        );
        unhook_in(&entry, &state, &system).unwrap();
        assert_eq!(fs::read_to_string(&entry).unwrap(), OMARCHY);
        assert!(!state.join(KEPT).exists());
    }

    #[test]
    fn with_no_entry_before_there_is_none_after() {
        let (_tmp, entry, state, system) = dirs();
        hook(&entry, &state);
        assert!(entry.exists());
        unhook_in(&entry, &state, &system).unwrap();
        assert!(!entry.exists());
        assert!(!state.join(NONE).exists());
    }

    #[test]
    fn with_nothing_kept_it_is_omarchys_own_or_stays() {
        let (_tmp, entry, state, system) = dirs();
        hook(&entry, &state);
        // Both notes lost: it isn't known there was none.
        fs::remove_file(state.join(NONE)).unwrap();
        let says = unhook_in(&entry, &state, &system).unwrap();
        assert!(entry.exists() && says.contains("stays"), "{says}");
        assert!(!says.contains("as it was"));
        fs::create_dir_all(system.join("applications")).unwrap();
        fs::write(system.join("applications").join(ENTRY), OMARCHY).unwrap();
        unhook_in(&entry, &state, &system).unwrap();
        assert_eq!(fs::read_to_string(&entry).unwrap(), OMARCHY);
    }

    #[test]
    fn leaves_an_entry_that_is_not_ours() {
        let (_tmp, entry, state, system) = dirs();
        fs::write(&entry, OMARCHY).unwrap();
        hook(&entry, &state);
        // An Omarchy update wrote its own over it.
        fs::write(
            &entry,
            "[Desktop Entry]\nExec=omarchy-launch-browser --new %U\n",
        )
        .unwrap();
        unhook_in(&entry, &state, &system).unwrap();
        assert!(fs::read_to_string(&entry).unwrap().contains("--new"));
        assert!(!state.join(KEPT).exists());
        // Hooking again keeps that one.
        hook(&entry, &state);
        unhook_in(&entry, &state, &system).unwrap();
        assert!(fs::read_to_string(&entry).unwrap().contains("--new"));
    }

    #[test]
    fn runs_space_by_a_path_only_when_it_is_plain() {
        assert_eq!(
            exec(Path::new("/h/.local/bin/space")).unwrap(),
            "/h/.local/bin/space browser -- %u"
        );
        for odd in ["/a/b c/space", "rel/space", "/a/\"x\"/space", "/a/$b/space"] {
            let e = exec(Path::new(odd)).unwrap_err();
            assert!(format!("{e:#}").contains("quoting"), "{odd}");
        }
    }
}
