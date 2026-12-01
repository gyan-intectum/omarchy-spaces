use std::ffi::OsString;
use std::io::IsTerminal;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, ExitCode, Stdio};

use clap::{Parser, Subcommand};

use omarchy_spaces::{commands, events, name, shell, watch};

/// Spaces for Hyprland: a set of tabs for each thing you work on.
#[derive(Parser)]
#[command(name = "space", version)]
struct Cli {
    #[command(subcommand)]
    command: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Open a new space with a terminal, in the folder you are in (the
    /// caller's or focused terminal's, else the active space's, else home).
    /// It is called after the folder its terminal is in unless `--name` is set.
    New {
        /// Open it here instead.
        dir: Option<PathBuf>,
        /// Give the new space a name right away.
        #[arg(long)]
        name: Option<String>,
        /// Open the space in the background without switching focus to it.
        #[arg(long)]
        silent: bool,
        /// Print the created space as JSON.
        #[arg(long)]
        json: bool,
        /// Exit the terminal when the command finishes instead of dropping
        /// into your shell (requires `-- <CMD>`).
        #[arg(long)]
        exec: bool,
        /// Run a command in the new terminal (returns to your shell when it
        /// exits unless `--exec` is set).
        #[arg(last = true, value_name = "CMD")]
        command: Vec<String>,
    },
    /// Show the space this command was called from (via its live Hyprland
    /// window, else `SPACE_ID`, else the focused space).
    Current {
        /// Print JSON with caller space/tab/window, source, and focused place.
        #[arg(long)]
        json: bool,
    },
    /// Go to a space where you left it.
    Go {
        /// What it's called, or its id; 'home' for the plain workspaces.
        #[arg(required_unless_present = "nth")]
        space: Option<String>,
        /// The space N places down the sidebar instead, `home` being 0. Past
        /// the last one, nothing happens.
        #[arg(long, value_name = "N", conflicts_with = "space")]
        nth: Option<usize>,
        /// Leave the pointer where it is, rather than move it to the window
        /// you land on, as Omarchy has Hyprland do: for a click on the sidebar.
        #[arg(long)]
        no_warp: bool,
    },
    /// Go to the next space down the sidebar, wrapping around to `home`.
    Next,
    /// Go to the space before, up the sidebar, wrapping around to the last.
    Prev,
    /// List spaces, the active one marked, with their window counts.
    Ls {
        /// Print JSON, for scripts.
        #[arg(long)]
        json: bool,
    },
    /// Name a space, the active one unless you say which. An empty name has it
    /// called after its folder again.
    #[command(override_usage = "space rename [SPACE] <NAME>")]
    Rename {
        #[arg(value_name = "SPACE")]
        first: String,
        #[arg(value_name = "NAME")]
        second: Option<String>,
    },
    /// Give a space, the caller's or active one unless you say which, a glyph,
    /// an emoji, or an image file for its badge, in place of its letters. An
    /// empty icon brings the letters back.
    #[command(override_usage = "space icon [SPACE] <ICON>")]
    Icon {
        #[arg(value_name = "SPACE")]
        first: String,
        #[arg(value_name = "ICON")]
        second: Option<String>,
    },
    /// Read, set, or remove opaque external metadata on a space.
    #[command(subcommand)]
    Meta(MetaCmd),
    /// Report or clear external agent/program status (OSC 7501 compatible).
    #[command(subcommand)]
    Status(StatusCmd),
    /// Move a space up or down the sidebar, to a position counting from 1
    /// below `home`, which stays first.
    Reorder {
        /// What it's called, or its id.
        space: String,
        position: usize,
    },
    /// Close a space and every window in it, the active one unless you say
    /// which.
    Close { space: Option<String> },
    /// Open the spaces that were up before Hyprland last restarted, with
    /// their terminals arranged as they were.
    Restore {
        /// An earlier session to open instead, from
        /// ~/.local/state/omarchy-spaces/sessions/.
        file: Option<PathBuf>,
        /// Run by the plugin on startup: does nothing when `[restore]` sets
        /// `enabled = false`.
        #[arg(long, hide = true)]
        auto: bool,
    },
    /// Open a terminal in the folder you are in, or the target space's.
    Terminal {
        /// Open in this space's folder (defaults to caller's or active space).
        #[arg(short, long, conflicts_with = "beside")]
        space: Option<String>,
        /// Open on this window's tab (as `hyprctl clients` shows it), next to
        /// it when its tab is on screen.
        #[arg(long, value_name = "WINDOW", value_parser = window_address, conflicts_with = "space")]
        beside: Option<String>,
        /// Open the terminal in the background without switching focus to it.
        #[arg(long)]
        silent: bool,
        /// Print the opened terminal as JSON.
        #[arg(long)]
        json: bool,
        /// Exit the terminal when the command finishes instead of dropping
        /// into your shell (requires `-- <CMD>`).
        #[arg(long)]
        exec: bool,
        /// Run a command in the new terminal (returns to your shell when it
        /// exits unless `--exec` is set).
        #[arg(last = true, value_name = "CMD")]
        command: Vec<String>,
    },
    /// Open a browser window in the browser and profile of the space you are
    /// in: its most recently focused browser window's, else those it last had,
    /// else Omarchy's default browser.
    Browser {
        /// Open this page in it.
        url: Option<String>,
    },
    /// Stream space, tab, focus, and agent-status changes as NDJSON lines.
    /// Strictly read-only, safe for scripts, hooks, and agents.
    Events {
        /// Only emit these comma-separated event types (e.g. space.created,status.changed).
        #[arg(long = "type", value_name = "TYPES")]
        types: Option<Vec<String>>,
        /// Skip the initial `snapshot` line.
        #[arg(long)]
        no_snapshot: bool,
    },
    /// Print what the plugin shows, as a line of JSON each time it changes. For
    /// the plugin alone, it changes with it: scripts read `space ls --json`.
    Watch {
        /// Play a sound when an agent needs you or finishes unseen.
        #[arg(long)]
        sounds: bool,
    },
    /// Terminal adapter: runs a command inside a transparent PTY proxy and
    /// turns standard terminal protocols (OSC 7501, OSC 7577, local OSC 7) into
    /// window reports.
    #[command(hide = true)]
    Shell {
        /// Run the command as the foreground job of the user's interactive
        /// shell (through the configured `[terminal] wrapper`), leaving the shell behind
        /// when it exits.
        #[arg(long)]
        in_shell: bool,
        /// Internal: resume an OSC 7577 command inside `$SHELL`, bypassing the
        /// configured `[terminal] wrapper` and shell builtins.
        #[arg(long, hide = true)]
        resume: bool,
        /// Command argv to run (directly unless `--in-shell` is set).
        #[arg(last = true, value_name = "CMD")]
        command: Vec<String>,
    },
    /// Run by Hyprland as a workspace comes or goes: number each space's tabs
    /// 1, 2, 3, ... again, closing the gap one that ended left.
    #[command(hide = true)]
    Renumber,
    /// Open, go to, name, arrange, close and move tabs. A tab is given by its
    /// id, as `space ls --json` shows it.
    #[command(subcommand)]
    Tab(TabCmd),
    /// List, go to, and move windows across spaces and tabs.
    #[command(subcommand)]
    Window(WindowCmd),
    /// External companion command: `space <name> [args...]` runs `space-<name> [args...]`.
    #[command(external_subcommand)]
    External(Vec<OsString>),
}

#[derive(Subcommand)]
enum MetaCmd {
    /// Print all metadata for a space, or one key's JSON value.
    Get {
        /// Space id or name (defaults to caller's or active space).
        #[arg(short, long)]
        space: Option<String>,
        /// Metadata key to read; omit for the whole object.
        key: Option<String>,
    },
    /// Set a metadata key on a space (as a JSON string unless `--json` is set).
    Set {
        /// Space id or name (defaults to caller's or active space).
        #[arg(short, long)]
        space: Option<String>,
        key: String,
        value: String,
        /// Parse VALUE as JSON instead of storing it as a plain string.
        #[arg(long)]
        json: bool,
    },
    /// Remove a metadata key from a space.
    Rm {
        /// Space id or name (defaults to caller's or active space).
        #[arg(short, long)]
        space: Option<String>,
        key: String,
    },
}

#[derive(Subcommand)]
enum StatusCmd {
    /// Report status: working, waiting (or blocked/error), done, idle, or clear.
    Set {
        /// Status word (working, waiting, blocked, done, error, idle, or clear).
        state: String,
        /// Target a space by id or name instead of the caller's window.
        #[arg(short, long, conflicts_with = "window")]
        space: Option<String>,
        /// Target a Hyprland window address (e.g. 0x55a4...).
        #[arg(short, long, conflicts_with = "space")]
        window: Option<String>,
        /// Target a process by PID (or bind cleanup to this PID when combined
        /// with --space/--window). Auto-clears if the process exits.
        #[arg(long)]
        pid: Option<u32>,
    },
    /// Clear an external status report.
    Clear {
        /// Space id or name.
        #[arg(short, long, conflicts_with = "window")]
        space: Option<String>,
        /// Hyprland window address (e.g. 0x55a4...).
        #[arg(short, long, conflicts_with = "space")]
        window: Option<String>,
        /// Process PID.
        #[arg(long)]
        pid: Option<u32>,
    },
}

#[derive(Subcommand)]
enum TabCmd {
    /// Open a new tab in the target space (caller's or active space by default),
    /// with a terminal in its folder; in `home`, an empty one.
    New {
        /// Space id or name (defaults to caller's or active space).
        #[arg(short, long)]
        space: Option<String>,
        /// Open the tab's terminal in this folder instead of the space's.
        #[arg(long)]
        dir: Option<PathBuf>,
        /// Give the new tab a name right away.
        #[arg(long)]
        name: Option<String>,
        /// Open the tab in the background without switching focus to it.
        #[arg(long)]
        silent: bool,
        /// Print the created tab as JSON.
        #[arg(long)]
        json: bool,
        /// Exit the terminal when the command finishes instead of dropping
        /// into your shell (requires `-- <CMD>`).
        #[arg(long)]
        exec: bool,
        /// Run a command in the new terminal (returns to your shell when it
        /// exits unless `--exec` is set).
        #[arg(last = true, value_name = "CMD")]
        command: Vec<String>,
    },
    /// Go to tab N of the active space on this monitor, or a tab by its id.
    Go {
        #[arg(value_name = "N", value_parser = tab)]
        tab: String,
        /// Leave the pointer where it is, rather than move it to the window
        /// you land on, as Omarchy has Hyprland do: for a click on the bar.
        #[arg(long)]
        no_warp: bool,
    },
    /// Go to the active space's next tab, wrapping around.
    Next,
    /// Go to the active space's tab before, wrapping around.
    Prev,
    /// Name a tab, the one you are on unless you say which. An empty name has
    /// it called after its window again (in `home`, just its number).
    #[command(override_usage = "space tab rename [TAB] <NAME>")]
    Rename {
        #[arg(value_name = "TAB")]
        first: String,
        #[arg(value_name = "NAME")]
        second: Option<String>,
    },
    /// Move a tab to a position among its space's tabs, counting from 1.
    Reorder {
        #[arg(value_name = "TAB")]
        tab: String,
        position: usize,
    },
    /// Close every window of a tab, the one you are on unless you say which.
    Close {
        #[arg(value_name = "TAB")]
        tab: Option<String>,
    },
    /// Move a tab, the one you are on unless you say which, to another space
    /// (or next or prev), after the tabs there, and go with it.
    #[command(override_usage = "space tab send [TAB] <SPACE>")]
    Send {
        #[arg(value_name = "TAB")]
        first: String,
        #[arg(value_name = "SPACE")]
        second: Option<String>,
    },
}

#[derive(Subcommand)]
enum WindowCmd {
    /// List every window across spaces, the focused one marked.
    Ls {
        /// Print JSON, for scripts.
        #[arg(long)]
        json: bool,
    },
    /// Send the focused window to another space, on the tab you'd land on
    /// going there, and go with it.
    Send {
        /// What it's called, or its id; 'home' for the plain workspaces;
        /// next or prev for the space below or above, wrapping around.
        #[arg(value_parser = space_target)]
        space: commands::SpaceTarget,
        /// Stay where you are instead of following the window.
        #[arg(long)]
        silent: bool,
        /// Send the window at this address (as `hyprctl clients` shows it)
        /// rather than the focused one, which can change between a picker
        /// opening and the command running. It does nothing if the window
        /// is gone.
        #[arg(long, value_parser = window_address)]
        window: Option<String>,
    },
    /// Go to a window by its address: its space and its tab, on whichever
    /// monitor it is, and focus it. It does nothing if the window is gone.
    Go {
        /// The window's address, as `hyprctl clients` shows it.
        #[arg(value_parser = window_address)]
        window: String,
    },
    /// Move the focused window to tab N of the active space, and go with it.
    Tab {
        #[arg(value_parser = slot)]
        n: u8,
        /// Stay where you are instead of following the window.
        #[arg(long)]
        silent: bool,
        /// Move the window at this address rather than the focused one. It
        /// does nothing if the window is gone.
        #[arg(long, value_parser = window_address)]
        window: Option<String>,
    },
}

/// A window's address, with or without its `0x`.
fn window_address(raw: &str) -> Result<String, String> {
    let digits = raw.strip_prefix("0x").unwrap_or(raw);
    if digits.is_empty() || !digits.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(format!(
            "'{raw}' isn't a window address, like 0x5581a2c3d4e0"
        ));
    }
    Ok(format!("0x{}", digits.to_ascii_lowercase()))
}

fn slot(raw: &str) -> Result<u8, String> {
    name::parse_slot(raw).ok_or_else(|| format!("'{raw}' isn't a tab: use 1-{}", name::SLOTS))
}

/// A slot, or a tab's id.
fn tab(raw: &str) -> Result<String, String> {
    if !raw.contains(':') {
        slot(raw)?;
    }
    Ok(raw.to_string())
}

fn space_target(raw: &str) -> Result<commands::SpaceTarget, String> {
    Ok(commands::SpaceTarget::of(raw))
}

fn run_tab(command: TabCmd) -> anyhow::Result<()> {
    match command {
        TabCmd::New {
            space,
            dir,
            name,
            silent,
            json,
            exec,
            command,
        } => commands::new_tab_cmd(commands::NewTabOptions {
            space,
            dir,
            name,
            silent,
            json,
            exec,
            command,
        }),
        TabCmd::Go { tab, no_warp } => match name::parse_slot(&tab) {
            Some(n) => commands::go_to_tab(commands::Target::Slot(n), no_warp),
            None => commands::go_to_named_tab(tab, no_warp),
        },
        TabCmd::Next => commands::go_to_tab(commands::Target::Next, false),
        TabCmd::Prev => commands::go_to_tab(commands::Target::Prev, false),
        TabCmd::Rename { first, second } => match second {
            Some(new_name) => commands::rename_tab(Some(first), new_name),
            None => commands::rename_tab(None, first),
        },
        TabCmd::Reorder { tab, position } => commands::reorder_tab(tab, position),
        TabCmd::Close { tab } => commands::close_tab(tab),
        TabCmd::Send { first, second } => match second {
            Some(to) => commands::send_tab(Some(first), commands::SpaceTarget::of(&to)),
            None => commands::send_tab(None, commands::SpaceTarget::of(&first)),
        },
    }
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    if let Cmd::External(args) = cli.command {
        return run_external(args);
    }
    // Run from a keybind or the sidebar, nobody sees stderr, so say it in a
    // notification.
    // `watch` ends whenever Hyprland restarts, and the plugin restarts it: not
    // worth a notification. Nor is `renumber`, which Hyprland runs as every
    // tab comes and goes: one that fails would fail again each time, and the
    // tabs' numbers show it.
    let unseen = !matches!(
        cli.command,
        Cmd::Ls { .. }
            | Cmd::Current { .. }
            | Cmd::Events { .. }
            | Cmd::Meta(MetaCmd::Get { .. })
            | Cmd::Status(..)
            | Cmd::Watch { .. }
            | Cmd::Shell { .. }
            | Cmd::Renumber
    ) && !std::io::stderr().is_terminal();

    let result = match cli.command {
        Cmd::New {
            dir,
            name,
            silent,
            json,
            exec,
            command,
        } => commands::new(commands::NewOptions {
            dir,
            name,
            silent,
            json,
            exec,
            command,
        }),
        Cmd::Current { json } => commands::current(json),
        Cmd::Go {
            space,
            nth,
            no_warp,
        } => match nth {
            Some(n) => commands::go_nth(n, no_warp),
            None => commands::go(space.unwrap_or_default(), no_warp),
        },
        Cmd::Next => commands::step(true),
        Cmd::Prev => commands::step(false),
        Cmd::Ls { json } => commands::ls(json),
        Cmd::Rename { first, second } => match second {
            Some(new_name) => commands::rename(Some(first), new_name),
            None => commands::rename(None, first),
        },
        Cmd::Icon { first, second } => match second {
            Some(icon) => commands::icon(Some(first), icon),
            None => commands::icon(None, first),
        },
        Cmd::Meta(MetaCmd::Get { space, key }) => commands::meta_get(space, key),
        Cmd::Meta(MetaCmd::Set {
            space,
            key,
            value,
            json,
        }) => commands::meta_set(space, key, value, json),
        Cmd::Meta(MetaCmd::Rm { space, key }) => commands::meta_rm(space, key),
        Cmd::Status(StatusCmd::Set {
            state,
            space,
            window,
            pid,
        }) => commands::status_set(state, commands::StatusTarget { space, window, pid }),
        Cmd::Status(StatusCmd::Clear { space, window, pid }) => {
            commands::status_clear(commands::StatusTarget { space, window, pid })
        }
        Cmd::Reorder { space, position } => commands::reorder(space, position),
        Cmd::Close { space } => commands::close(space),
        Cmd::Restore { file, auto } => commands::restore(file, auto),
        Cmd::Terminal {
            space,
            beside,
            silent,
            json,
            exec,
            command,
        } => commands::open_terminal(commands::TerminalOptions {
            space,
            beside,
            silent,
            json,
            exec,
            command,
        }),
        Cmd::Browser { url } => commands::open_browser(url),
        Cmd::Events { types, no_snapshot } => events::events(types, no_snapshot),
        Cmd::Watch { sounds } => watch::watch(sounds),
        Cmd::Shell {
            in_shell,
            resume,
            command,
        } => shell::shell(in_shell, resume, command),
        Cmd::Renumber => commands::renumber(),
        Cmd::Tab(command) => run_tab(command),
        Cmd::Window(WindowCmd::Ls { json }) => commands::list_windows(json),
        Cmd::Window(WindowCmd::Send {
            space,
            silent,
            window,
        }) => commands::send_window(space, silent, window.as_deref()),
        Cmd::Window(WindowCmd::Go { window }) => commands::go_to_window(&window),
        Cmd::Window(WindowCmd::Tab { n, silent, window }) => {
            commands::window_to_tab(n, silent, window.as_deref())
        }
        Cmd::External(_) => unreachable!("handled before match"),
    };

    match result {
        Ok(()) => ExitCode::SUCCESS,
        // `space ls | head` closing the pipe early isn't an error.
        Err(e)
            if e.chain().any(|cause| {
                cause
                    .downcast_ref::<std::io::Error>()
                    .is_some_and(|io| io.kind() == std::io::ErrorKind::BrokenPipe)
            }) =>
        {
            ExitCode::SUCCESS
        }
        Err(e) => {
            let message = format!("{e:#}");
            eprintln!("space: {message}");
            if unseen {
                notify(&message);
            }
            ExitCode::FAILURE
        }
    }
}

fn run_external(args: Vec<OsString>) -> ExitCode {
    let Some((first, rest)) = args.split_first() else {
        return ExitCode::from(2);
    };
    let name = first.to_string_lossy();
    let Some(bin) = shell::resolve_companion(&name) else {
        eprintln!(
            "error: unrecognized subcommand '{name}'\n\nUsage: space <COMMAND>\n\nFor more information, try '--help'."
        );
        return ExitCode::from(2);
    };
    let err = Command::new(&bin).args(rest).exec();
    eprintln!("space: can't run {}: {err}", bin.display());
    ExitCode::FAILURE
}

fn notify(message: &str) {
    let _ = Command::new("notify-send")
        .args(["--app-name=Spaces", "Spaces", message])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
}
