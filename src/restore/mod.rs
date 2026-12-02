//! Capturing the running desktop into a `Session` (`session_of`) and opening a
//! saved session back up after a restart (`restore`), in separate steps:
//!
//! - `capture`: what to save of each window.
//! - `plan`: how to reopen each saved window, as a `Launch` or a `Skip`.
//! - `lanes`: starting windows, and matching each that opens to its place.
//! - `restoring`: a space being restored, revealing each tab whole.
//! - `run`: `space restore` itself, driving the rest.
//! - `strays`: bringing out windows a restore left out of sight.

mod capture;
mod lanes;
mod plan;
mod restoring;
mod run;
mod strays;

use std::path::{Path, PathBuf};

use crate::paths;

pub(crate) use capture::{known_browsers, session_layout, session_of, session_window};
pub use run::restore;
pub(crate) use strays::{bring_out_strays, opens_out_of_sight};

/// Where restored windows wait out of sight until their tab is shown whole:
/// here for terminals, or `<HIDDEN>-<n>` for each class lane.
const HIDDEN: &str = "special:omarchy-spaces";

/// Prefix of Hyprland runtime window rules owned by whoever holds the restore
/// lock.
const RESTORE_RULE_PREFIX: &str = "omarchy-spaces-restore-";

/// Whether a workspace is one where restored windows wait out of sight.
fn is_hidden(workspace: &str) -> bool {
    workspace
        .strip_prefix(HIDDEN)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('-'))
}

/// Says a restore is running until dropped, by a file naming this process,
/// for `space events`.
struct Running(PathBuf);

impl Running {
    /// `None` when the file can't be written: the restore goes on without it.
    fn mark(path: &Path) -> Option<Self> {
        let pid = std::process::id();
        let started = space_session::process_started(pid)?;
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).ok()?;
        }
        std::fs::write(path, format!("{pid} {started}\n")).ok()?;
        Some(Self(path.to_path_buf()))
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Whether a `space restore` is opening a saved session now.
pub(crate) fn running() -> bool {
    running_at(&paths::restoring_file())
}

/// Whether the file at `path` names a live process. One a restore that was
/// killed left behind names a process that's gone, or a newer one with the
/// same id, which started later.
fn running_at(path: &Path) -> bool {
    let Ok(text) = std::fs::read_to_string(path) else {
        return false;
    };
    let mut parts = text.split_whitespace();
    let (Some(pid), Some(started)) = (parts.next().and_then(|p| p.parse().ok()), parts.next())
    else {
        return false;
    };
    space_session::process_started(pid).as_deref() == Some(started)
}

#[cfg(test)]
pub(super) fn test_entries() -> crate::desktop::Entries {
    crate::desktop::Entries::from_entries([
        crate::desktop::Entry {
            id: "chromium".into(),
            exec: Some("/usr/bin/chromium %U".into()),
            ..Default::default()
        },
        crate::desktop::Entry {
            id: "files".into(),
            startup_wm_class: Some("Files".into()),
            exec: Some("/usr/bin/files %U".into()),
            ..Default::default()
        },
        crate::desktop::Entry {
            id: "org.pwmt.zathura".into(),
            exec: Some("/usr/bin/zathura %f".into()),
            ..Default::default()
        },
        crate::desktop::Entry {
            id: "hidden-app".into(),
            hidden: true,
            exec: Some("/usr/bin/hidden".into()),
            ..Default::default()
        },
    ])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::wait_for_window_or_abort;

    #[test]
    fn says_a_restore_is_running_while_marked() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("restoring");
        assert!(!running_at(&path));
        let running = Running::mark(&path).unwrap();
        assert!(running_at(&path));
        drop(running);
        assert!(!running_at(&path), "the mark goes when the restore ends");

        // One left by a restore that was killed doesn't count.
        let pid = std::process::id();
        std::fs::write(&path, format!("{pid} 1\n")).unwrap();
        assert!(!running_at(&path), "same pid, other start time");
        std::fs::write(&path, "garbage").unwrap();
        assert!(!running_at(&path));
    }

    #[test]
    fn wait_for_window_aborts_immediately_when_signal_fires() {
        let (_tx, rx) = std::sync::mpsc::channel::<String>();
        let started = std::time::Instant::now();
        let found = wait_for_window_or_abort(
            &rx,
            "s1:1",
            std::time::Duration::from_secs(5),
            |_| true,
            || true,
        );
        assert_eq!(found, None);
        assert!(
            started.elapsed() < std::time::Duration::from_millis(500),
            "expected immediate abort, took {:?}",
            started.elapsed()
        );
    }
}
