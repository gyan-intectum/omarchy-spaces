//! Terminals: saved by their folder and any agent's conversation in them, and
//! opened again in it, picking the conversation up, as their space opens.

use std::path::Path;
use std::sync::OnceLock;

use super::{Adapter, Seen};
use crate::config::Config;
use crate::folder::Folder;
use crate::launch;
use crate::live::SpaceWindow;
use crate::session::{self, WindowKind};
use crate::shell;
use crate::terminal;

pub(super) static TERMINAL: Terminal = Terminal;

pub(super) struct Terminal;

impl Adapter for Terminal {
    fn save(&self, window: &SpaceWindow, seen: &Seen) -> Option<WindowKind> {
        let terminals = seen.live.terminals.get(&window.space)?;
        let terminal = terminals.iter().find(|t| t.address == window.address)?;
        let restore = terminal.shell.restore.clone();
        let conversation = if restore.is_some() {
            None
        } else {
            terminal.shell.conversation.clone()
        };
        let folder = match &conversation {
            Some(conversation) => Folder::here(&conversation.folder),
            None => terminal.shell.folder.clone(),
        };
        Some(WindowKind::Terminal(session::Terminal {
            folder: Some(folder),
            conversation,
            restore,
        }))
    }

    fn owns(&self, window: &session::Window) -> bool {
        window.terminal().is_some()
    }

    fn app(&self, _window: &session::Window) -> Option<String> {
        // Asking takes a process, so once.
        static ENTRY: OnceLock<String> = OnceLock::new();
        Some(
            ENTRY
                .get_or_init(|| launch::terminal_entry().unwrap_or_default())
                .clone(),
        )
    }

    fn command(&self, window: &session::Window, config: &Config, id: &str) -> Option<String> {
        Some(restored_command(config, id, window.terminal()?))
    }

    fn name(&self, _window: &session::Window) -> String {
        "terminal".into()
    }

    fn pattern(&self, _window: &session::Window) -> Option<String> {
        // Told by their token alone.
        None
    }
}

/// The command for a saved terminal.
fn restored_command(config: &Config, id: &str, terminal: &session::Terminal) -> String {
    restored_command_for_uid(config, id, terminal, unsafe { libc::geteuid() })
}

fn restored_command_for_uid(
    config: &Config,
    id: &str,
    terminal: &session::Terminal,
    euid: u32,
) -> String {
    let running_as_root = euid == 0;
    // Root never resumes commands, and one whose `cwd` is gone comes back
    // without it.
    let restore = terminal
        .restore
        .as_ref()
        .filter(|_| !running_as_root)
        .filter(|restore| restore.cwd.as_deref().is_none_or(Path::is_dir));
    let dir = match restore.and_then(|restore| restore.cwd.clone()) {
        Some(cwd) => cwd,
        None => terminal::launch_dir(
            terminal.folder.as_ref().map(Folder::path),
            restore.is_some_and(|restore| !restore.in_shell),
        ),
    };
    let encoded_run = restore.and_then(|restore| shell::encode_run(&restore.argv).ok());
    let resume = if !running_as_root && encoded_run.is_none() {
        terminal
            .conversation
            .as_ref()
            // Its conversations are by folder.
            .filter(|c| config.restore.agents && dir == c.folder)
            .filter(|c| c.command().is_some())
            .map(|c| format!("{} {}", c.agent, c.id))
    } else {
        None
    };
    let mut env = vec![(crate::context::SPACE_ID_ENV, id)];
    let command = match (&encoded_run, &resume) {
        (Some(run), _) => {
            env.push((shell::RUN, run));
            if restore.is_some_and(|restore| restore.in_shell) {
                launch::resume_in_shell_terminal()
            } else {
                launch::exec_terminal()
            }
        }
        (None, Some(resume)) => {
            env.push((shell::RESUME, resume));
            launch::terminal()
        }
        (None, None) => launch::terminal(),
    };
    terminal::command_in(&command, &dir, &env)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::paths;
    use space_session::Restore;

    #[test]
    fn restored_command_uses_exec_and_home_for_remote_restore_argv() {
        let config = Config::default();
        let remote = session::Terminal {
            folder: Some(Folder::here("/nonexistent-remote-host/srv/api")),
            restore: Some(Restore::new(vec![
                "space-rex".into(),
                "attach".into(),
                "hal-1:pane-7".into(),
            ])),
            ..Default::default()
        };
        let cmd = restored_command_for_uid(&config, "s1", &remote, 1000);
        let home = paths::home();
        assert!(
            cmd.contains(&format!(
                "cd -- {}",
                terminal::shell_quote(&home.to_string_lossy())
            )),
            "remote restore should launch in $HOME: {cmd}"
        );
        assert!(cmd.contains("SPACES_RUN="), "{cmd}");
        assert!(cmd.contains("space-rex"), "{cmd}");
        assert!(cmd.contains("hal-1:pane-7"), "{cmd}");
        assert!(!cmd.contains("--in-shell"), "{cmd}");

        // In-shell OSC 7577 restore uses `--in-shell --resume` and its explicit cwd.
        let tmp = tempfile::tempdir().unwrap();
        let in_shell = session::Terminal {
            folder: Some(Folder::here("/")),
            restore: Some(Restore {
                argv: vec!["lazygit".into()],
                in_shell: true,
                cwd: Some(tmp.path().to_path_buf()),
            }),
            ..Default::default()
        };
        let cmd = restored_command_for_uid(&config, "s1", &in_shell, 1000);
        assert!(cmd.contains("SPACES_RUN="), "{cmd}");
        assert!(cmd.contains(" shell --in-shell --resume"), "{cmd}");
        assert!(
            cmd.contains(&format!(
                "cd -- {}",
                terminal::shell_quote(&tmp.path().to_string_lossy())
            )),
            "{cmd}"
        );

        // A missing `cwd` drops the resume command and opens a plain shell.
        let gone_cwd = session::Terminal {
            folder: Some(Folder::here(tmp.path())),
            restore: Some(Restore {
                argv: vec!["lazygit".into()],
                in_shell: true,
                cwd: Some(tmp.path().join("no-such-dir")),
            }),
            ..Default::default()
        };
        let cmd = restored_command_for_uid(&config, "s1", &gone_cwd, 1000);
        assert!(!cmd.contains("SPACES_RUN="), "{cmd}");
        assert!(!cmd.contains("--in-shell"), "{cmd}");

        // Root never resumes commands.
        let as_root = restored_command_for_uid(&config, "s1", &remote, 0);
        assert!(!as_root.contains("SPACES_RUN="), "{as_root}");

        // An empty argv falls back to a normal shell.
        let empty = session::Terminal {
            folder: Some(Folder::here("/nonexistent-remote-host/srv/api")),
            restore: Some(Restore::new(vec!["".into()])),
            ..Default::default()
        };
        let fallback = restored_command_for_uid(&config, "s1", &empty, 1000);
        assert!(!fallback.contains("SPACES_RUN="), "{fallback}");
        assert!(!fallback.contains("--in-shell"), "{fallback}");
    }
}
