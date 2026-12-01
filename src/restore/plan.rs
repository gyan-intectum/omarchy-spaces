//! Planning: how to reopen each saved window. `plan` turns a
//! `session::Window` into a `Launch`, or a `Skip` reason, using `PlanEnv`, and
//! `launch_command` is the one place a `Launch` becomes shell text.

use std::cell::OnceCell;
use std::fmt;
use std::path::{Path, PathBuf};

use anyhow::Result;

#[cfg(test)]
use crate::browser::Noted;
use crate::browser::{Browser, BrowserAdapter, ClassPattern};
use crate::desktop;
use crate::folder::Folder;
use crate::launch;
use crate::paths;
use crate::session;
use crate::shell;
use crate::terminal;

/// What a restored terminal runs inside `space shell`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TerminalRun {
    /// A plain interactive shell.
    Plain,
    /// Resume an agent conversation via `SPACES_RESUME`.
    ResumeAgent { agent: String, id: String },
    /// Replay a `restore` command via `SPACES_RUN`.
    Command { argv: Vec<String>, in_shell: bool },
}

/// How to launch one saved window. Commands are `argv` here; they become shell
/// text in one place (`launch_command`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Launch {
    /// A terminal running `space shell` in `dir`.
    Terminal { dir: PathBuf, run: TerminalRun },
    /// `uwsm-app -- <argv...>`, in `cwd`.
    App {
        argv: Vec<String>,
        cwd: Option<PathBuf>,
        class: ClassPattern,
    },
    /// `uwsm-app -- <id>.desktop`.
    DesktopEntry { id: String, class: ClassPattern },
    /// `uwsm-app -- <argv...>` starting an app that opens its last windows
    /// itself, once for all of them: this one, the window first titled
    /// `title`.
    Reopens {
        argv: Vec<String>,
        class: ClassPattern,
        title: String,
    },
}

/// How the window a launch opens is told apart from others. The matching
/// engine (`lanes`) goes by this alone, never by the kind of launch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Identity<'a> {
    /// The window's own process keeps the token it was started with, so it's
    /// told by that alone, and all such launches start at once.
    Token,
    /// The window may come from an instance of the app that's already
    /// running, without the token, so it's told by its class: launches of a
    /// class start one at a time.
    Class(&'a ClassPattern),
    /// One start opens the windows of every launch with the same command,
    /// each told by the first title it shows, under its class.
    Title(&'a ClassPattern, &'a str),
}

impl Launch {
    pub(super) fn identity(&self) -> Identity<'_> {
        match self {
            // `space shell` is ours: one process for each window.
            Launch::Terminal { .. } => Identity::Token,
            Launch::App { class, .. } | Launch::DesktopEntry { class, .. } => {
                Identity::Class(class)
            }
            Launch::Reopens { class, title, .. } => Identity::Title(class, title),
        }
    }
}

/// Why a saved window won't be launched at restore time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Skip {
    NoUwsmApp,
    OpensItself(String),
    NoDesktopEntry(String),
    CwdGone(PathBuf),
    AsRoot,
}

impl fmt::Display for Skip {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Skip::NoUwsmApp => write!(f, "uwsm-app isn't installed"),
            Skip::OpensItself(name) => write!(f, "{name} opens its last windows itself"),
            Skip::NoDesktopEntry(name) => write!(f, "no desktop entry for {name}"),
            Skip::CwdGone(dir) => write!(f, "working directory {} is gone", paths::tilde(dir)),
            Skip::AsRoot => write!(f, "won't replay reported command as root"),
        }
    }
}

pub(crate) type OpensItself<'a> = Box<dyn Fn(&Browser) -> bool + 'a>;

/// A planned window launch together with the display metadata the rest of
/// restore needs (warnings and placeholders), so nothing downstream inspects
/// `session::WindowKind`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Planned {
    pub launch: Launch,
    /// Human-readable name for logs and warnings (never the command).
    pub label: String,
    /// Desktop entry ID (or window class) whose icon its placeholder shows.
    pub app: String,
    /// Icon name or path resolved from desktop entries, if known.
    pub icon: String,
}

/// External facts planning inspects, passed in so `plan` is testable without
/// fake files.
pub(crate) struct PlanEnv<'a> {
    pub entries: &'a desktop::Entries,
    pub browsers: &'a [&'static dyn BrowserAdapter],
    pub home: PathBuf,
    pub dir_exists: Box<dyn Fn(&Path) -> bool + 'a>,
    pub as_root: bool,
    pub has_uwsm_app: bool,
    pub opens_itself: Option<OpensItself<'a>>,
    terminal_entry: OnceCell<Option<String>>,
    terminal_entry_fn: Box<dyn Fn() -> Option<String> + 'a>,
}

impl<'a> PlanEnv<'a> {
    pub(super) fn live(entries: &'a desktop::Entries) -> Self {
        Self {
            entries,
            browsers: crate::browser::ADAPTERS,
            home: paths::home(),
            dir_exists: Box::new(Path::is_dir),
            as_root: unsafe { libc::geteuid() == 0 },
            has_uwsm_app: launch::on_path("uwsm-app"),
            opens_itself: None,
            terminal_entry: OnceCell::new(),
            terminal_entry_fn: Box::new(launch::terminal_entry),
        }
    }

    fn terminal_entry(&self) -> Option<&str> {
        self.terminal_entry
            .get_or_init(|| (self.terminal_entry_fn)())
            .as_deref()
    }

    fn browser_adapter(&self, name: &str) -> Option<&'static dyn BrowserAdapter> {
        self.browsers
            .iter()
            .copied()
            .find(|adapter| adapter.owns_browser(name))
    }

    fn browser_opens_itself(&self, adapter: &dyn BrowserAdapter, browser: &Browser) -> bool {
        match &self.opens_itself {
            Some(check) => check(browser),
            None => adapter.opens_itself(browser),
        }
    }
}

/// Plans how to reopen a saved window (with its display/icon metadata), or why
/// it is skipped.
pub(crate) fn plan(window: &session::Window, env: &PlanEnv<'_>) -> Result<Planned, Skip> {
    let (launch, app) = match &window.kind {
        session::WindowKind::Terminal(terminal) => (
            plan_terminal(terminal, env),
            env.terminal_entry().unwrap_or_default().to_string(),
        ),
        session::WindowKind::Browser(browser) => {
            let launch = plan_browser(browser, env)?;
            let app = if browser.app && !browser.class.is_empty() {
                browser.class.clone()
            } else {
                browser.name.clone()
            };
            (launch, app)
        }
        session::WindowKind::App(app) => {
            let launch = plan_app(app, env)?;
            let id = app
                .entry
                .as_deref()
                .filter(|id| !id.is_empty())
                .unwrap_or(&app.class)
                .to_string();
            (launch, id)
        }
    };
    let icon = env.entries.icon(&app).unwrap_or_default().to_string();
    Ok(Planned {
        launch,
        label: window_label(window).to_string(),
        app,
        icon,
    })
}

fn plan_terminal(terminal: &session::Terminal, env: &PlanEnv<'_>) -> Launch {
    // Root never resumes commands, and one whose `cwd` is gone comes back
    // without it.
    let restore = terminal
        .restore
        .as_ref()
        .filter(|_| !env.as_root)
        .filter(|restore| restore.cwd.as_deref().is_none_or(|d| (env.dir_exists)(d)))
        .filter(|restore| shell::encode_run(&restore.argv).is_ok());
    let dir = match restore.and_then(|restore| restore.cwd.clone()) {
        Some(cwd) => cwd,
        None => terminal::launch_dir_with(
            terminal.folder.as_ref().map(Folder::path),
            restore.is_some_and(|restore| !restore.in_shell),
            |p| (env.dir_exists)(p),
            &env.home,
        ),
    };
    let run = if let Some(restore) = restore {
        TerminalRun::Command {
            argv: restore.argv.clone(),
            in_shell: restore.in_shell,
        }
    } else if !env.as_root
        && let Some(c) = terminal
            .conversation
            .as_ref()
            .filter(|c| dir == c.folder)
            .filter(|c| c.command().is_some())
    {
        TerminalRun::ResumeAgent {
            agent: c.agent.clone(),
            id: c.id.clone(),
        }
    } else {
        TerminalRun::Plain
    };
    Launch::Terminal { dir, run }
}

fn plan_browser(browser: &Browser, env: &PlanEnv<'_>) -> Result<Launch, Skip> {
    let Some(adapter) = env.browser_adapter(&browser.name) else {
        return Err(Skip::NoDesktopEntry(browser.name.clone()));
    };
    if env.browser_opens_itself(adapter, browser) {
        // Started once for all its windows, each told by the title it first
        // shows, as its browser noted it.
        let start = adapter.start(browser, env.entries);
        let reopened = adapter
            .restoring(browser)
            .into_iter()
            .find(|noted| noted.browser.urls == browser.urls);
        let (Some(argv), Some(noted)) = (start, reopened) else {
            return Err(Skip::OpensItself(browser.name.clone()));
        };
        return Ok(Launch::Reopens {
            argv,
            class: adapter.class_pattern(browser),
            title: noted.title,
        });
    }
    let Some(argv) = adapter.browser_command(browser, env.entries) else {
        return Err(Skip::NoDesktopEntry(browser.name.clone()));
    };
    Ok(Launch::App {
        argv,
        cwd: None,
        class: adapter.class_pattern(browser),
    })
}

fn plan_app(app: &session::App, env: &PlanEnv<'_>) -> Result<Launch, Skip> {
    // Order of precedence: reported `restore` first, else desktop entry.
    if let Some(restore) = app
        .restore
        .as_ref()
        .filter(|r| r.argv.first().is_some_and(|p| !p.is_empty()))
    {
        if env.as_root {
            return Err(Skip::AsRoot);
        }
        if let Some(cwd) = &restore.cwd
            && !(env.dir_exists)(cwd)
        {
            return Err(Skip::CwdGone(cwd.clone()));
        }
        return Ok(Launch::App {
            argv: restore.argv.clone(),
            cwd: restore.cwd.clone(),
            class: ClassPattern::exact(&app.class),
        });
    }
    if !env.has_uwsm_app {
        return Err(Skip::NoUwsmApp);
    }
    let Some(id) = app.entry.as_deref().filter(|id| !id.is_empty()) else {
        return Err(Skip::NoDesktopEntry(app.class.clone()));
    };
    if !env.entries.is_valid(id) {
        return Err(Skip::NoDesktopEntry(id.to_string()));
    }
    Ok(Launch::DesktopEntry {
        id: id.to_string(),
        class: ClassPattern::exact(&app.class),
    })
}

/// The name logged for a window in skip/timeout messages (never its command).
pub(super) fn window_label(window: &session::Window) -> &str {
    match &window.kind {
        session::WindowKind::Terminal(_) => "terminal",
        session::WindowKind::Browser(b) => {
            if b.app && !b.class.is_empty() {
                &b.class
            } else {
                &b.name
            }
        }
        session::WindowKind::App(a) => a
            .entry
            .as_deref()
            .filter(|s| !s.is_empty())
            .or((!a.class.is_empty()).then_some(a.class.as_str()))
            .unwrap_or("app"),
    }
}

/// Turns a planned `Launch` into the shell command string Hyprland's
/// `exec_cmd` runs. This is the single place `argv` becomes shell text.
pub(super) fn launch_command(
    launch: &Launch,
    space_id: &str,
    token: &str,
    has_uwsm_app: bool,
) -> String {
    match launch {
        Launch::Terminal { dir, run } => {
            let mut env = vec![
                (shell::RESTORE, token),
                (crate::context::SPACE_ID_ENV, space_id),
            ];
            match run {
                TerminalRun::Plain => terminal::command_in(&launch::terminal(), dir, &env),
                TerminalRun::ResumeAgent { agent, id } => {
                    let resume = format!("{agent} {id}");
                    env.push((shell::RESUME, &resume));
                    terminal::command_in(&launch::terminal(), dir, &env)
                }
                TerminalRun::Command { argv, in_shell } => {
                    let encoded = shell::encode_run(argv).expect("validated during planning");
                    env.push((shell::RUN, &encoded));
                    let cmd = if *in_shell {
                        launch::resume_in_shell_terminal()
                    } else {
                        launch::exec_terminal()
                    };
                    terminal::command_in(&cmd, dir, &env)
                }
            }
        }
        Launch::Reopens { argv, .. } => {
            let launcher = if has_uwsm_app {
                "exec setsid uwsm-app --"
            } else {
                "exec"
            };
            let quoted: Vec<String> = argv.iter().map(|a| terminal::shell_quote(a)).collect();
            format!("{launcher} {}", quoted.join(" "))
        }
        Launch::App { argv, cwd, .. } => {
            let launcher = if has_uwsm_app {
                "exec setsid uwsm-app --"
            } else {
                "exec"
            };
            let quoted: Vec<String> = argv.iter().map(|a| terminal::shell_quote(a)).collect();
            let export = format!("export {}={}", shell::RESTORE, terminal::shell_quote(token));
            let run = format!("{launcher} {}", quoted.join(" "));
            match cwd {
                Some(cwd) => format!(
                    "cd -- {} && {export} && {run}",
                    terminal::shell_quote(&cwd.to_string_lossy())
                ),
                None => format!("{export} && {run}"),
            }
        }
        Launch::DesktopEntry { id, .. } => {
            let entry = format!("{id}.desktop");
            let export = format!("export {}={}", shell::RESTORE, terminal::shell_quote(token));
            format!(
                "{export} && exec setsid uwsm-app -- {}",
                terminal::shell_quote(&entry)
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::restore::test_entries;
    use space_session::Restore;

    fn test_plan_env<'a>(
        entries: &'a desktop::Entries,
        existing_dirs: &'a [&'a str],
    ) -> PlanEnv<'a> {
        PlanEnv {
            entries,
            browsers: crate::browser::ADAPTERS,
            home: PathBuf::from("/home/u"),
            dir_exists: Box::new(move |p| p.to_str().is_some_and(|s| existing_dirs.contains(&s))),
            as_root: false,
            has_uwsm_app: true,
            opens_itself: Some(Box::new(|_| false)),
            terminal_entry: OnceCell::new(),
            terminal_entry_fn: Box::new(|| Some("kitty".into())),
        }
    }

    #[test]
    fn plans_all_window_kinds_and_skip_reasons() {
        let entries = test_entries();
        let dirs = ["/home/u", "/work"];

        // Desktop-entry app.
        let app_win = session::Window {
            tab: 1,
            kind: session::WindowKind::App(session::App {
                class: "Files".into(),
                entry: Some("files".into()),
                restore: None,
            }),
            address: String::new(),
            floating: None,
            fullscreen: 0,
        };
        let env = test_plan_env(&entries, &dirs);
        assert_eq!(
            plan(&app_win, &env).map(|p| p.launch),
            Ok(Launch::DesktopEntry {
                id: "files".into(),
                class: ClassPattern::exact("Files"),
            })
        );

        // Hidden desktop entry skips.
        let hidden_win = session::Window {
            kind: session::WindowKind::App(session::App {
                class: "Hidden".into(),
                entry: Some("hidden-app".into()),
                restore: None,
            }),
            ..app_win.clone()
        };
        assert_eq!(
            plan(&hidden_win, &env),
            Err(Skip::NoDesktopEntry("hidden-app".into()))
        );

        // A reported `restore` comes before the desktop entry.
        let reported_win = session::Window {
            kind: session::WindowKind::App(session::App {
                class: "org.pwmt.zathura".into(),
                entry: Some("org.pwmt.zathura".into()),
                restore: Some(Restore {
                    argv: vec!["/usr/local/bin/zathura-resume".into(), "/work/a.pdf".into()],
                    in_shell: false,
                    cwd: Some(PathBuf::from("/work")),
                }),
            }),
            ..app_win.clone()
        };
        assert_eq!(
            plan(&reported_win, &env).map(|p| p.launch),
            Ok(Launch::App {
                argv: vec!["/usr/local/bin/zathura-resume".into(), "/work/a.pdf".into()],
                cwd: Some(PathBuf::from("/work")),
                class: ClassPattern::exact("org.pwmt.zathura"),
            })
        );

        // Gone cwd skips reported app.
        let gone_cwd = session::Window {
            kind: session::WindowKind::App(session::App {
                class: "org.pwmt.zathura".into(),
                entry: None,
                restore: Some(Restore {
                    argv: vec!["/usr/local/bin/zathura-resume".into()],
                    in_shell: false,
                    cwd: Some(PathBuf::from("/gone")),
                }),
            }),
            ..app_win.clone()
        };
        assert_eq!(plan(&gone_cwd, &env), Err(Skip::CwdGone("/gone".into())));

        // Root skips reported app.
        let mut env_root = test_plan_env(&entries, &dirs);
        env_root.as_root = true;
        assert_eq!(plan(&reported_win, &env_root), Err(Skip::AsRoot));

        // Without `uwsm-app`, desktop-entry source is off.
        let mut env_no_uwsm = test_plan_env(&entries, &dirs);
        env_no_uwsm.has_uwsm_app = false;
        assert_eq!(plan(&app_win, &env_no_uwsm), Err(Skip::NoUwsmApp));

        // Browser: opens_itself skips, otherwise becomes Launch::App with argv.
        let browser_win = session::Window {
            kind: session::WindowKind::Browser(Browser {
                name: "chromium".into(),
                class: "chromium".into(),
                profile: Some("Default".into()),
                app: false,
                urls: vec!["https://a/".into(), "https://b/".into()],
                tab: 1,
            }),
            ..app_win
        };
        assert_eq!(
            plan(&browser_win, &env).map(|p| p.launch),
            Ok(Launch::App {
                argv: vec![
                    "/usr/bin/chromium".into(),
                    "--profile-directory=Default".into(),
                    "--new-window".into(),
                    "https://b/".into(),
                    "https://a/".into(),
                ],
                cwd: None,
                class: ClassPattern::exact("chromium"),
            })
        );
        let mut env_self = test_plan_env(&entries, &dirs);
        env_self.opens_itself = Some(Box::new(|_| true));
        assert_eq!(
            plan(&browser_win, &env_self),
            Err(Skip::OpensItself("chromium".into()))
        );
    }

    /// A browser that opens its last windows itself, noted as one on
    /// `https://a/` titled `A`.
    struct Reopener;

    impl BrowserAdapter for Reopener {
        fn owns_browser(&self, name: &str) -> bool {
            name == "reopener"
        }
        fn owns_window_class(&self, class: &str) -> bool {
            class == "reopener"
        }
        fn session_files(&self, _pid: u32) -> Vec<crate::browser::SessionFile> {
            Vec::new()
        }
        fn read_session(&self, _file: &crate::browser::SessionFile) -> Vec<Noted> {
            Vec::new()
        }
        fn window_group(&self, _window: &crate::browser::Window) -> u8 {
            0
        }
        fn web_app_site<'a>(&self, _class: &'a str) -> Option<&'a str> {
            None
        }
        fn class_pattern(&self, _browser: &Browser) -> ClassPattern {
            ClassPattern::exact("reopener")
        }
        fn browser_command(&self, _: &Browser, _: &desktop::Entries) -> Option<Vec<String>> {
            Some(vec!["reopener".into(), "--new-window".into()])
        }
        fn opens_itself(&self, _browser: &Browser) -> bool {
            true
        }
        fn restoring(&self, browser: &Browser) -> Vec<Noted> {
            let browser = Browser {
                urls: vec!["https://a/".into()],
                ..browser.clone()
            };
            vec![Noted {
                id: 0,
                browser,
                title: "A".into(),
            }]
        }
        fn start(&self, _: &Browser, _: &desktop::Entries) -> Option<Vec<String>> {
            Some(vec!["reopener".into()])
        }
    }

    #[test]
    fn plans_one_start_for_a_browser_that_opens_its_windows_itself() {
        let entries = test_entries();
        let mut env = test_plan_env(&entries, &[]);
        env.browsers = &[&Reopener];
        env.opens_itself = None;
        let window = |url: &str| session::Window {
            tab: 1,
            kind: session::WindowKind::Browser(Browser {
                name: "reopener".into(),
                class: "reopener".into(),
                profile: None,
                app: false,
                urls: vec![url.into()],
                tab: 0,
            }),
            address: String::new(),
            floating: None,
            fullscreen: 0,
        };
        let planned = plan(&window("https://a/"), &env).unwrap();
        assert_eq!(
            planned.launch,
            Launch::Reopens {
                argv: vec!["reopener".into()],
                class: ClassPattern::exact("reopener"),
                title: "A".into(),
            }
        );
        assert_eq!(
            launch_command(&planned.launch, "s1", "tok", true),
            "exec setsid uwsm-app -- 'reopener'"
        );
        assert_eq!(
            plan(&window("https://b/"), &env),
            Err(Skip::OpensItself("reopener".into())),
            "not among the windows it opens"
        );
    }

    #[test]
    fn plans_display_and_icon_metadata_for_each_window_kind() {
        let entries = desktop::Entries::from_entries([
            desktop::Entry {
                id: "kitty".into(),
                icon: Some("kitty".into()),
                ..Default::default()
            },
            desktop::Entry {
                id: "chromium".into(),
                exec: Some("/usr/bin/chromium %U".into()),
                icon: Some("chromium".into()),
                ..Default::default()
            },
            desktop::Entry {
                id: "files".into(),
                startup_wm_class: Some("Files".into()),
                exec: Some("/usr/bin/files %U".into()),
                icon: Some("system-file-manager".into()),
                ..Default::default()
            },
        ]);
        let dirs = ["/home/u"];
        let env = test_plan_env(&entries, &dirs);
        let win = |kind| session::Window {
            tab: 1,
            kind,
            address: String::new(),
            floating: None,
            fullscreen: 0,
        };

        let term = plan(
            &win(session::WindowKind::Terminal(Default::default())),
            &env,
        )
        .unwrap();
        assert_eq!(
            (term.label.as_str(), term.app.as_str(), term.icon.as_str()),
            ("terminal", "kitty", "kitty")
        );

        let browser = plan(
            &win(session::WindowKind::Browser(Browser {
                name: "chromium".into(),
                class: "chromium".into(),
                profile: None,
                app: false,
                urls: vec!["https://a/".into()],
                tab: 0,
            })),
            &env,
        )
        .unwrap();
        assert_eq!(
            (
                browser.label.as_str(),
                browser.app.as_str(),
                browser.icon.as_str()
            ),
            ("chromium", "chromium", "chromium")
        );

        let webapp = plan(
            &win(session::WindowKind::Browser(Browser {
                name: "chromium".into(),
                class: "chrome-example.com__-Default".into(),
                profile: None,
                app: true,
                urls: vec!["https://example.com/".into()],
                tab: 0,
            })),
            &env,
        )
        .unwrap();
        assert_eq!(webapp.label, "chrome-example.com__-Default");
        assert_eq!(webapp.app, "chrome-example.com__-Default");

        let app = plan(
            &win(session::WindowKind::App(session::App {
                class: "Files".into(),
                entry: Some("files".into()),
                restore: None,
            })),
            &env,
        )
        .unwrap();
        assert_eq!(
            (app.label.as_str(), app.app.as_str(), app.icon.as_str()),
            ("files", "files", "system-file-manager")
        );

        let reported = plan(
            &win(session::WindowKind::App(session::App {
                class: "org.pwmt.zathura".into(),
                entry: None,
                restore: Some(Restore::new(vec!["/bin/zathura".into()])),
            })),
            &env,
        )
        .unwrap();
        assert_eq!(reported.label, "org.pwmt.zathura");
        assert_eq!(reported.app, "org.pwmt.zathura");
        assert_eq!(reported.icon, "");
    }

    #[test]
    fn launch_command_renders_terminal_app_and_desktop_entry() {
        let entries = test_entries();
        let dirs = ["/home/u", "/work"];
        let env = test_plan_env(&entries, &dirs);

        // Remote terminal restore uses exec and $HOME.
        let remote = session::Window {
            tab: 1,
            kind: session::WindowKind::Terminal(session::Terminal {
                folder: Some(Folder::here("/nonexistent-remote-host/srv/api")),
                restore: Some(Restore::new(vec![
                    "space-rex".into(),
                    "attach".into(),
                    "hal-1:pane-7".into(),
                ])),
                ..Default::default()
            }),
            address: String::new(),
            floating: None,
            fullscreen: 0,
        };
        let planned = plan(&remote, &env).unwrap();
        let cmd = launch_command(&planned.launch, "s1", "tok-1", true);
        assert!(cmd.contains("cd -- '/home/u'"), "{cmd}");
        assert!(cmd.contains("SPACES_RESTORE='tok-1'"), "{cmd}");
        assert!(cmd.contains("SPACES_RUN="), "{cmd}");
        assert!(cmd.contains("space-rex"), "{cmd}");
        assert!(!cmd.contains("--in-shell"), "{cmd}");

        // In-shell terminal restore uses `--in-shell --resume` and its cwd.
        let in_shell = session::Window {
            kind: session::WindowKind::Terminal(session::Terminal {
                folder: Some(Folder::here("/")),
                restore: Some(Restore {
                    argv: vec!["lazygit".into()],
                    in_shell: true,
                    cwd: Some(PathBuf::from("/work")),
                }),
                ..Default::default()
            }),
            ..remote.clone()
        };
        let planned = plan(&in_shell, &env).unwrap();
        let cmd = launch_command(&planned.launch, "s1", "tok-in", true);
        assert!(cmd.contains("cd -- '/work'"), "{cmd}");
        assert!(cmd.contains(" shell --in-shell --resume"), "{cmd}");

        // Gone cwd on terminal falls back to plain shell.
        let gone_cwd = session::Window {
            kind: session::WindowKind::Terminal(session::Terminal {
                folder: Some(Folder::here("/work")),
                restore: Some(Restore {
                    argv: vec!["lazygit".into()],
                    in_shell: true,
                    cwd: Some(PathBuf::from("/gone")),
                }),
                ..Default::default()
            }),
            ..remote.clone()
        };
        let planned = plan(&gone_cwd, &env).unwrap();
        let cmd = launch_command(&planned.launch, "s1", "tok-gone", true);
        assert!(!cmd.contains("SPACES_RUN="), "{cmd}");
        assert!(!cmd.contains("--in-shell"), "{cmd}");

        // Root terminal skips restore.
        let mut env_root = test_plan_env(&entries, &dirs);
        env_root.as_root = true;
        let planned = plan(&remote, &env_root).unwrap();
        let cmd = launch_command(&planned.launch, "s1", "tok-root", true);
        assert!(!cmd.contains("SPACES_RUN="), "{cmd}");

        // App launch quotes argv and cds into cwd.
        let app_launch = Launch::App {
            argv: vec!["/bin/zathura".into(), "/work/it's here.pdf".into()],
            cwd: Some(PathBuf::from("/work")),
            class: ClassPattern::exact("org.pwmt.zathura"),
        };
        let cmd = launch_command(&app_launch, "s1", "tok-a", true);
        assert_eq!(
            cmd,
            "cd -- '/work' && export SPACES_RESTORE='tok-a' && exec setsid uwsm-app -- '/bin/zathura' '/work/it'\\''s here.pdf'"
        );

        // DesktopEntry launches by `<id>.desktop` via uwsm-app.
        let de_launch = Launch::DesktopEntry {
            id: "org.gnome.Nautilus".into(),
            class: ClassPattern::exact("org.gnome.Nautilus"),
        };
        assert_eq!(
            launch_command(&de_launch, "s1", "tok-d", true),
            "export SPACES_RESTORE='tok-d' && exec setsid uwsm-app -- 'org.gnome.Nautilus.desktop'"
        );
    }
}
