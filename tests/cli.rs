//! Runs the `space` binary against a fake Hyprland that speaks the same
//! socket protocol, with its own home, config and state directories.

use std::fs;
use std::io::{Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

#[derive(Default)]
struct Hyprland {
    /// Name of the focused workspace.
    active: String,
    /// What the monitor you aren't on shows, with two plugged in: `eDP-1`,
    /// whose workspaces are numbered 1-10, and `DP-1`, whose are 11-20.
    elsewhere: Option<String>,
    /// Whether the second was unplugged, its workspaces left on the first.
    unplugged: bool,
    /// Workspaces as (id, name).
    workspaces: Vec<(i64, String)>,
    /// Windows, by the name of the workspace each is on.
    windows: Vec<String>,
    /// Each window's address, alongside `windows`.
    addresses: Vec<u32>,
    next_address: u32,
    /// Whether Omarchy's `o.workspaces` Lua module is loaded.
    omarchy: bool,
    /// Whether `hl.dsp.exec_cmd` takes rules, as Hyprland 0.56 does.
    exec_rules: bool,
    /// How long a terminal it runs takes to show its window.
    terminal_start: Duration,
    /// Windows still starting: when each shows up, where, and its address.
    starting: Vec<(Instant, String, u32)>,
    /// The fake home, which commands it runs see as `HOME`.
    home: PathBuf,
    /// Whoever listens to Hyprland's events, as `space watch` does.
    listeners: Arc<Mutex<Vec<UnixStream>>>,
    /// Every dispatch received.
    dispatched: Vec<String>,
    /// Every script received.
    evaluated: Vec<String>,
    /// The class of windows each rule on has open somewhere, and where, by
    /// the rule's name.
    classes_on: std::collections::HashMap<String, (String, String)>,
    /// The titles of restored windows' placeholders opened via `qs -p`.
    placeholders: Vec<String>,
    /// Windows run by another window's process, by that one's address.
    shared: std::collections::HashMap<u32, u32>,
    /// Explicit PID overrides for windows, by address (used to test real `/proc` ancestry).
    pids: std::collections::HashMap<u32, u32>,
    /// The classes of windows that aren't terminals.
    classes: std::collections::HashMap<u32, String>,
    /// The titles of windows, by address.
    titles: std::collections::HashMap<u32, String>,
    /// Windows that float.
    floating: std::collections::HashSet<u32>,
    /// Extra program substrings -> class for reported-restore apps in tests.
    custom_apps: std::collections::HashMap<String, String>,
    /// How many windows a single launch of `class` opens (default 1).
    windows_per_start: std::collections::HashMap<String, usize>,
    /// Classes whose spawned windows don't inherit `SPACES_RESTORE` (simulating
    /// handoff to an already-running single-instance process).
    drops_token: std::collections::HashSet<String>,
    /// Whether it says how windows are laid out, as 0.56 does.
    layouts: bool,
    /// Whether it answers with something unreadable.
    garbled: bool,
    /// How long going to a workspace takes it.
    slow: Duration,
    next_named_id: i64,
    /// The address of each workspace that was renamed, by its name now. A
    /// workspace made by `name:s1:2` keeps `s1:2` as its address when renamed
    /// (Hyprland 0.57), and a selector `name:` matches the address.
    addresses_of: std::collections::HashMap<String, String>,
}

/// What runs on the desktop the tests run on: none of it may, as it would open
/// real windows there. Omarchy's launchers run what they're given, and its
/// terminal notes the folder it was opened in, what it was to run and what to
/// pick up; what isn't expected to run at all notes that it did.
const STUBS: &[(&str, &str)] = &[
    ("setsid", "exec \"$@\""),
    ("uwsm-app", "shift; exec \"$@\""),
    (
        "xdg-terminal-exec",
        "[ \"$1\" = --print-id ] && { echo kitty.desktop; exit 0; }\n\
         pwd >> \"$HOME/launched\"\n\
         shift; echo \"$*\" >> \"$HOME/ran\"\n\
         echo \"$SPACES_RESUME\" >> \"$HOME/resumed\"\n\
         echo \"$SPACES_RUN\" >> \"$HOME/runs\"\n\
         echo \"$SPACE_ID\" >> \"$HOME/space_ids\"",
    ),
    ("ghostty", "pwd >> \"$HOME/launched-for-real\""),
    ("kitty", "pwd >> \"$HOME/launched-for-real\""),
    ("chromium", "pwd >> \"$HOME/launched-for-real\""),
    ("chrome-stub", "pwd >> \"$HOME/launched-for-real\""),
    ("qs", "echo qs >> \"$HOME/launched-for-real\""),
];

/// Browsers: their desktop entry, which is their windows' class too, and the
/// program it runs.
const BROWSERS: &[(&str, &str)] = &[("chromium", "chromium"), ("google-chrome", "chrome-stub")];

/// Other apps: their desktop entry, their windows' class, and the program it
/// runs.
const APPS: &[(&str, &str, &str)] = &[
    ("files", "Files", "files-stub"),
    ("org.pwmt.zathura", "org.pwmt.zathura", "zathura-stub"),
];

/// A PATH on which those come first.
fn safe_path(home: &Path) -> String {
    let stubs = home.join("stubs");
    format!("{}:{}", stubs.display(), std::env::var("PATH").unwrap())
}

/// `space`, with none of the environment it's run from but `PATH`, and at home
/// in `home`: so the `[terminal] wrapper` in your own `config.toml`, or
/// Rex's variables, can't reach a test that runs `space shell`.
fn isolated_space(home: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_space"));
    command
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home.join(".config"));
    command
}

fn write_stubs(home: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let stubs = home.join("stubs");
    fs::create_dir_all(&stubs).unwrap();
    let entries = home.join(".local/share/applications");
    fs::create_dir_all(&entries).unwrap();
    for (name, program) in BROWSERS {
        let entry = format!("[Desktop Entry]\nExec={program} %U\n");
        fs::write(entries.join(format!("{name}.desktop")), entry).unwrap();
    }
    for (name, class, program) in APPS {
        let entry =
            format!("[Desktop Entry]\nExec={program} --new-window %U\nStartupWMClass={class}\n");
        fs::write(entries.join(format!("{name}.desktop")), entry).unwrap();
        let stub = stubs.join(program);
        fs::write(&stub, "#!/bin/sh\npwd >> \"$HOME/launched-for-real\"\n").unwrap();
        fs::set_permissions(&stub, fs::Permissions::from_mode(0o755)).unwrap();
    }
    for (name, script) in STUBS {
        let stub = stubs.join(name);
        fs::write(&stub, format!("#!/bin/sh\n{script}\n")).unwrap();
        fs::set_permissions(&stub, fs::Permissions::from_mode(0o755)).unwrap();
    }
}

/// The monitor a workspace is on, by its number.
fn monitor_of(name: &str) -> &'static str {
    let number = name.rsplit(':').next().unwrap().parse::<u8>().unwrap_or(1);
    if number > 10 { "DP-1" } else { "eDP-1" }
}

impl Hyprland {
    /// Goes to a workspace, and to the monitor it's on.
    fn go(&mut self, name: String) {
        self.ensure(&name);
        if let Some(elsewhere) = &mut self.elsewhere
            && monitor_of(&name) != monitor_of(&self.active)
        {
            *elsewhere = self.active.clone();
        }
        self.active = name;
    }

    fn ensure(&mut self, name: &str) -> i64 {
        if let Some((id, _)) = self.workspaces.iter().find(|(_, n)| n == name) {
            return *id;
        }
        let id = match name.parse::<i64>() {
            Ok(id) => id,
            Err(_) => {
                self.next_named_id -= 1;
                self.next_named_id
            }
        };
        self.workspaces.push((id, name.to_string()));
        id
    }

    /// What `name:` matches: the workspace's address, the name it was made with.
    fn address(&self, name: &str) -> String {
        self.addresses_of
            .get(name)
            .cloned()
            .unwrap_or_else(|| name.to_string())
    }

    /// The name now of the workspace a `name:` selector means: the one with
    /// that address, or, with none, the name a new one is made with.
    fn resolve(&self, selector: String) -> String {
        let selector = selector.strip_prefix("name:").unwrap_or(&selector);
        self.workspaces
            .iter()
            .find(|(_, name)| self.address(name) == selector)
            .map_or_else(|| selector.to_string(), |(_, name)| name.clone())
    }

    fn workspace_json(&mut self, name: &str) -> Value {
        let id = self.ensure(name);
        let windows = self.windows.iter().filter(|w| *w == name).count();
        let layout = if self.layouts { "dwindle" } else { "" };
        let monitor = if self.unplugged {
            "eDP-1"
        } else {
            monitor_of(name)
        };
        let address = self.address(name);
        json!({ "id": id, "address": address, "name": name, "monitor": monitor, "windows": windows, "tiledLayout": layout })
    }

    /// Hyprland destroys empty workspaces that no monitor shows.
    fn tidy(&mut self) {
        let shown = [Some(self.active.clone()), self.elsewhere.clone()];
        let windows = self.windows.clone();
        self.workspaces
            .retain(|(_, n)| shown.contains(&Some(n.clone())) || windows.contains(n));
        let kept: Vec<String> = self.workspaces.iter().map(|(_, n)| n.clone()).collect();
        self.addresses_of.retain(|name, _| kept.contains(name));
    }

    /// Shows the windows that have started by now.
    fn show_started(&mut self) {
        let now = Instant::now();
        let (started, starting) = std::mem::take(&mut self.starting)
            .into_iter()
            .partition(|(at, ..)| *at <= now);
        self.starting = starting;
        let started: Vec<(Instant, String, u32)> = started;
        for (_, workspace, address) in started {
            self.ensure(&workspace);
            self.windows.push(workspace);
            self.addresses.push(address);
        }
    }

    fn handle(&mut self, request: &str) -> String {
        self.show_started();
        if let Some(batch) = request.strip_prefix("[[BATCH]]") {
            if self.garbled {
                return "unknown request".into();
            }
            let replies: Vec<String> = batch.split(';').map(|r| self.handle(r)).collect();
            return replies.join("\n\n\n");
        }
        match request {
            "j/activeworkspace" => {
                let active = self.active.clone();
                self.workspace_json(&active).to_string()
            }
            "j/getoption general:layout" if self.layouts => {
                json!({ "option": "general:layout", "str": "dwindle" }).to_string()
            }
            "j/workspaces" => {
                let names: Vec<String> = self.workspaces.iter().map(|(_, n)| n.clone()).collect();
                Value::Array(names.iter().map(|n| self.workspace_json(n)).collect()).to_string()
            }
            "j/monitors" => {
                let shown = [Some(self.active.clone()), self.elsewhere.clone()];
                let unplugged = self.unplugged;
                let monitors = shown.into_iter().flatten().map(|name| {
                    let id = self.ensure(&name);
                    let monitor = if unplugged { "eDP-1" } else { monitor_of(&name) };
                    let focused = name == self.active;
                    json!({ "name": monitor, "focused": focused, "refreshRate": 60.0, "x": 0, "y": 0, "width": 1920.0, "height": 1080.0, "scale": 1.0, "activeWorkspace": { "id": id, "name": name } })
                });
                Value::Array(monitors.collect()).to_string()
            }
            "j/clients" => {
                let windows = self.windows.clone();
                let addresses = self.addresses.clone();
                Value::Array(
                    windows
                        .iter()
                        .zip(addresses)
                        .map(|(ws, address)| {
                            let id = self.ensure(ws);
                            let class = self.classes.get(&address).cloned().unwrap_or_default();
                            let title = self.titles.get(&address).cloned().unwrap_or_default();
                            let pid = self
                                .pids
                                .get(&address)
                                .copied()
                                .unwrap_or_else(|| 1000 + self.shared.get(&address).unwrap_or(&address));
                            json!({ "address": format!("0x{address:x}"), "class": class, "title": title, "floating": self.floating.contains(&address), "stableId": format!("{address:x}"), "pid": pid, "workspace": { "id": id, "name": ws } })
                        })
                        .collect(),
                )
                .to_string()
            }
            // The newest window on the focused workspace has focus.
            "j/activewindow" => match self.windows.iter().rposition(|w| *w == self.active) {
                Some(i) => {
                    let address = self.addresses[i];
                    json!({ "address": format!("0x{address:x}") }).to_string()
                }
                None => "{}".into(),
            },
            _ => match request.strip_prefix("dispatch ") {
                Some(expression) => {
                    self.dispatched.push(expression.to_string());
                    let reply = self.dispatch(expression);
                    self.tidy();
                    reply
                }
                None => match request.strip_prefix("eval ") {
                    Some(script) => {
                        if script.contains("hl.window_rule(")
                            && script.contains("omarchy-spaces-restore-")
                        {
                            let on = script.split("workspace = \"").nth(1).unwrap();
                            let on = on.split(" silent").next().unwrap();
                            let on = on.strip_prefix("name:").unwrap_or(on).to_string();
                            let class = script.split("class = \"").nth(1).unwrap();
                            let class = class.split('"').next().unwrap().to_string();
                            let name = script.split("name = \"").nth(1).unwrap();
                            let name = name.split('"').next().unwrap().to_string();
                            match script.contains("enabled = true") {
                                true => drop(self.classes_on.insert(name, (class, on))),
                                false => drop(self.classes_on.remove(&name)),
                            }
                        } else if script.contains("__omarchy_spaces_restore_rules")
                            && script.contains("set_enabled(false)")
                        {
                            self.classes_on
                                .retain(|name, _| !name.starts_with("omarchy-spaces-restore-"));
                        } else if script.contains("spaces.internal.show(") {
                            let name = script.split("spaces.internal.show(\"").nth(1).unwrap();
                            let name = name.split('"').next().unwrap();
                            assert!(self.workspaces.iter().any(|(_, n)| n == name));
                            self.elsewhere = Some(name.to_string());
                            self.tidy();
                        } else {
                            // Windows moved and workspaces renamed or gone
                            // to by a script, one to a line, and windows moved
                            // by a tab's layout script.
                            let mut reply = String::from("ok");
                            for line in script.lines() {
                                let trimmed = line.trim();
                                let inner = trimmed
                                    .strip_prefix("local ok, err = pcall(function() ")
                                    .and_then(|l| l.strip_suffix(" end)"))
                                    .unwrap_or(trimmed);
                                let moved = inner.strip_prefix("hl.dispatch(").filter(|l| {
                                    l.starts_with("hl.dsp.window.move(")
                                        || l.starts_with("hl.dsp.workspace.rename(")
                                        || l.starts_with("hl.dsp.focus({ workspace")
                                        || l.starts_with("o.workspaces.focus(")
                                });
                                let moved = moved.or_else(|| {
                                    inner
                                        .strip_prefix("go(")
                                        .filter(|l| l.starts_with("hl.dsp.window.move({ workspace"))
                                });
                                if let Some(moved) = moved {
                                    let moved = moved.strip_suffix(')').unwrap_or(moved);
                                    let res = self.dispatch(moved);
                                    if res != "ok" {
                                        reply = res;
                                    }
                                }
                            }
                            self.tidy();
                            self.evaluated.push(script.to_string());
                            return reply;
                        }
                        "ok".into()
                    }
                    None => "unknown request".into(),
                },
            },
        }
    }

    /// Notes the token `space restore` gave the process of the window at
    /// `address`, from the command that started it, where `terminal::given`
    /// reads it in tests.
    fn note_given(&self, address: u32, command: &str) {
        let Some(token) = command.split("SPACES_RESTORE='").nth(1) else {
            return;
        };
        let token = token.split('\'').next().unwrap();
        let pid = self.pids.get(&address).copied().unwrap_or(1000 + address);
        let dir = self.home.parent().unwrap().join("environs");
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join(pid.to_string()),
            format!("SPACES_RESTORE={token}\n"),
        )
        .unwrap();
    }

    fn dispatch(&mut self, expression: &str) -> String {
        let quoted = |e: &str| {
            let start = e.find("workspace = \"")? + "workspace = \"".len();
            let end = start + e[start..].find('"')?;
            Some(e[start..end].to_string())
        };
        let number = |e: &str| {
            let start = e.find('(')? + 1;
            e[start..]
                .split([',', ')'])
                .next()?
                .trim()
                .parse::<u8>()
                .ok()
        };

        let field = |e: &str, key: &str| {
            let start = e.find(&format!("{key} = \""))? + key.len() + 4;
            let end = start + e[start..].find('"')?;
            Some(e[start..end].to_string())
        };

        let browser = BROWSERS
            .iter()
            .find(|(_, program)| expression.contains(&format!("'{program}' '--profile")))
            .map(|(class, _)| class.to_string());
        let desktop_app = APPS
            .iter()
            .find(|(id, _, _)| expression.contains(&format!("'{id}.desktop'")))
            .map(|(_, class, _)| class.to_string());
        let custom_app = self
            .custom_apps
            .iter()
            .find(|(prog, _)| expression.contains(&format!("'{prog}'")))
            .map(|(_, class)| class.clone());
        if expression.starts_with("hl.dsp.exec_cmd(")
            && let Some(class) = browser.or(desktop_app).or(custom_app)
        {
            let escaped = class.replace('.', "\\.");
            let on = self
                .classes_on
                .values()
                .find(|(of, _)| *of == format!("^{escaped}$"))
                .map_or(self.active.clone(), |(_, on)| on.clone());
            let count = self.windows_per_start.get(&class).copied().unwrap_or(1);
            let keep_token = !self.drops_token.contains(&class);
            let mut opened = Vec::new();
            for _ in 0..count {
                self.next_address += 1;
                let address = self.next_address;
                self.classes.insert(address, class.clone());
                if keep_token {
                    self.note_given(address, expression);
                }
                self.starting.push((Instant::now(), on.clone(), address));
                opened.push(address);
            }
            self.show_started();
            let listeners = Arc::clone(&self.listeners);
            thread::spawn(move || {
                // Slower than placeholders (100ms), as browsers/apps are.
                thread::sleep(Duration::from_millis(150));
                for address in opened {
                    for stream in listeners.lock().unwrap().iter_mut() {
                        let _ = writeln!(stream, "openwindow>>{address:x},{on},{class},New Tab");
                    }
                    thread::sleep(Duration::from_millis(20));
                }
            });
            return "ok".into();
        }
        if expression.starts_with("hl.dsp.exec_cmd(") {
            if !self.exec_rules {
                return "error: exec_cmd: bad argument 2".into();
            }
            // Run it, as Hyprland does, and open its window where the rule
            // says, without going there.
            let start = "hl.dsp.exec_cmd(\"".len();
            let end = expression.find("\", { workspace").unwrap();
            let command = expression[start..end]
                .replace("\\\"", "\"")
                .replace("\\\\", "\\");
            let workspace = field(expression, "workspace").unwrap();
            let workspace = self.resolve(workspace.trim_end_matches(" silent").to_string());
            if let Some(list) = command.split("SPACES_PLACEHOLDERS='").nth(1)
                && command.contains(" qs -p ")
            {
                assert!(
                    self.classes_on
                        .contains_key("omarchy-spaces-restore-placeholders"),
                    "placeholder rule must be enabled before launching qs"
                );
                let list: Vec<Value> =
                    serde_json::from_str(list.split('\'').next().unwrap()).unwrap();
                for window in list {
                    let title = window["title"].as_str().unwrap().to_string();
                    self.next_address += 1;
                    let address = self.next_address;
                    self.classes.insert(address, "org.quickshell".into());
                    self.titles.insert(address, title.clone());
                    self.windows.push(workspace.clone());
                    self.addresses.push(address);
                    self.ensure(&workspace);
                    self.placeholders.push(title.clone());
                    let listeners = Arc::clone(&self.listeners);
                    let on = workspace.clone();
                    thread::spawn(move || {
                        thread::sleep(Duration::from_millis(100));
                        for stream in listeners.lock().unwrap().iter_mut() {
                            let _ = writeln!(
                                stream,
                                "openwindow>>{address:x},{on},org.quickshell,{title}"
                            );
                        }
                    });
                }
                return "ok".into();
            }
            std::process::Command::new("sh")
                .arg("-c")
                .arg(&command)
                .env_clear()
                .env("PATH", safe_path(&self.home))
                .env("HOME", &self.home)
                .env("XDG_RUNTIME_DIR", self.home.parent().unwrap().join("run"))
                .status()
                .unwrap();
            self.next_address += 1;
            let address = self.next_address;
            self.note_given(address, &command);
            let start = self.terminal_start;
            self.starting
                .push((Instant::now() + start, workspace.clone(), address));
            self.show_started();
            // Hyprland says so once the window maps, a moment later, as a
            // real terminal takes to start: by then whoever asked to be
            // told has been heard.
            let listeners = Arc::clone(&self.listeners);
            thread::spawn(move || {
                thread::sleep(start + Duration::from_millis(50));
                for stream in listeners.lock().unwrap().iter_mut() {
                    let _ = writeln!(stream, "openwindow>>{address:x},{workspace},kitty,zsh");
                }
            });
            return "ok".into();
        }
        if expression.starts_with("o.workspaces.") && !self.omarchy {
            return "error: attempt to index a nil value (global 'o')".into();
        }
        if expression.starts_with("hl.dsp.focus(") {
            if let Some(monitor) = field(expression, "monitor") {
                if monitor_of(&self.active) != monitor {
                    let there = self.elsewhere.clone().expect("a second monitor");
                    self.go(there);
                }
                return "ok".into();
            }
            if let Some(window) = field(expression, "window") {
                let address = window.strip_prefix("address:0x").unwrap();
                let address = u32::from_str_radix(address, 16).unwrap();
                let Some(index) = self.addresses.iter().position(|a| *a == address) else {
                    return "error: no such window".into();
                };
                let target = self.windows[index].clone();
                self.go(target);
                return "ok".into();
            }
            let target = self.resolve(quoted(expression).unwrap());
            thread::sleep(self.slow);
            self.go(target);
        } else if expression.starts_with("hl.dsp.window.close(") {
            let address = field(expression, "window").unwrap();
            let address = address.strip_prefix("address:0x").unwrap();
            let address = u32::from_str_radix(address, 16).unwrap();
            let Some(index) = self.addresses.iter().position(|a| *a == address) else {
                return "error: no such window".into();
            };
            self.windows.remove(index);
            self.addresses.remove(index);
        } else if expression.starts_with("hl.dsp.workspace.rename(") {
            let from = self.resolve(quoted(expression).unwrap());
            let to = field(expression, "name").unwrap();
            let address = self.address(&from);
            let Some(renamed) = self.workspaces.iter_mut().find(|(_, n)| *n == from) else {
                return "warning: no such workspace".into();
            };
            renamed.1 = to.clone();
            self.addresses_of.remove(&from);
            if address != to {
                self.addresses_of.insert(to.clone(), address);
            }
            for window in self.windows.iter_mut().filter(|w| **w == from) {
                *window = to.clone();
            }
            if self.active == from {
                self.active = to;
            }
        } else if expression.starts_with("hl.dsp.window.move(") && expression.contains("address:") {
            let target = self.resolve(quoted(expression).unwrap());
            let address = field(expression, "window").unwrap();
            let address = address.strip_prefix("address:0x").unwrap();
            let address = u32::from_str_radix(address, 16).unwrap();
            let Some(index) = self.addresses.iter().position(|a| *a == address) else {
                return "error: no such window".into();
            };
            self.ensure(&target);
            self.windows[index] = target.clone();
            if expression.contains("follow = true") {
                self.active = target;
            }
        } else if expression.starts_with("hl.dsp.window.set_prop(") {
            let address = field(expression, "window").unwrap();
            let address = address.strip_prefix("address:0x").unwrap();
            let address = u32::from_str_radix(address, 16).unwrap();
            if !self.addresses.contains(&address) {
                return "error: no such window".into();
            }
        } else if expression.starts_with("o.workspaces.focus(") {
            let block = if monitor_of(&self.active) == "DP-1" {
                10
            } else {
                0
            };
            self.go((number(expression).unwrap() + block).to_string());
        } else if expression.starts_with("hl.dsp.window.move(")
            || expression.starts_with("o.workspaces.move_window(")
        {
            let (target, follow) = if expression.starts_with("hl.") {
                (
                    self.resolve(quoted(expression).unwrap()),
                    expression.contains("follow = true"),
                )
            } else {
                (
                    number(expression).unwrap().to_string(),
                    !expression.contains("false"),
                )
            };
            let Some(index) = self.windows.iter().position(|w| *w == self.active) else {
                return "error: no window".into();
            };
            self.ensure(&target);
            self.windows[index] = target.clone();
            if follow {
                self.active = target;
            }
        } else {
            return format!("error: unknown dispatch {expression}");
        }
        "ok".into()
    }
}

struct Env {
    root: tempfile::TempDir,
    hypr: Arc<Mutex<Hyprland>>,
    /// Whoever listens to Hyprland's events, as `space watch` does.
    listeners: Arc<Mutex<Vec<UnixStream>>>,
}

impl Env {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let socket_dir = root.path().join("run/hypr/test");
        fs::create_dir_all(&socket_dir).unwrap();
        fs::create_dir_all(root.path().join("home/Projects")).unwrap();
        let listener = UnixListener::bind(socket_dir.join(".socket.sock")).unwrap();

        let listeners = Arc::new(Mutex::new(Vec::new()));
        let hypr = Arc::new(Mutex::new(Hyprland {
            active: "1".into(),
            omarchy: true,
            exec_rules: true,
            home: root.path().join("home"),
            listeners: Arc::clone(&listeners),
            ..Default::default()
        }));
        hypr.lock().unwrap().ensure("1");
        let served = Arc::clone(&hypr);
        thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { break };
                // Like Hyprland, read one request without waiting for EOF.
                let mut buf = [0u8; 8192];
                let n = stream.read(&mut buf).unwrap_or(0);
                let request = String::from_utf8_lossy(&buf[..n]).to_string();
                let reply = served.lock().unwrap().handle(&request);
                let _ = stream.write_all(reply.as_bytes());
            }
        });
        let events = UnixListener::bind(socket_dir.join(".socket2.sock")).unwrap();
        let joined = Arc::clone(&listeners);
        thread::spawn(move || {
            for stream in events.incoming() {
                let Ok(stream) = stream else { break };
                joined.lock().unwrap().push(stream);
            }
        });
        fs::create_dir_all(root.path().join("cwds")).unwrap();
        let env = Self {
            root,
            hypr,
            listeners,
        };
        write_stubs(&env.home());
        env
    }

    fn home(&self) -> PathBuf {
        self.root.path().join("home")
    }

    fn state(&self) -> PathBuf {
        self.home().join(".local/state/omarchy-spaces")
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_space"));
        command
            .args(args)
            .current_dir(self.home())
            .env_clear()
            .env("PATH", safe_path(&self.home()))
            .env("HOME", self.home())
            .env("XDG_RUNTIME_DIR", self.root.path().join("run"))
            .env("HYPRLAND_INSTANCE_SIGNATURE", "test")
            .env("SPACES_FAKE_CWDS", self.cwds());
        command
    }

    /// Sends a Hyprland event (`openwindow>>...`) to whoever listens.
    fn event(&self, line: &str) {
        for stream in self.listeners.lock().unwrap().iter_mut() {
            let _ = writeln!(stream, "{line}");
        }
    }

    /// Hyprland goes away: its event socket closes.
    fn end_events(&self) {
        for stream in self.listeners.lock().unwrap().drain(..) {
            let _ = stream.shutdown(std::net::Shutdown::Both);
        }
    }

    /// Where each fake terminal's folder is: a symlink per pid.
    fn cwds(&self) -> PathBuf {
        self.root.path().join("cwds")
    }

    /// Opens a terminal window whose shell is in `dir`; returns its address.
    fn add_terminal(&self, workspace: &str, dir: &Path) -> String {
        let address = self.add_window(workspace);
        self.cd(&address, dir);
        address
    }

    /// The terminal at `address` changes folder.
    fn cd(&self, address: &str, dir: &Path) {
        let pid = 1000 + u32::from_str_radix(address.trim_start_matches("0x"), 16).unwrap();
        let link = self.cwds().join(pid.to_string());
        let _ = fs::remove_file(&link);
        std::os::unix::fs::symlink(dir, link).unwrap();
    }

    /// The terminal at `address` starts running `program`, or goes back to
    /// its prompt with `None`.
    fn run_program(&self, address: &str, program: Option<&str>) {
        let pid = 1000 + u32::from_str_radix(address.trim_start_matches("0x"), 16).unwrap();
        let file = self.cwds().join(format!("{pid}.program"));
        match program {
            Some(program) => fs::write(file, program).unwrap(),
            None => {
                let _ = fs::remove_file(file);
            }
        }
    }

    /// The agent in the terminal at `address` notes what it's doing.
    fn agent_is(&self, address: &str, word: &str) {
        let file = self.agent_file(address);
        // In one step, as a reader would see half of it otherwise.
        let tmp = file.with_extension("tmp");
        fs::write(&tmp, word).unwrap();
        fs::rename(tmp, file).unwrap();
    }

    fn agent_exits(&self, address: &str) {
        fs::remove_file(self.agent_file(address)).unwrap();
    }

    fn agent_file(&self, address: &str) -> PathBuf {
        let pid = 1000 + u32::from_str_radix(address.trim_start_matches("0x"), 16).unwrap();
        self.cwds().join(format!("{pid}.agent"))
    }

    /// The address of the newest window, such as the terminal `space new`
    /// opened.
    fn newest_window(&self) -> String {
        format!(
            "0x{:x}",
            self.hypr.lock().unwrap().addresses.last().unwrap()
        )
    }

    /// The workspace the window at `address` is on.
    fn window_place(&self, address: &str) -> String {
        let hypr = self.hypr.lock().unwrap();
        let address = u32::from_str_radix(address.trim_start_matches("0x"), 16).unwrap();
        let i = hypr.addresses.iter().position(|a| *a == address).unwrap();
        hypr.windows[i].clone()
    }

    fn close_window(&self, address: &str) {
        let mut hypr = self.hypr.lock().unwrap();
        let address = u32::from_str_radix(address.trim_start_matches("0x"), 16).unwrap();
        let i = hypr.addresses.iter().position(|a| *a == address).unwrap();
        hypr.windows.remove(i);
        hypr.addresses.remove(i);
        hypr.pids.remove(&address);
        hypr.tidy();
    }

    /// The window at `address` is titled `title`, of an app of class `class`.
    fn title_window(&self, address: &str, class: &str, title: &str) {
        let address = u32::from_str_radix(address.trim_start_matches("0x"), 16).unwrap();
        let mut hypr = self.hypr.lock().unwrap();
        hypr.classes.insert(address, class.into());
        hypr.titles.insert(address, title.into());
    }

    fn set_pid(&self, address: &str, pid: u32) {
        let address = u32::from_str_radix(address.trim_start_matches("0x"), 16).unwrap();
        self.hypr.lock().unwrap().pids.insert(address, pid);
    }

    fn move_window(&self, address: &str, workspace: &str) {
        let mut hypr = self.hypr.lock().unwrap();
        let address = u32::from_str_radix(address.trim_start_matches("0x"), 16).unwrap();
        let i = hypr.addresses.iter().position(|a| *a == address).unwrap();
        hypr.ensure(workspace);
        hypr.windows[i] = workspace.to_string();
        hypr.tidy();
    }

    /// The folders the first `count` terminals were opened in, waiting a
    /// moment for them: the terminal command runs on its own.
    fn launched(&self, count: usize) -> Vec<String> {
        let file = self.home().join("launched");
        let mut lines = Vec::new();
        for _ in 0..100 {
            let text = fs::read_to_string(&file).unwrap_or_default();
            lines = text.lines().map(str::to_string).collect();
            if lines.len() >= count && text.ends_with('\n') {
                break;
            }
            thread::sleep(std::time::Duration::from_millis(20));
        }
        lines
    }

    /// A folder under the fake home, made if needed.
    fn dir(&self, path: &str) -> PathBuf {
        let dir = self.home().join(path);
        fs::create_dir_all(&dir).unwrap();
        fs::canonicalize(dir).unwrap()
    }

    fn ls_json(&self) -> Vec<Value> {
        let mut list: Value = serde_json::from_str(&self.ok(&["ls", "--json"])).unwrap();
        assert_eq!(list["version"], 2);
        match list["spaces"].take() {
            Value::Array(rows) => rows,
            other => panic!("{other}"),
        }
    }

    /// The names given to tabs, by their ids, of the space in row `n`.
    fn tab_names(&self, n: usize) -> Value {
        let rows = self.ls_json();
        let named = rows[n]["tabs"].as_array().unwrap().iter();
        named
            .filter(|tab| tab["named"] == true)
            .map(|tab| (tab["id"].as_str().unwrap().into(), tab["label"].clone()))
            .collect::<serde_json::Map<_, _>>()
            .into()
    }

    /// The ids of the first space's tabs and the numbers they show.
    fn tab_slots(&self) -> Value {
        let rows = self.ls_json();
        let tabs = rows[1]["tabs"].as_array().unwrap().iter();
        tabs.map(|tab| json!([tab["id"], tab["slot"]])).collect()
    }

    fn run(&self, args: &[&str]) -> Output {
        self.command(args).output().unwrap()
    }

    #[track_caller]
    fn ok(&self, args: &[&str]) -> String {
        let out = self.run(args);
        assert!(
            out.status.success(),
            "space {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    }

    #[track_caller]
    fn fails(&self, args: &[&str]) -> String {
        let out = self.run(args);
        assert!(!out.status.success(), "space {args:?} should have failed");
        String::from_utf8(out.stderr).unwrap()
    }

    fn active(&self) -> String {
        self.hypr.lock().unwrap().active.clone()
    }

    fn set_active(&self, name: &str) {
        let mut hypr = self.hypr.lock().unwrap();
        hypr.ensure(name);
        hypr.active = name.into();
    }

    /// Plugs in a second monitor, showing a workspace, numbered 11-20.
    fn plug_in(&self, shows: &str) {
        fs::create_dir_all(self.home().join(".local/state/omarchy")).unwrap();
        fs::write(
            self.home().join(".local/state/omarchy/monitor-workspaces"),
            "0\teDP-1\tBOE\n1\tDP-1\tStudioDisplay\n",
        )
        .unwrap();
        let mut hypr = self.hypr.lock().unwrap();
        hypr.ensure(shows);
        hypr.unplugged = false;
        hypr.elsewhere = Some(shows.into());
    }

    /// Leaves one monitor, with everything on it.
    fn unplug(&self) {
        fs::create_dir_all(self.home().join(".local/state/omarchy")).unwrap();
        fs::write(
            self.home().join(".local/state/omarchy/monitor-workspaces"),
            "0\teDP-1\tBOE\n1\t\tStudioDisplay\n",
        )
        .unwrap();
        let mut hypr = self.hypr.lock().unwrap();
        hypr.unplugged = true;
        hypr.elsewhere = None;
    }

    /// What the monitor you aren't on shows.
    fn elsewhere(&self) -> String {
        self.hypr.lock().unwrap().elsewhere.clone().unwrap()
    }

    fn add_window(&self, workspace: &str) -> String {
        let mut hypr = self.hypr.lock().unwrap();
        hypr.ensure(workspace);
        hypr.windows.push(workspace.into());
        hypr.next_address += 1;
        let address = hypr.next_address;
        hypr.addresses.push(address);
        format!("0x{address:x}")
    }

    fn windows(&self) -> Vec<String> {
        self.hypr.lock().unwrap().windows.clone()
    }

    fn dispatched(&self) -> Vec<String> {
        std::mem::take(&mut self.hypr.lock().unwrap().dispatched)
    }

    fn evaluated(&self) -> Vec<String> {
        std::mem::take(&mut self.hypr.lock().unwrap().evaluated)
    }

    fn write_config(&self, text: &str) {
        let dir = self.home().join(".config/omarchy-spaces");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("config.toml"), text).unwrap();
    }
}

/// A space's terminals in `space ls --json` and `space events`: its windows
/// that have a `terminal`.
fn terminals(space: &Value) -> Vec<Value> {
    space["windows"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|w| w.get("terminal").is_some())
        .cloned()
        .collect()
}

#[test]
fn tab_go_in_home_is_omarchys_workspace() {
    let env = Env::new();
    env.ok(&["tab", "go", "3"]);
    assert_eq!(env.dispatched(), ["o.workspaces.focus(3)"]);
    assert_eq!(env.active(), "3");

    // Already there: nothing to do.
    env.ok(&["tab", "go", "3"]);
    assert!(env.dispatched().is_empty());
}

#[test]
fn tab_go_in_home_without_omarchy_is_the_plain_workspace() {
    let env = Env::new();
    env.hypr.lock().unwrap().omarchy = false;
    env.ok(&["tab", "go", "4"]);
    assert_eq!(
        env.dispatched(),
        [
            "o.workspaces.focus(4)",
            r#"hl.dsp.focus({ workspace = "4" })"#
        ]
    );
    assert_eq!(env.active(), "4");
}

#[test]
fn tab_go_stays_inside_the_space() {
    let env = Env::new();
    env.add_window("s1:1");
    env.set_active("s1:1");
    env.ok(&["tab", "go", "2"]);
    assert_eq!(
        env.dispatched(),
        [r#"hl.dsp.focus({ workspace = "name:s1:2" })"#]
    );
    assert_eq!(env.active(), "s1:2");
    // Past the last tab, a new one after it: tabs have no gaps.
    env.ok(&["tab", "go", "10"]);
    assert_eq!(env.active(), "s1:3");

    let last = fs::read_to_string(env.state().join("last")).unwrap();
    assert!(last.starts_with("s1\t3\t"), "{last}");
}

#[test]
fn go_and_tab_go_no_warp_toggle_cursor_no_warps() {
    let env = Env::new();
    env.add_window("s1:1");
    env.add_window("s1:2");

    // `space go --no-warp` evaluates with cursor.no_warps on, rather than a
    // plain dispatch.
    env.ok(&["go", "--no-warp", "s1"]);
    assert_eq!(env.active(), "s1:1");
    assert!(env.dispatched().is_empty());
    let evals = env.evaluated();
    assert_eq!(evals.len(), 1);
    assert!(
        evals[0].contains("cursor = { no_warps = true }"),
        "{}",
        evals[0]
    );
    assert!(
        evals[0].contains(r#"hl.dsp.focus({ workspace = "name:s1:1" })"#),
        "{}",
        evals[0]
    );
    assert!(
        evals[0].contains("cursor = { no_warps = no_warps }"),
        "{}",
        evals[0]
    );

    // `space tab go --no-warp <n>` and `<id>` both keep the pointer still.
    env.ok(&["tab", "go", "--no-warp", "2"]);
    assert_eq!(env.active(), "s1:2");
    assert!(env.dispatched().is_empty());
    let evals = env.evaluated();
    assert_eq!(evals.len(), 1);
    assert!(
        evals[0].contains(r#"hl.dsp.focus({ workspace = "name:s1:2" })"#),
        "{}",
        evals[0]
    );

    env.ok(&["tab", "go", "--no-warp", "s1:1"]);
    assert_eq!(env.active(), "s1:1");
    assert!(env.dispatched().is_empty());
    let evals = env.evaluated();
    assert_eq!(evals.len(), 1);
    assert!(
        evals[0].contains(r#"hl.dsp.focus({ workspace = "name:s1:1" })"#),
        "{}",
        evals[0]
    );

    // Going to `home` without Omarchy falls back to the plain workspace,
    // still without warping.
    env.hypr.lock().unwrap().omarchy = false;
    env.ok(&["go", "--no-warp", "home"]);
    assert_eq!(env.active(), "1");
    assert!(env.dispatched().is_empty());
    let evals = env.evaluated();
    assert_eq!(evals.len(), 2);
    assert!(evals[0].contains("o.workspaces.focus(1)"), "{}", evals[0]);
    assert!(
        evals[1].contains(r#"hl.dsp.focus({ workspace = "1" })"#),
        "{}",
        evals[1]
    );
}

#[test]
fn renumber_closes_the_gaps_a_tab_leaves() {
    let env = Env::new();
    env.add_terminal("s1:1", &env.dir("ren"));
    env.add_window("s1:3");
    env.add_window("s1:4");
    env.add_window("s2:2");
    env.add_window("2");
    env.add_window("5");
    env.set_active("s1:4");
    env.ok(&["tab", "rename", "s1:4", "server"]);
    env.ok(&["go", "s2"]);

    env.ok(&["renumber"]);
    assert_eq!(
        env.windows(),
        ["s1:1", "s1:2", "s1:3", "s2:1", "2", "5"],
        "home's keep theirs"
    );
    assert_eq!(env.tab_names(1), json!({ "s1:3": "server" }));
    // Going back lands on the tab you left, as it's numbered now.
    env.ok(&["go", "s1"]);
    assert_eq!(env.active(), "s1:3");

    // Nothing to close.
    let renames = |env: &Env| {
        let hypr = env.hypr.lock().unwrap();
        hypr.evaluated
            .iter()
            .filter(|script| script.contains("workspace.rename"))
            .count()
    };
    let before = renames(&env);
    env.ok(&["renumber"]);
    assert_eq!(renames(&env), before);
}

#[test]
fn tab_go_rejects_bad_numbers() {
    let env = Env::new();
    for bad in ["0", "11", "x"] {
        let err = env.fails(&["tab", "go", bad]);
        assert!(err.contains("isn't a tab"), "{err}");
    }
}

#[test]
fn window_tab_takes_the_window_within_the_space() {
    let env = Env::new();
    env.set_active("s1:1");
    env.add_window("s1:1");
    env.add_window("s1:1");

    env.ok(&["window", "tab", "2"]);
    assert_eq!(
        env.dispatched(),
        [r#"hl.dsp.window.move({ workspace = "name:s1:2", follow = true })"#]
    );
    assert_eq!(env.active(), "s1:2");

    env.set_active("s1:1");
    env.ok(&["window", "tab", "3", "--silent"]);
    assert_eq!(
        env.dispatched(),
        [r#"hl.dsp.window.move({ workspace = "name:s1:3", follow = false })"#]
    );
    assert_eq!(env.active(), "s1:1");
    assert_eq!(env.windows(), ["s1:2", "s1:3"]);
}

#[test]
fn window_tab_in_home_uses_omarchy_and_ignores_empty_workspaces() {
    let env = Env::new();
    env.ok(&["window", "tab", "2"]);
    assert!(env.dispatched().is_empty(), "no window to move");

    env.add_window("1");
    env.ok(&["window", "tab", "2", "--silent"]);
    assert_eq!(env.dispatched(), ["o.workspaces.move_window(2, false)"]);
    assert_eq!(env.windows(), ["2"]);
    assert_eq!(env.active(), "1");
}

#[test]
fn send_takes_the_window_to_another_space_where_you_left_it() {
    let env = Env::new();
    env.add_terminal("s1:1", &env.dir("ren"));
    env.add_terminal("s2:1", &env.dir("mail"));
    env.add_window("s2:3");
    env.ok(&["go", "mail"]);
    env.ok(&["tab", "go", "3"]);
    env.ok(&["go", "ren"]);
    env.add_window("s1:1");
    env.dispatched();

    env.ok(&["window", "send", "mail"]);
    assert_eq!(
        env.dispatched(),
        [r#"hl.dsp.window.move({ workspace = "name:s2:3", follow = true })"#]
    );
    assert_eq!(env.active(), "s2:3", "the tab you left mail on");
    let mut windows = env.windows();
    windows.sort();
    assert_eq!(windows, ["s1:1", "s2:1", "s2:3", "s2:3"]);
    env.ok(&["go", "ren"]);
    assert_eq!(env.active(), "s1:1", "ren remembers where you left it");

    // Already there, or no window: nothing to do.
    env.ok(&["window", "send", "s1"]);
    env.set_active("s1:5");
    env.ok(&["window", "send", "mail"]);
    assert!(env.dispatched().iter().all(|d| !d.contains("window.move")));
}

impl Env {
    /// The names of the workspaces there are, as `space` reads them.
    fn workspace_names(&self) -> Vec<String> {
        let mut names: Vec<String> = self
            .hypr
            .lock()
            .unwrap()
            .workspaces
            .iter()
            .map(|(_, name)| name.clone())
            .collect();
        names.sort();
        names
    }

    /// The tabs of space `id` as `renumber` leaves them after its first tab
    /// ended: the workspaces made as `s<n>:2` and `s<n>:3` are named `:1` and
    /// `:2`, and keep their addresses (Hyprland 0.57), so `name:id:1` means no
    /// workspace, and `name:id:2` the one named `:1`.
    fn renamed_space(&self, id: &str, dir: &Path) {
        self.add_terminal(&format!("{id}:2"), dir);
        self.add_window(&format!("{id}:3"));
        self.add_window(&format!("{id}:3"));
        self.ok(&["renumber"]);
        assert_eq!(
            self.hypr.lock().unwrap().address(&format!("{id}:1")),
            format!("{id}:2")
        );
    }
}

#[test]
fn tabs_renamed_by_renumber_are_found_by_their_names() {
    let env = Env::new();
    env.renamed_space("s1", &env.dir("ren"));
    env.set_active("s1:2");
    let windows = env.windows();

    // The first tab is the one with a window, not an empty new one.
    env.ok(&["tab", "go", "1"]);
    assert_eq!(env.active(), "s1:1");
    env.ok(&["tab", "go", "2"]);
    assert_eq!(env.active(), "s1:2");
    assert_eq!(env.workspace_names(), ["s1:1", "s1:2"]);

    // Past the last tab, a new one: not the one whose address its number is.
    env.ok(&["tab", "go", "3"]);
    assert_eq!(
        env.workspace_names().len(),
        3,
        "{:?}",
        env.workspace_names()
    );
    assert_eq!(env.windows(), windows, "no window moved");
    env.ok(&["renumber"]);
    assert_eq!(env.active(), "s1:3");
    assert_eq!(env.workspace_names(), ["s1:1", "s1:2", "s1:3"]);
}

#[test]
fn send_and_window_to_tab_find_renamed_tabs_by_their_names() {
    let env = Env::new();
    env.renamed_space("s1", &env.dir("ren"));
    env.add_terminal("s2:1", &env.dir("mail"));
    env.add_window("s2:1");
    env.add_window("s2:1");
    let tabs = ["s1:1", "s1:2", "s2:1"];
    env.set_active("s1:1");
    env.add_window("s1:1");
    env.dispatched();

    // Within a space whose tabs are renamed: the one the second key means.
    env.ok(&["window", "tab", "2", "--silent"]);
    assert_eq!(env.workspace_names(), tabs);
    let on = |env: &Env, tab: &str| env.windows().iter().filter(|w| *w == tab).count();
    assert_eq!(on(&env, "s1:2"), 3);

    // Into it from another space, with you and silently: onto a tab that is
    // there, not a second one of the same name.
    for silent in [false, true] {
        env.set_active("s2:1");
        let before = on(&env, "s1:1") + on(&env, "s1:2");
        let mut args = vec!["window", "send", "s1"];
        if silent {
            args.push("--silent");
        }
        env.ok(&args);
        assert_eq!(env.workspace_names(), tabs, "silent: {silent}");
        assert_eq!(on(&env, "s1:1") + on(&env, "s1:2"), before + 1);
        env.ok(&["go", "s1"]);
        assert!(["s1:1", "s1:2"].contains(&env.active().as_str()));
    }
    // Past the last tab: a new one, not the tab whose address is s1:3.
    env.set_active("s1:1");
    env.add_window("s1:1");
    let before = on(&env, "s1:2");
    env.ok(&["window", "tab", "3", "--silent"]);
    assert_eq!(on(&env, "s1:2"), before, "not onto the tab named s1:2");
    assert_eq!(env.windows().iter().filter(|w| *w == "s1:4").count(), 1);
}

#[test]
fn sending_a_named_window_moves_it_whatever_has_focus() {
    // The picker names the window it opened on: focus can move before the
    // command runs (to the window under the pointer, as the picker closes).
    // The newest window on the active workspace is the focused one.
    for silent in [false, true] {
        let env = Env::new();
        env.add_terminal("s2:1", &env.dir("mail"));
        let named = env.add_terminal("s1:1", &env.dir("ren"));
        let focused = env.add_terminal("s1:1", &env.dir("ren"));
        env.ok(&["go", "ren"]);
        env.dispatched();

        let mut args = vec!["window", "send", "mail", "--window", &named];
        if silent {
            args.push("--silent");
        }
        env.ok(&args);
        assert_eq!(
            env.dispatched(),
            [format!(
                r#"hl.dsp.window.move({{ workspace = "name:s2:1", follow = {}, window = "address:{named}" }})"#,
                !silent
            )],
            "silent: {silent}"
        );
        assert_eq!(env.window_place(&named), "s2:1", "silent: {silent}");
        assert_eq!(env.window_place(&focused), "s1:1", "silent: {silent}");
        assert_eq!(env.active(), if silent { "s1:1" } else { "s2:1" });
    }
}

#[test]
fn sending_a_named_window_remembers_where_you_left_its_space() {
    // Where you left is the window's own tab, not the one you are on.
    let env = Env::new();
    env.add_terminal("s2:1", &env.dir("mail"));
    let named = env.add_terminal("s1:2", &env.dir("ren"));
    env.add_terminal("s1:2", &env.dir("ren"));
    env.add_window("s1:1");
    env.ok(&["go", "ren"]);
    env.set_active("s1:1");

    env.ok(&["window", "send", "mail", "--window", &named]);
    env.ok(&["go", "ren"]);
    assert_eq!(
        env.active(),
        "s1:2",
        "ren remembers the tab the window left"
    );
}

#[test]
fn sending_a_named_window_from_home_and_to_home() {
    let env = Env::new();
    let named = env.add_window("1");
    env.add_window("1");
    env.add_terminal("s1:1", &env.dir("ren"));
    env.set_active("1");
    env.dispatched();

    // From home, the window isn't the focused one.
    env.ok(&["window", "send", "ren", "--window", &named]);
    assert_eq!(env.window_place(&named), "s1:1");
    assert_eq!(env.active(), "s1:1");

    // To home, by its number rather than for the focused window.
    env.ok(&["go", "ren"]);
    let other = env.add_window("s1:1");
    env.dispatched();
    env.ok(&["window", "send", "home", "--window", &named, "--silent"]);
    assert_eq!(
        env.dispatched(),
        [format!(
            r#"hl.dsp.window.move({{ workspace = "1", follow = false, window = "address:{named}" }})"#
        )]
    );
    assert_eq!(env.window_place(&named), "1");
    assert_eq!(env.window_place(&other), "s1:1");
    assert_eq!(env.active(), "s1:1");
}

#[test]
fn moving_a_named_window_to_a_tab_in_home_on_the_second_monitor() {
    // Tab 3 of the second monitor's plain workspaces is workspace 13.
    let env = Env::new();
    env.plug_in("12");
    let named = env.add_window("12");
    env.add_window("12");
    env.set_active("12");
    env.dispatched();

    env.ok(&["window", "tab", "3", "--window", &named, "--silent"]);
    assert_eq!(env.window_place(&named), "13");
}

#[test]
fn a_named_window_in_the_scratchpad_goes_from_where_you_are() {
    let env = Env::new();
    env.add_terminal("s1:1", &env.dir("ren"));
    env.add_terminal("s2:1", &env.dir("mail"));
    let hidden = env.add_window("special:scratch");
    env.ok(&["go", "ren"]);

    env.ok(&["window", "send", "mail", "--window", &hidden, "--silent"]);
    assert_eq!(env.window_place(&hidden), "s2:1");

    env.ok(&["window", "send", "home", "--window", &hidden, "--silent"]);
    assert_eq!(env.window_place(&hidden), "1");
    env.move_window(&hidden, "special:scratch");
    env.ok(&["window", "tab", "2", "--window", &hidden, "--silent"]);
    assert_eq!(env.window_place(&hidden), "s1:2");
}

#[test]
fn sending_a_window_that_is_gone_does_nothing() {
    let env = Env::new();
    env.add_terminal("s2:1", &env.dir("mail"));
    let gone = env.add_terminal("s1:1", &env.dir("ren"));
    env.add_terminal("s1:1", &env.dir("ren"));
    env.ok(&["go", "ren"]);
    env.close_window(&gone);
    env.dispatched();

    env.ok(&["window", "send", "mail", "--window", &gone]);
    env.ok(&["window", "tab", "2", "--window", &gone]);
    assert!(env.dispatched().iter().all(|d| !d.contains("window.move")));
    assert_eq!(env.active(), "s1:1");
    env.fails(&["window", "send", "mail", "--window", "not-an-address"]);
}

#[test]
fn moving_a_named_window_to_a_tab() {
    let env = Env::new();
    let named = env.add_terminal("s1:1", &env.dir("ren"));
    let focused = env.add_terminal("s1:1", &env.dir("ren"));
    env.ok(&["go", "ren"]);

    env.ok(&["window", "tab", "2", "--window", &named, "--silent"]);
    assert_eq!(env.window_place(&named), "s1:2");
    assert_eq!(env.window_place(&focused), "s1:1");
    assert_eq!(env.active(), "s1:1");
}

#[test]
fn send_next_and_prev_and_home() {
    let env = Env::new();
    env.add_terminal("s1:1", &env.dir("ren"));
    env.add_terminal("s2:2", &env.dir("mail"));
    env.add_window("1");
    env.set_active("1");

    env.ok(&["window", "send", "next"]);
    assert_eq!(env.active(), "s1:1");
    env.ok(&["window", "send", "prev"]);
    assert_eq!(
        env.dispatched().last().unwrap(),
        "o.workspaces.move_window(1)"
    );
    assert_eq!(env.active(), "1");
    env.ok(&["window", "send", "prev", "--silent"]);
    assert_eq!(env.active(), "1");
    let mut windows = env.windows();
    windows.sort();
    assert_eq!(windows, ["s1:1", "s2:2", "s2:2"]);
}

#[test]
fn sending_a_spaces_last_window_away_leaves_it_empty() {
    let env = Env::new();
    env.add_terminal("s1:1", &env.dir("ren"));
    env.add_terminal("s2:1", &env.dir("mail"));
    env.add_window("s2:2");
    env.ok(&["go", "ren"]);
    env.ok(&["go", "mail"]);
    env.ok(&["tab", "go", "2"]);

    // Silently: the emptied tab stays until you leave it.
    env.ok(&["window", "send", "ren", "--silent"]);
    assert_eq!(env.active(), "s2:2");
    env.ok(&["tab", "go", "1"]);

    // Following: mail stays, empty, but where you left it is gone.
    env.ok(&["window", "send", "ren"]);
    assert_eq!(env.active(), "s1:1");
    let rows = env.ls_json();
    let labels: Vec<&str> = rows.iter().map(|r| r["label"].as_str().unwrap()).collect();
    assert_eq!(labels, ["home", "ren", "mail"]);
    assert_eq!(rows[2]["windows"], json!([]));
    let visits = fs::read_to_string(env.state().join("last")).unwrap();
    assert!(!visits.contains("s2\t"), "{visits}");
}

#[test]
fn ws_new_next_and_prev_move_between_a_spaces_tabs() {
    let env = Env::new();
    env.add_window("s1:1");
    env.add_window("s1:3");
    env.add_window("s2:2");
    env.set_active("s1:1");

    env.ok(&["tab", "next"]);
    assert_eq!(env.active(), "s1:3");
    env.ok(&["tab", "next"]);
    assert_eq!(env.active(), "s1:1", "wraps, skipping other spaces");
    env.ok(&["tab", "prev"]);
    assert_eq!(env.active(), "s1:3");
    env.ok(&["tab", "new"]);
    assert_eq!(env.active(), "s1:4", "after the last tab");
    env.ok(&["tab", "go", "1"]);
    env.ok(&["tab", "new"]);
    assert_eq!(env.active(), "s1:5", "the new tab kept its terminal");
}

#[test]
fn ws_new_opens_a_tab_with_a_terminal_in_the_spaces_folder() {
    let env = Env::new();
    let ren = env.dir("Projects/ren");
    fs::create_dir_all(ren.join(".git")).unwrap();
    let src = env.dir("Projects/ren/src");
    env.add_terminal("s1:1", &src);
    env.set_active("s1:1");
    env.ok(&["ls"]);
    env.dispatched();

    env.ok(&["tab", "new"]);
    assert_eq!(env.active(), "s1:2");
    assert_eq!(env.windows().last().unwrap(), "s1:2");
    // The space's checkout, not the subfolder its terminal is in.
    assert_eq!(env.launched(1), [ren.display().to_string()]);
    // As with a new space: the terminal opens there first, then you go.
    let dispatched = env.dispatched();
    assert!(
        dispatched[0].ends_with(r#"{ workspace = "name:s1:2 silent", no_anim = true })"#),
        "{dispatched:?}"
    );
    assert_eq!(
        dispatched[1],
        r#"hl.dsp.focus({ workspace = "name:s1:2" })"#
    );
    let window = env.newest_window();
    assert_eq!(
        dispatched[2],
        format!(
            r#"hl.dsp.window.set_prop({{ prop = "no_anim", value = "false", window = "address:{window}" }})"#
        )
    );
}

#[test]
fn ws_new_in_home_uses_omarchys_next_free_workspace() {
    let env = Env::new();
    env.add_window("1");
    env.add_window("2");
    env.ok(&["tab", "new"]);
    assert_eq!(env.dispatched(), ["o.workspaces.focus(3)"]);

    // A single tab has no next.
    let env = Env::new();
    env.ok(&["tab", "next"]);
    assert!(env.dispatched().is_empty());
}

#[test]
fn new_opens_a_space_with_a_terminal_in_the_focused_terminals_folder() {
    let env = Env::new();
    let ren = env.dir("Projects/ren");
    fs::create_dir_all(ren.join(".git")).unwrap();
    let src = env.dir("Projects/ren/src");
    env.add_terminal("1", &src);

    let out = env.ok(&["new"]);
    assert_eq!(out, "Opened a space in ~/Projects/ren/src\n");
    assert_eq!(env.active(), "s1:1");
    assert_eq!(env.launched(1), [src.display().to_string()]);
    // The terminal opened there first, without its pop-in, which would still
    // be fading it in from nothing as you arrived; only then did you go
    // there, so the space never shows empty. Then it animates as usual.
    let dispatched = env.dispatched();
    assert!(
        dispatched[0].starts_with("hl.dsp.exec_cmd("),
        "{dispatched:?}"
    );
    assert!(
        dispatched[0].ends_with(r#"{ workspace = "name:s1:1 silent", no_anim = true })"#),
        "{dispatched:?}"
    );
    let window = env.newest_window();
    assert_eq!(
        dispatched[2],
        format!(
            r#"hl.dsp.window.set_prop({{ prop = "no_anim", value = "false", window = "address:{window}" }})"#
        )
    );
    assert_eq!(
        dispatched[1],
        r#"hl.dsp.focus({ workspace = "name:s1:1" })"#
    );
    assert_eq!(env.windows().last().unwrap(), "s1:1");

    // Until its terminal shows up, it goes by the folder it opened in, as
    // it will after: by that folder's checkout.
    let rows = env.ls_json();
    assert_eq!(rows[1]["id"], "s1");
    assert_eq!(rows[1]["label"], "ren");
    // Its terminal's shell starts.
    env.cd(&env.newest_window(), &src);
    let rows = env.ls_json();
    assert_eq!(rows[1]["label"], "ren");
    assert_eq!(rows[1]["named"], false);
    assert_eq!(rows[1]["folder"], ren.display().to_string());
    assert_eq!(rows[1]["active"], true);
}

#[test]
fn spaces_opened_at_once_each_get_their_own() {
    let env = Env::new();
    env.hypr.lock().unwrap().terminal_start = Duration::from_millis(400);
    // Pressed again before the first one's terminal is up.
    let mut presses: Vec<_> = (0..3)
        .map(|_| env.command(&["new"]).spawn().unwrap())
        .collect();
    for press in &mut presses {
        assert!(press.wait().unwrap().success());
    }

    let mut windows = env.windows();
    windows.sort();
    assert_eq!(windows, ["s1:1", "s2:1", "s3:1"]);
    assert_eq!(env.ls_json().len(), 4, "and home");
}

#[test]
fn tabs_opened_at_once_each_get_their_own() {
    let env = Env::new();
    env.add_terminal("s1:1", &env.dir("ren"));
    env.set_active("s1:1");
    env.hypr.lock().unwrap().terminal_start = Duration::from_millis(400);
    let mut presses: Vec<_> = (0..3)
        .map(|_| env.command(&["tab", "new"]).spawn().unwrap())
        .collect();
    for press in &mut presses {
        assert!(press.wait().unwrap().success());
    }

    let mut windows = env.windows();
    windows.sort();
    assert_eq!(windows, ["s1:1", "s1:2", "s1:3", "s1:4"]);
}

#[test]
fn changes_made_at_once_are_all_kept() {
    let env = Env::new();
    let ids: Vec<String> = (1..=6).map(|n| format!("s{n}")).collect();
    for id in &ids {
        env.add_window(&format!("{id}:1"));
    }
    env.ok(&["ls"]);
    let _watch = Watch::start(&env);
    for round in 0..10 {
        let icon = round.to_string();
        let names: Vec<String> = ids.iter().map(|id| format!("{id} {round}")).collect();
        let mut renames: Vec<_> = ids
            .iter()
            .zip(&names)
            .flat_map(|(id, name)| {
                [["rename", id, name], ["icon", id, &icon]]
                    .map(|args| env.command(&args).spawn().unwrap())
            })
            .collect();
        for rename in &mut renames {
            assert!(rename.wait().unwrap().success());
        }
        let rows = env.ls_json();
        for (row, name) in rows[1..].iter().zip(&names) {
            assert_eq!(row["label"], name.as_str());
            assert_eq!(row["icon"], icon.as_str());
        }
        assert_eq!(rows.len(), names.len() + 1, "and home");
    }
}

#[test]
fn the_first_space_opens_at_home() {
    let env = Env::new();
    env.ok(&["new"]);
    assert_eq!(env.launched(1), [env.dir("").display().to_string()]);
    assert_eq!(env.ls_json()[1]["label"], "~");
}

#[test]
fn restore_opens_the_last_sessions_spaces_once() {
    let env = Env::new();
    let (notes, mail) = (env.dir("notes"), env.dir("mail"));
    let gone = mail.join("gone");
    let state = env.home().join(".local/state/omarchy-spaces");
    fs::create_dir_all(&state).unwrap();
    let saved = json!({ "instance": "before", "spaces": [
        { "name": "Work", "icon": "x", "tabs": { "2": "logs" }, "windows": [
            { "tab": 1, "terminal": { "folder": notes } },
            { "tab": 2, "terminal": { "folder": mail } } ] },
        { "windows": [{ "tab": 3, "terminal": { "folder": gone } }] },
    ] });
    fs::write(state.join("session.json"), saved.to_string()).unwrap();

    // A space already open keeps its id.
    env.add_window("s1:1");
    env.ok(&["restore"]);
    assert_eq!(env.active(), "1");
    assert_eq!(
        env.hypr.lock().unwrap().windows,
        ["s1:1", "s2:1", "s2:2", "s3:3"]
    );
    // Once it's done, it no longer says it's restoring.
    assert!(
        !env.root
            .path()
            .join("run/omarchy-spaces/restoring")
            .exists()
    );
    let mail = mail.display().to_string();
    assert_eq!(
        env.launched(3),
        [notes.display().to_string(), mail.clone(), mail]
    );
    let rows = env.ls_json();
    let work = rows.iter().find(|r| r["id"] == "s2").unwrap();
    assert_eq!(work["label"], "Work");
    assert_eq!(work["icon"], "x");
    let tab = &work["tabs"][1];
    assert_eq!(
        (&tab["id"], &tab["label"]),
        (&json!("s2:2"), &json!("logs"))
    );

    env.ok(&["restore"]);
    assert_eq!(env.hypr.lock().unwrap().windows.len(), 4);
}

#[test]
fn restored_spaces_keep_their_ids_and_new_ones_get_their_own() {
    let env = Env::new();
    let (notes, mail) = (env.dir("notes"), env.dir("mail"));
    fs::create_dir_all(env.state()).unwrap();
    // As a restart leaves them: the sidebar's order isn't the ids', and `s4`
    // was empty, with nothing to restore.
    let entries = json!({ "version": 1, "next": 5, "spaces": {
        "s1": { "name": "Taxes", "icon": "T", "order": 20 },
        "s3": { "order": 10 },
        "s4": { "name": "Over", "order": 30 } } });
    fs::write(env.state().join("spaces.json"), entries.to_string()).unwrap();
    fs::write(env.state().join("last"), "s1\t2\t100\ns4\t7\t200\n").unwrap();
    let saved = json!({ "version": 1, "instance": "before", "spaces": [
        { "id": "s3", "windows": [{ "tab": 1, "terminal": { "folder": notes } }] },
        { "id": "s1", "name": "Taxes", "icon": "T", "windows": [
            { "tab": 1, "terminal": { "folder": mail } } ] },
    ] });
    fs::write(env.state().join("session.json"), saved.to_string()).unwrap();

    env.ok(&["restore"]);
    let spaces = |env: &Env| -> Vec<(Value, Value)> {
        let rows = env.ls_json();
        let rows = rows[1..].iter();
        rows.map(|r| (r["id"].clone(), r["named"].clone()))
            .collect()
    };
    // In the order they had, the empty one too.
    assert_eq!(
        spaces(&env),
        [
            (json!("s3"), json!(false)),
            (json!("s1"), json!(true)),
            (json!("s4"), json!(true))
        ]
    );

    // Not `s2`, which some space once was, nor `s4`.
    env.ok(&["new", notes.to_str().unwrap()]);
    let rows = spaces(&env);
    assert_eq!(rows[3], (json!("s5"), json!(false)));
    env.close_window(&env.newest_window());
    env.ok(&["close", "s5"]);
    env.ok(&["new", notes.to_str().unwrap()]);
    assert_eq!(spaces(&env)[3].0, "s6");
}

#[test]
fn restore_gives_a_space_another_id_when_its_own_is_in_use() {
    let env = Env::new();
    let notes = env.dir("notes");
    fs::create_dir_all(env.state()).unwrap();
    env.add_window("s1:1");
    env.ok(&["rename", "s1", "Here"]);
    let saved = json!({ "version": 1, "instance": "before", "spaces": [
        { "id": "s1", "name": "Before", "windows": [{ "tab": 1, "terminal": { "folder": notes } }] },
    ] });
    fs::write(env.state().join("session.json"), saved.to_string()).unwrap();
    env.ok(&["restore"]);
    let rows = env.ls_json();
    let names: Vec<_> = rows[1..].iter().map(|r| (&r["id"], &r["label"])).collect();
    assert_eq!(
        names,
        [
            (&json!("s1"), &json!("Here")),
            (&json!("s2"), &json!("Before"))
        ]
    );
}

#[test]
fn restore_brings_back_home_and_where_you_were() {
    let env = Env::new();
    let (notes, mail) = (env.dir("notes"), env.dir("mail"));
    fs::create_dir_all(env.state()).unwrap();
    let saved = json!({ "instance": "before", "spaces": [
        { "home": true, "tabs": { "3": "notes" }, "windows": [
            { "tab": 1, "terminal": { "folder": mail } },
            { "tab": 3, "terminal": { "folder": notes } } ] },
        { "active": true, "last": 2, "windows": [
            { "tab": 1, "terminal": { "folder": notes } },
            { "tab": 2, "terminal": { "folder": mail } } ] },
    ] });
    fs::write(env.state().join("session.json"), saved.to_string()).unwrap();

    env.ok(&["restore"]);
    let mut windows = env.hypr.lock().unwrap().windows.clone();
    windows.sort();
    assert_eq!(windows, ["1", "3", "s1:1", "s1:2"]);
    assert_eq!(env.tab_names(0), json!({ "home:3": "notes" }));
    assert_eq!(env.active(), "s1:2");
    // `home`'s tabs stay where Omarchy has them.
    let scripts = env.hypr.lock().unwrap().evaluated.clone();
    assert!(
        scripts
            .iter()
            .all(|s| !s.contains("hl.dsp.workspace.move("))
    );
}

#[test]
fn restore_leaves_you_where_you_have_started_on_something() {
    let env = Env::new();
    let notes = env.dir("notes");
    fs::create_dir_all(env.state()).unwrap();
    let saved = json!({ "instance": "before", "spaces": [
        { "active": true, "last": 1, "windows": [{ "tab": 1, "terminal": { "folder": notes } }] },
    ] });
    fs::write(env.state().join("session.json"), saved.to_string()).unwrap();
    env.add_window("1");
    env.ok(&["restore"]);
    assert_eq!(env.hypr.lock().unwrap().windows, ["1", "s1:1"]);
    assert_eq!(env.active(), "1");
}

#[test]
fn restore_arranges_windows_as_they_were() {
    let env = Env::new();
    let notes = env.dir("notes");
    env.hypr.lock().unwrap().layouts = true;
    fs::create_dir_all(env.state()).unwrap();
    let saved = json!({ "instance": "before", "spaces": [{
        "layouts": { "1": {
            "tiles": { "split": "down", "share": 0.7, "first": [1], "second": [0] },
            "focused": 0,
        } },
        "windows": [
            { "tab": 1, "terminal": { "folder": notes } },
            { "tab": 1, "terminal": { "folder": notes } },
            { "tab": 2, "terminal": { "folder": notes }, "fullscreen": 1 },
        ],
    }] });
    fs::write(env.state().join("session.json"), saved.to_string()).unwrap();
    env.ok(&["restore"]);
    let windows = env.hypr.lock().unwrap().addresses.clone();
    let [a, b, c] = windows[..] else {
        panic!("{windows:?}")
    };
    let scripts = env.hypr.lock().unwrap().evaluated.clone();
    assert_eq!(scripts.len(), 2, "one a tab");
    let split = format!(r#"split("address:0x{b:x}", "address:0x{a:x}", "d", 1.4000)"#);
    assert!(
        scripts
            .iter()
            .any(|s| s.contains(&split) && s.contains(&format!(r#"focus("address:0x{a:x}")"#))),
        "{scripts:#?}"
    );
    let full = format!(r#"mode = "maximized", action = "set", window = "address:0x{c:x}""#);
    assert!(scripts.iter().any(|s| s.contains(&full)), "{scripts:#?}");
}

#[test]
fn restore_shows_a_slow_terminals_tab_with_its_placeholder() {
    let env = Env::new();
    let notes = env.dir("notes");
    env.hypr.lock().unwrap().terminal_start = Duration::from_millis(400);
    fs::create_dir_all(env.state()).unwrap();
    let saved = json!({ "instance": "before", "spaces": [{ "windows": [
        { "tab": 1, "terminal": { "folder": notes } },
    ] }] });
    fs::write(env.state().join("session.json"), saved.to_string()).unwrap();
    env.ok(&["restore"]);
    let hypr = env.hypr.lock().unwrap();
    assert!(hypr.classes_on.is_empty(), "placeholder rule is gone");
    assert_eq!(hypr.windows, ["s1:1"], "terminal replaced its placeholder");
    let (&placeholder, _) = hypr.titles.iter().next().unwrap();
    let terminal = hypr.addresses[0];
    assert_ne!(terminal, placeholder);
    let shown =
        format!(r#"workspace = "name:s1:1", follow = false, window = "address:0x{placeholder:x}""#);
    assert!(hypr.evaluated[0].contains(&shown), "{}", hypr.evaluated[0]);
    let away = format!(
        r#"workspace = "special:omarchy-spaces", follow = false, window = "address:0x{placeholder:x}""#
    );
    let swapped =
        format!(r#"workspace = "name:s1:1", follow = false, window = "address:0x{terminal:x}""#);
    assert!(
        hypr.evaluated[1].contains(&away) && hypr.evaluated[1].contains(&swapped),
        "{}",
        hypr.evaluated[1]
    );
}

#[test]
fn restore_picks_up_conversations_where_they_were() {
    let id = "be6fb713-2beb-4233-86c2-266ee407ec56";
    let env = Env::new();
    let notes = env.dir("notes");
    fs::create_dir_all(env.state()).unwrap();
    let talk = |id: &str, folder: &Path| json!({ "agent": "claude", "id": id, "folder": folder });
    let saved = json!({ "instance": "before", "spaces": [{ "windows": [
        { "tab": 1, "terminal": { "folder": notes, "conversation": talk(id, &notes) } },
        { "tab": 2, "terminal": { "folder": notes, "conversation": talk("x; rm -rf ~", &notes) } },
        { "tab": 3, "terminal": { "folder": notes.join("gone"),
          "conversation": talk(id, &notes.join("gone")) } },
    ] }] });
    fs::write(env.state().join("session.json"), saved.to_string()).unwrap();
    env.ok(&["restore"]);
    let noted = |file: &str| fs::read_to_string(env.home().join(file)).unwrap();
    let space = env!("CARGO_BIN_EXE_space");
    assert_eq!(noted("resumed"), format!("claude {id}\n\n\n"));
    assert_eq!(
        noted("ran"),
        format!("{space} shell\n{space} shell\n{space} shell\n")
    );
}

#[test]
fn restore_opens_the_programs_the_config_names_again() {
    let id = "be6fb713-2beb-4233-86c2-266ee407ec56";
    for config in ["", "[restore]\nprograms = [\"lazygit\"]\n"] {
        let env = Env::new();
        let notes = env.dir("notes");
        env.write_config(config);
        fs::create_dir_all(env.state()).unwrap();
        let talk = json!({ "agent": "claude", "id": id, "folder": notes });
        let saved = json!({ "instance": "before", "spaces": [{ "windows": [
            { "tab": 1, "terminal": { "folder": notes, "program": "nvim" } },
            { "tab": 2, "terminal": { "folder": notes, "program": "lazygit" } },
            { "tab": 3, "terminal": { "folder": notes, "program": "rm" } },
            { "tab": 4, "terminal": { "folder": notes, "program": "nvim",
              "conversation": talk } },
        ] }] });
        fs::write(env.state().join("session.json"), saved.to_string()).unwrap();
        env.ok(&["restore"]);
        let noted = |file: &str| fs::read_to_string(env.home().join(file)).unwrap();
        let nvim = if config.is_empty() { r#"["nvim"]"# } else { "" };
        assert_eq!(noted("runs"), format!("{nvim}\n[\"lazygit\"]\n\n\n"));
        assert_eq!(noted("resumed"), format!("\n\n\nclaude {id}\n"));
    }
}

#[test]
fn restore_opens_the_browsers_windows_among_the_terminals() {
    let env = Env::new();
    let notes = env.dir("notes");
    env.hypr.lock().unwrap().layouts = true;
    let entry = env.home().join(".local/share/applications/sh.desktop");
    fs::write(entry, "[Desktop Entry]\nExec=sh\n").unwrap();
    fs::create_dir_all(env.state()).unwrap();
    let saved = json!({ "instance": "before", "spaces": [
        {
            "layouts": { "1": { "tiles":
                { "split": "right", "share": 0.4, "first": [1], "second": [0] } } },
            "windows": [
                { "tab": 1, "terminal": { "folder": notes } },
                { "tab": 1, "browser": { "name": "chromium", "profile": "Default",
                    "urls": ["https://a/", "https://b/"], "tab": 1 } },
            ],
        },
        { "name": "Reading", "windows": [{ "tab": 2, "browser":
            { "name": "chromium", "profile": "Default", "urls": ["https://c/"] } }] },
        { "windows": [
            { "tab": 1, "browser": { "name": "google-chrome", "class": "google-chrome",
                "profile": "Profile 1", "urls": ["https://d/"] } },
            // An app that's installed, but no browser.
            { "tab": 2, "browser": { "name": "sh", "profile": "Default",
                "urls": ["https://e/"] } },
        ] },
    ] });
    fs::write(env.state().join("session.json"), saved.to_string()).unwrap();
    env.ok(&["restore"]);
    let hypr = env.hypr.lock().unwrap();
    assert!(hypr.classes_on.is_empty(), "all rules are gone");
    // What they held is only noted as restored if it actually opened.
    let kept = fs::read_to_string(env.state().join("session-restored.json")).unwrap();
    assert!(kept.contains("https://a/"), "{kept}");
    assert!(!kept.contains("https://e/"), "{kept}");
    let mut windows = hypr.windows.clone();
    windows.sort();
    assert_eq!(windows, ["s1:1", "s1:1", "s2:2", "s3:1"]);
    // One placeholder per launched window (none for the skipped `sh` entry).
    assert_eq!(hypr.placeholders.len(), 4, "{:?}", hypr.placeholders);
    let terminal = hypr
        .addresses
        .iter()
        .zip(&hypr.windows)
        .find_map(|(&a, w)| (w == "s1:1" && !hypr.classes.contains_key(&a)).then_some(a))
        .unwrap();
    let browser = hypr
        .addresses
        .iter()
        .zip(&hypr.windows)
        .find_map(|(&a, w)| {
            (w == "s1:1" && hypr.classes.get(&a).map(String::as_str) == Some("chromium"))
                .then_some(a)
        })
        .unwrap();
    let (&placeholder, _) = hypr
        .titles
        .iter()
        .find(|(_, title)| title.ends_with("-s1-1"))
        .unwrap();
    let ph_split =
        format!(r#"split("address:0x{placeholder:x}", "address:0x{terminal:x}", "r", 0.8000)"#);
    assert!(
        hypr.evaluated.iter().any(|s| s.contains(&ph_split)),
        "s1:1 should reveal with browser placeholder first: {:#?}",
        hypr.evaluated
    );
    let split = format!(r#"split("address:0x{browser:x}", "address:0x{terminal:x}", "r", 0.8000)"#);
    let away = format!(
        r#"go(hl.dsp.window.move({{ workspace = "special:omarchy-spaces", follow = false, window = "address:0x{placeholder:x}" }}))"#
    );
    assert!(
        hypr.evaluated
            .iter()
            .any(|s| s.contains(&split) && s.contains(&away)),
        "browser should swap placeholder out in one arrange script: {:#?}",
        hypr.evaluated
    );
    let opened = "'--new-window' 'https://b/' 'https://a/'";
    assert!(hypr.dispatched.iter().any(|d| d.contains(opened)));
    let opened = "'chrome-stub' '--profile-directory=Profile 1' '--new-window' 'https://d/'";
    assert!(hypr.dispatched.iter().any(|d| d.contains(opened)));
}

#[test]
fn restore_gets_by_without_a_config_it_can_read() {
    let env = Env::new();
    let notes = env.dir("notes");
    env.write_config("[restore]\nenabled = 'perhaps'\n");
    fs::create_dir_all(env.state()).unwrap();
    let saved = json!({ "instance": "before", "spaces": [
        { "windows": [{ "tab": 1, "terminal": { "folder": notes } }] },
    ] });
    fs::write(env.state().join("session.json"), saved.to_string()).unwrap();
    env.ok(&["restore"]);
    assert_eq!(env.launched(1), [notes.display().to_string()]);
}

#[test]
fn restore_skips_at_login_when_disabled_but_manual_still_works() {
    let env = Env::new();
    let notes = env.dir("notes");
    env.write_config("[restore]\nenabled = false\n");
    fs::create_dir_all(env.state()).unwrap();
    let saved = json!({ "instance": "before", "spaces": [
        { "name": "Work", "windows": [{ "tab": 1, "terminal": { "folder": notes } }] },
    ] });
    fs::write(env.state().join("session.json"), saved.to_string()).unwrap();

    // Startup restore (`--auto`) leaves the session alone.
    env.ok(&["restore", "--auto"]);
    assert!(env.windows().is_empty());

    // Running `space restore` by hand still restores it.
    env.ok(&["restore"]);
    assert_eq!(env.ls_json()[1]["label"], "Work");
}

#[test]
fn restore_opens_an_earlier_session_from_its_file() {
    let env = Env::new();
    let notes = env.dir("notes");
    let file = env.home().join("earlier.json");
    let saved = json!({ "instance": "test", "spaces": [
        { "name": "Work", "windows": [{ "tab": 1, "terminal": { "folder": notes } }] },
    ] });
    fs::write(&file, saved.to_string()).unwrap();
    env.ok(&["restore", file.to_str().unwrap()]);
    assert_eq!(env.ls_json()[1]["label"], "Work");
    assert!(
        env.fails(&["restore", "missing.json"])
            .contains("missing.json")
    );
}

#[test]
fn new_from_a_window_that_isnt_a_terminal_uses_the_spaces_folder() {
    let env = Env::new();
    let mail = env.dir("mail");
    env.ok(&["new", "mail"]);
    env.cd(&env.newest_window(), &mail);
    env.add_window("s1:1");
    env.ok(&["ls"]);

    env.ok(&["new"]);
    assert_eq!(env.active(), "s2:1");
    assert_eq!(
        env.launched(2),
        [mail.display().to_string(), mail.display().to_string()]
    );

    let err = env.fails(&["new", "nowhere"]);
    assert!(err.contains("no folder ~/nowhere"), "{err}");
}

#[test]
fn a_space_follows_its_first_terminal_from_folder_to_folder() {
    let env = Env::new();
    let (notes, japanese) = (env.dir("notes"), env.dir("japanese"));
    env.set_active("s1:1");
    let first = env.add_terminal("s1:1", &notes);
    assert_eq!(env.ls_json()[1]["label"], "notes");

    env.cd(&first, &japanese);
    assert_eq!(env.ls_json()[1]["label"], "japanese");

    // A second terminal, wherever it is, doesn't change it.
    let second = env.add_terminal("s1:2", &notes);
    assert_eq!(env.ls_json()[1]["label"], "japanese");

    // Once the first closes, the next one names it.
    env.close_window(&first);
    assert_eq!(env.ls_json()[1]["label"], "notes");
    env.close_window(&second);
    assert_eq!(env.ls_json()[1]["label"], "notes", "the last folder it saw");
}

#[test]
fn rename_gives_a_name_that_stays_until_cleared() {
    let env = Env::new();
    let notes = env.dir("notes");
    env.set_active("s1:1");
    let terminal = env.add_terminal("s1:1", &notes);

    assert_eq!(
        env.ok(&["rename", "Japanese"]),
        "Named the space 'Japanese'\n"
    );
    env.cd(&terminal, &env.dir("elsewhere"));
    let rows = env.ls_json();
    assert_eq!(rows[1]["label"], "Japanese");
    assert_eq!(rows[1]["named"], true);

    // By what it's called, from elsewhere; then back to its folder's name.
    env.set_active("1");
    env.ok(&["rename", "japanese", "  "]);
    assert_eq!(env.ls_json()[1]["label"], "elsewhere");

    let err = env.fails(&["rename", "home", "x"]);
    assert!(err.contains("can't be renamed"), "{err}");
    let err = env.fails(&["rename", "x"]);
    assert!(
        err.contains("can't be renamed"),
        "in home, nothing to rename: {err}"
    );
    let err = env.fails(&["rename", "s1", "a\nb"]);
    assert!(err.contains("one line"), "{err}");
}

#[test]
fn icon_shows_on_the_badge_until_cleared() {
    let env = Env::new();
    let notes = env.dir("notes");
    env.set_active("s1:1");
    env.add_terminal("s1:1", &notes);
    assert_eq!(env.ls_json()[1]["icon"], Value::Null);

    assert_eq!(env.ok(&["icon", "🚀"]), "Gave the space the icon 🚀\n");
    let rows = env.ls_json();
    assert_eq!(rows[1]["icon"], "🚀");
    assert_eq!(rows[1]["label"], "notes", "the name stays its folder's");

    // By what it's called, from elsewhere; then back to its letters.
    env.set_active("1");
    env.ok(&["icon", "notes", "\u{f0415}"]);
    assert_eq!(env.ls_json()[1]["icon"], "\u{f0415}");
    assert_eq!(
        env.ok(&["icon", "s1", ""]),
        "The space shows its letters again\n"
    );
    assert_eq!(env.ls_json()[1]["icon"], Value::Null);

    let err = env.fails(&["icon", "home", "🏠"]);
    assert!(err.contains("can't have an icon"), "{err}");
    let err = env.fails(&["icon", "s1", "a b"]);
    assert!(err.contains("without spaces"), "{err}");

    let logo = env.dir("notes").join("logo.png");
    std::fs::write(&logo, b"\x89PNG").unwrap();
    let canonical = std::fs::canonicalize(&logo).unwrap();
    env.ok(&["icon", "notes", &logo.to_string_lossy()]);
    assert_eq!(
        env.ls_json()[1]["icon"],
        canonical.to_string_lossy().as_ref()
    );
}

#[test]
fn tab_rename_names_a_tab_until_cleared_or_closed() {
    let env = Env::new();
    env.add_terminal("s1:1", &env.dir("ren"));
    let second = env.add_window("s1:2");
    env.set_active("s1:1");
    let tabs = |env: &Env| env.tab_names(1);

    assert_eq!(
        env.ok(&["tab", "rename", "s1:2", "server"]),
        "Named tab 2 'server'\n"
    );
    assert_eq!(tabs(&env), json!({ "s1:2": "server" }));
    env.ok(&["tab", "rename", "s1:1", "editor"]);
    assert_eq!(tabs(&env), json!({ "s1:1": "editor", "s1:2": "server" }));
    assert_eq!(
        env.ok(&["tab", "rename", "s1:1", ""]),
        "Tab 1 is called after its window again\n"
    );
    assert_eq!(tabs(&env), json!({ "s1:2": "server" }));

    // The name goes with its tab, so a new tab there starts without it.
    env.close_window(&second);
    assert_eq!(tabs(&env), serde_json::json!({}));

    let err = env.fails(&["tab", "rename", "s1:4", "x"]);
    assert!(err.contains("there's no tab s1:4"), "{err}");
}

#[test]
fn tab_rename_names_home_tabs_by_workspace() {
    let env = Env::new();
    let mail = env.add_window("3");
    let other = env.add_window("13");
    env.set_active("3");
    let tabs = |env: &Env| env.tab_names(0);

    // The number is the workspace's, as the second monitor's tab 3 is 13.
    assert_eq!(
        env.ok(&["tab", "rename", "home:3", "mail"]),
        "Named tab 3 'mail'\n"
    );
    assert_eq!(tabs(&env), json!({ "home:3": "mail" }));

    // From a space too.
    env.add_window("s1:1");
    env.set_active("s1:1");
    assert_eq!(
        env.ok(&["tab", "rename", "home:13", "x"]),
        "Named tab 3 'x'\n"
    );
    env.close_window(&other);
    env.ok(&["tab", "rename", "home:3", "inbox"]);
    assert_eq!(tabs(&env), json!({ "home:3": "inbox" }));

    assert_eq!(
        env.ok(&["tab", "rename", "home:3", ""]),
        "Tab 3 shows just its number again\n"
    );
    assert_eq!(tabs(&env), serde_json::json!({}));
    let err = env.fails(&["tab", "rename", "home:5", "x"]);
    assert!(err.contains("there's no tab home:5"), "{err}");

    // The name goes with its workspace, once Hyprland drops it.
    env.ok(&["tab", "rename", "home:3", "mail"]);
    env.close_window(&mail);
    assert_eq!(tabs(&env), serde_json::json!({}));
}

#[test]
fn go_finds_spaces_by_id_or_by_what_they_are_called() {
    let env = Env::new();
    env.add_terminal("s1:1", &env.dir("ren"));
    env.add_terminal("s2:3", &env.dir("mail"));

    env.ok(&["go", "mail"]);
    assert_eq!(env.active(), "s2:3");
    env.ok(&["go", "s1"]);
    assert_eq!(env.active(), "s1:1");
    env.ok(&["go", "Mail"]);
    assert_eq!(env.active(), "s2:3", "ignoring case");
    env.ok(&["go", "home"]);
    assert_eq!(env.active(), "1");

    let err = env.fails(&["go", "rne"]);
    assert!(
        err.contains("no space called 'rne'. Did you mean ren?"),
        "{err}"
    );

    // Two spaces in the same folder are told apart by id.
    env.add_terminal("s3:1", &env.dir("ren"));
    let err = env.fails(&["go", "ren"]);
    assert!(
        err.contains("2 spaces are called 'ren'; pick one by id: s1, s3"),
        "{err}"
    );
}

#[test]
fn go_nth_picks_spaces_in_sidebar_order() {
    let env = Env::new();
    env.add_terminal("s1:1", &env.dir("ren"));
    env.add_terminal("s2:3", &env.dir("mail"));
    env.set_active("1");

    env.ok(&["go", "--nth", "2"]);
    assert_eq!(env.active(), "s2:3");
    env.ok(&["go", "--nth", "1"]);
    assert_eq!(env.active(), "s1:1");
    env.ok(&["go", "--nth", "0"]);
    assert_eq!(env.active(), "1");

    // Past the last space, nothing happens.
    env.ok(&["go", "--nth", "9"]);
    assert_eq!(env.active(), "1");

    // `--no-warp` applies to `--nth` as well.
    let _ = env.dispatched();
    let _ = env.evaluated();
    env.ok(&["go", "--nth", "1", "--no-warp"]);
    assert_eq!(env.active(), "s1:1");
    assert!(env.dispatched().is_empty());
    assert_eq!(env.evaluated().len(), 1);

    // `--nth` and a space name rule each other out, and one of them is required.
    env.fails(&["go", "s1", "--nth", "1"]);
    env.fails(&["go"]);
}

#[test]
fn next_and_prev_move_down_and_up_the_spaces_wrapping_around() {
    let env = Env::new();
    env.add_terminal("s1:1", &env.dir("ren"));
    env.add_terminal("s2:3", &env.dir("mail"));
    env.set_active("1");

    env.ok(&["next"]);
    assert_eq!(env.active(), "s1:1");
    env.ok(&["next"]);
    assert_eq!(env.active(), "s2:3", "its only tab");
    env.ok(&["next"]);
    assert_eq!(env.active(), "1", "wraps to home");
    env.ok(&["prev"]);
    assert_eq!(env.active(), "s2:3", "wraps to the last");
    env.ok(&["prev"]);
    assert_eq!(env.active(), "s1:1");
}

#[test]
fn next_with_only_home_stays_put() {
    let env = Env::new();
    env.set_active("2");
    env.ok(&["next"]);
    env.ok(&["prev"]);
    assert_eq!(env.active(), "2");
}

#[test]
fn spaces_stay_until_closed_and_keep_the_order_they_were_made_in() {
    let env = Env::new();
    env.ok(&["new"]);
    let first = env.newest_window();
    env.cd(&first, &env.dir("zebra"));
    env.ok(&["new"]);
    env.cd(&env.newest_window(), &env.dir("apple"));
    let labels = |env: &Env| -> Vec<String> {
        env.ls_json()
            .iter()
            .map(|r| r["label"].as_str().unwrap().to_string())
            .collect()
    };
    assert_eq!(labels(&env), ["home", "zebra", "apple"]);

    // Its last window closing leaves it, empty, as it was.
    env.close_window(&first);
    assert_eq!(labels(&env), ["home", "zebra", "apple"]);
    assert_eq!(env.ls_json()[1]["windows"], json!([]));

    env.ok(&["close", "zebra"]);
    assert_eq!(labels(&env), ["home", "apple"]);
    let store = fs::read_to_string(env.state().join("spaces.json")).unwrap();
    assert!(!store.contains("\"s1\""), "{store}");

    // Its id isn't another's.
    env.ok(&["new"]);
    assert_eq!(env.active(), "s3:1");
}

#[test]
fn close_closes_the_spaces_windows_and_leaves_it() {
    let env = Env::new();
    env.add_window("1");
    env.add_terminal("s1:1", &env.dir("tax"));
    env.add_terminal("s2:1", &env.dir("ren"));
    env.add_window("s2:2");
    env.ok(&["go", "tax"]);
    env.ok(&["go", "ren"]);
    env.ok(&["tab", "go", "2"]);

    assert_eq!(env.ok(&["close"]), "Closed 'ren' and its 2 windows\n");
    assert_eq!(env.windows(), ["1", "s1:1"]);
    assert_eq!(env.active(), "s1:1", "back to the space before");

    assert_eq!(env.ok(&["close", "tax"]), "Closed 'tax' and its window\n");
    assert_eq!(env.windows(), ["1"]);
    assert_eq!(env.active(), "1", "then home");
    assert_eq!(env.ls_json().len(), 1, "both gone");

    let err = env.fails(&["close", "home"]);
    assert!(err.contains("one by one"), "{err}");
    let err = env.fails(&["close", "nope"]);
    assert!(err.contains("no space called 'nope'"), "{err}");
}

#[test]
fn a_space_being_closed_ends_once_its_windows_have() {
    let env = Env::new();
    env.add_window("s1:1");
    fs::create_dir_all(env.state()).unwrap();
    // As `space close` leaves them when it's closed along with its space,
    // before the windows have gone.
    let entries = json!({ "version": 1, "next": 3, "spaces": {
        "s1": { "order": 10, "closing": true },
        "s2": { "order": 20, "closing": true } } });
    fs::write(env.state().join("spaces.json"), entries.to_string()).unwrap();

    let ids: Vec<Value> = env.ls_json()[1..].iter().map(|r| r["id"].clone()).collect();
    assert_eq!(ids, [json!("s1")], "s1 still has a window");
}

#[test]
fn tab_send_renames_a_tab_into_another_space_and_goes_there() {
    let env = Env::new();
    env.add_terminal("s1:1", &env.dir("ren"));
    env.add_window("s1:2");
    env.add_window("s1:2");
    env.add_terminal("s2:1", &env.dir("mail"));
    env.set_active("s1:2");
    env.ok(&["tab", "rename", "s1:2", "server"]);
    env.dispatched();

    assert_eq!(env.ok(&["tab", "send", "mail"]), "Moved tab 2 to 'mail'\n");
    assert_eq!(
        env.dispatched()[0],
        r#"hl.dsp.workspace.rename({ workspace = "name:s1:2", name = "s2:2" })"#
    );
    assert_eq!(env.active(), "s2:2", "after mail's tabs");
    assert_eq!(env.windows(), ["s1:1", "s2:2", "s2:2", "s2:1"]);
    let rows = env.ls_json();
    assert_eq!(rows.len(), 3);
    assert_eq!(env.tab_names(1), json!({}));
    assert_eq!(env.tab_names(2), json!({ "s2:2": "server" }));

    // Going back lands on a tab ren still has.
    env.ok(&["go", "ren"]);
    assert_eq!(env.active(), "s1:1");

    // Another tab than the one you're on, and ren's only one: ren stays,
    // empty.
    env.ok(&["go", "mail"]);
    env.ok(&["tab", "send", "s1:1", "s2"]);
    assert_eq!(env.active(), "s2:3");
    assert_eq!(env.ls_json().len(), 3);
    assert_eq!(env.ls_json()[1]["windows"], json!([]));
    let visits = fs::read_to_string(env.state().join("last")).unwrap();
    assert!(!visits.contains("s1\t"), "{visits}");

    // Already there, empty, or not a tab.
    env.dispatched();
    env.ok(&["tab", "send", "mail"]);
    assert!(env.dispatched().is_empty());
    env.set_active("s2:5");
    let err = env.fails(&["tab", "send", "home"]);
    assert!(err.contains("nothing is open on tab 5"), "{err}");
    let err = env.fails(&["tab", "send", "mail", "home"]);
    assert!(err.contains("isn't a tab"), "{err}");
}

#[test]
fn tab_send_moves_the_windows_of_homes_tabs() {
    let env = Env::new();
    env.add_window("1");
    env.add_window("3");
    env.add_window("3");
    env.add_terminal("s1:1", &env.dir("ren"));
    env.set_active("3");
    env.ok(&["tab", "rename", "home:3", "mail"]);

    env.ok(&["tab", "send", "next"]);
    assert_eq!(env.windows(), ["1", "s1:2", "s1:2", "s1:1"]);
    assert_eq!(env.active(), "s1:2");
    assert_eq!(
        env.tab_names(1),
        json!({ "s1:2": "mail" }),
        "it keeps its name"
    );

    env.ok(&["tab", "send", "home"]);
    assert_eq!(env.windows(), ["1", "2", "2", "s1:1"]);
    assert_eq!(env.active(), "2");
    assert_eq!(env.tab_names(0), json!({ "home:2": "mail" }));
    env.ok(&["go", "ren"]);
    assert_eq!(env.active(), "s1:1");
}

#[test]
fn tab_reorder_moves_a_tab_among_its_spaces() {
    let env = Env::new();
    env.add_terminal("s1:1", &env.dir("ren"));
    env.add_window("s1:2");
    env.add_window("s1:4");
    env.add_window("s2:1");
    env.set_active("s1:2");
    env.ok(&["tab", "rename", "s1:4", "server"]);
    let tabs = |env: &Env| env.tab_names(1);

    // Last to first: the others make room, on the numbers the space has.
    assert_eq!(
        env.ok(&["tab", "reorder", "s1:4", "1"]),
        "Moved tab 4 to 1\n"
    );
    assert_eq!(env.windows(), ["s1:2", "s1:4", "s1:1", "s2:1"]);
    assert_eq!(env.active(), "s1:4", "still on the same tab");
    assert_eq!(tabs(&env), json!({ "s1:1": "server" }));

    // And back, past the end being last.
    env.ok(&["tab", "reorder", "s1:1", "9"]);
    assert_eq!(env.windows(), ["s1:1", "s1:2", "s1:4", "s2:1"]);
    assert_eq!(env.active(), "s1:2");
    assert_eq!(tabs(&env), json!({ "s1:4": "server" }));

    // Going back to the space lands on the tab you left, wherever it is now.
    env.ok(&["go", "s2"]);
    env.ok(&["tab", "reorder", "s1:2", "1"]);
    assert_eq!(env.windows(), ["s1:2", "s1:1", "s1:4", "s2:1"]);
    assert_eq!(env.active(), "s2:1");
    env.ok(&["go", "s1"]);
    assert_eq!(env.active(), "s1:1");

    // Where it is already, nowhere, or no tab.
    env.ok(&["tab", "reorder", "s1:1", "1"]);
    assert_eq!(env.windows(), ["s1:2", "s1:1", "s1:4", "s2:1"]);
    let err = env.fails(&["tab", "reorder", "s1:1", "0"]);
    assert!(err.contains("positions start at 1"), "{err}");
    let err = env.fails(&["tab", "reorder", "s1:3", "1"]);
    assert!(err.contains("there's no tab s1:3"), "{err}");
}

#[test]
fn tab_reorder_renames_the_tabs_it_means_when_they_were_renamed_before() {
    let env = Env::new();
    env.renamed_space("s1", &env.dir("ren"));
    env.set_active("s1:2");
    // One window on the first tab, two on the second.
    let mut windows = env.windows();
    windows.sort();
    assert_eq!(windows, ["s1:1", "s1:2", "s1:2"]);

    env.ok(&["tab", "reorder", "s1:2", "1"]);
    let mut windows = env.windows();
    windows.sort();
    assert_eq!(windows, ["s1:1", "s1:1", "s1:2"], "the tabs swapped");
    assert_eq!(env.active(), "s1:1", "still on the same tab");
    assert_eq!(env.workspace_names(), ["s1:1", "s1:2"]);
}

#[test]
fn tab_reorder_moves_the_windows_of_homes_tabs() {
    let env = Env::new();
    env.add_window("1");
    env.add_window("2");
    env.add_window("2");
    env.add_window("13");
    // Tab 3 is empty, but it's the one you're on.
    env.set_active("3");
    env.ok(&["tab", "rename", "home:2", "mail"]);

    env.ok(&["tab", "reorder", "home:3", "1"]);
    assert_eq!(env.windows(), ["2", "3", "3", "13"]);
    assert_eq!(env.active(), "1");
    assert_eq!(env.tab_names(0), json!({ "home:3": "mail" }));

    env.ok(&["tab", "reorder", "home:3", "2"]);
    assert_eq!(env.windows(), ["3", "2", "2", "13"]);
    assert_eq!(env.active(), "1");
    assert_eq!(env.tab_names(0), json!({ "home:2": "mail" }));
}

#[test]
fn tab_send_needs_a_free_slot() {
    let env = Env::new();
    env.add_window("1");
    for n in 1..=10 {
        env.add_window(&format!("s1:{n}"));
    }
    env.set_active("1");
    let err = env.fails(&["tab", "send", "s1"]);
    assert!(err.contains("all 10 tabs of 's1' are open"), "{err}");
    assert_eq!(env.active(), "1");
}

#[test]
fn tab_close_closes_a_tabs_windows_and_moves_on_to_another() {
    let env = Env::new();
    env.add_window("1");
    env.add_terminal("s1:1", &env.dir("ren"));
    env.add_window("s1:2");
    env.add_window("s1:2");
    env.add_window("s1:4");
    env.set_active("s1:1");

    assert_eq!(
        env.ok(&["tab", "close", "s1:2"]),
        "Closed 2 windows on tab 2\n"
    );
    assert_eq!(env.windows(), ["1", "s1:1", "s1:4"]);
    assert_eq!(env.active(), "s1:1", "you stay where you are");

    // The one you're on: the next tab, or with none after it, the one before.
    assert_eq!(
        env.ok(&["tab", "close", "s1:1"]),
        "Closed 1 window on tab 1\n"
    );
    assert_eq!(env.active(), "s1:4");
    let err = env.fails(&["tab", "close", "s1:9"]);
    assert!(err.contains("there's no tab s1:9"), "{err}");

    // Empty, it's only left.
    env.set_active("s1:6");
    assert_eq!(
        env.ok(&["tab", "close", "s1:6"]),
        "No windows open on tab 6\n"
    );
    assert_eq!(env.active(), "s1:4");

    // Its only tab: you stay on it, empty, as the space stays.
    env.ok(&["tab", "close", "s1:4"]);
    assert_eq!(env.windows(), ["1"]);
    assert_eq!(env.active(), "s1:4");
    assert_eq!(env.ls_json().len(), 2);
}

#[test]
fn tab_rename_and_close_take_the_tab_you_are_on() {
    let env = Env::new();
    env.add_window("1");
    env.add_terminal("s1:1", &env.dir("ren"));
    env.add_window("s1:2");
    env.set_active("s1:2");

    assert_eq!(
        env.ok(&["tab", "rename", "server"]),
        "Named tab 2 'server'\n"
    );
    assert_eq!(env.tab_names(1), json!({ "s1:2": "server" }));
    assert_eq!(env.ok(&["tab", "close"]), "Closed 1 window on tab 2\n");
    assert_eq!(env.windows(), ["1", "s1:1"]);
    assert_eq!(env.active(), "s1:1");
}

#[test]
fn spaces_and_tabs_have_their_own_commands() {
    let env = Env::new();
    env.add_terminal("s1:1", &env.dir("ren"));
    env.add_window("s1:2");
    env.set_active("s1:1");

    // A tab isn't a space, nor a space a tab.
    for args in [
        &["rename", "s1:2", "x"][..],
        &["reorder", "s1:2", "1"],
        &["close", "s1:2"],
    ] {
        let err = env.fails(args);
        assert!(err.contains("no space called 's1:2'"), "{err}");
    }
    for args in [
        &["tab", "rename", "s1", "x"][..],
        &["tab", "reorder", "s1", "1"],
        &["tab", "close", "s1"],
        // Nor is what a space is called with a number one.
        &["tab", "close", "ren:2"],
    ] {
        let err = env.fails(args);
        assert!(err.contains("isn't a tab"), "{err}");
    }
    assert_eq!(env.windows(), ["s1:1", "s1:2"]);

    // Even for a space called as a tab would be given.
    env.ok(&["rename", "s1", "s1:2"]);
    env.ok(&["tab", "rename", "s1:2", "server"]);
    assert_eq!(env.tab_names(1), json!({ "s1:2": "server" }));
    env.ok(&["close", "s1:2"]);
    assert!(env.windows().is_empty());
}

#[test]
fn tab_close_closes_a_home_tab_on_this_monitor() {
    let env = Env::new();
    env.add_window("1");
    env.add_window("3");
    env.add_window("13");
    env.set_active("3");

    assert_eq!(
        env.ok(&["tab", "close", "home:3"]),
        "Closed 1 window on tab 3\n"
    );
    assert_eq!(env.windows(), ["1", "13"], "not the other monitor's");
    assert_eq!(env.active(), "1");

    // Its last tab on this monitor: home doesn't end.
    assert_eq!(
        env.ok(&["tab", "close", "home:1"]),
        "Closed 1 window on tab 1\n"
    );
    assert_eq!(env.windows(), ["13"]);
    assert_eq!(env.active(), "1");
}

#[test]
fn terminal_opens_in_the_focused_terminals_folder_or_the_spaces() {
    let env = Env::new();
    let (ren, docs) = (env.dir("ren"), env.dir("ren/docs"));
    env.add_terminal("s1:1", &ren);
    env.set_active("s1:1");
    env.ok(&["ls"]);

    // Each opens on its own, so is waited for.
    let terminal = |count: usize| {
        env.ok(&["terminal"]);
        env.launched(count).pop().unwrap()
    };
    // An empty tab of the space: its folder.
    env.set_active("s1:2");
    assert_eq!(terminal(1), ren.display().to_string());
    // A tab whose terminal is elsewhere: that terminal's folder.
    env.add_terminal("s1:2", &docs);
    assert_eq!(terminal(2), docs.display().to_string());
    // Home with nothing focused: home.
    env.ok(&["go", "home"]);
    assert_eq!(terminal(3), env.dir("").display().to_string());
}

#[test]
fn ls_lists_spaces_with_counts() {
    let env = Env::new();
    let ren = env.dir("Projects/ren");
    env.add_window("1");
    env.add_terminal("s1:1", &ren);
    env.add_window("s1:2");
    env.add_window("special:scratchpad");
    env.set_active("s1:2");
    // One named by something else isn't a space.
    env.add_window("tax:1");
    let firefox = "org.mozilla.firefox".to_string();
    env.hypr.lock().unwrap().classes.insert(3, firefox);

    assert_eq!(
        env.ok(&["ls"]),
        "  home  home  2 windows\n\
         * s1    ren   2 windows    ~/Projects/ren\n"
    );
    let rows = env.ls_json();
    assert_eq!(
        rows[1]["tabs"],
        json!([
            { "id": "s1:1", "slot": 1, "monitor": "eDP-1", "label": "ren", "named": false, "shown": false, "status": null },
            { "id": "s1:2", "slot": 2, "monitor": "eDP-1", "label": "Firefox", "named": false, "shown": true, "status": null },
        ])
    );
    assert_eq!(rows[0]["folder"], Value::Null);
    assert_eq!(rows[1]["left_at"], Value::Null, "never left");
    assert_eq!(rows.len(), 2);

    env.ok(&["go", "home"]);
    assert!(env.ls_json()[1]["left_at"].as_u64().is_some_and(|t| t > 0));
}

#[test]
fn ls_json_lists_the_space_each_monitor_shows() {
    let env = Env::new();
    env.add_window("s1:1");
    env.add_window("s2:11");
    env.set_active("s1:1");
    env.plug_in("s2:11");

    let list: Value = serde_json::from_str(&env.ok(&["ls", "--json"])).unwrap();
    assert_eq!(
        list["monitors"],
        json!([
            { "name": "eDP-1", "space": "s1" },
            { "name": "DP-1", "space": "s2" },
        ])
    );
}

#[test]
fn ls_marks_a_space_only_another_monitor_shows() {
    let env = Env::new();
    let (ren, notes) = (env.dir("Projects/ren"), env.dir("Projects/notes"));
    env.add_terminal("s1:1", &ren);
    env.add_terminal("s2:11", &notes);
    env.set_active("s1:1");
    env.plug_in("s2:11");

    assert_eq!(
        env.ok(&["ls"]),
        "  home  home   0 windows\n\
         * s1    ren    1 window     ~/Projects/ren\n\
         · s2    notes  1 window     ~/Projects/notes\n"
    );
}

#[test]
fn ls_with_one_monitor_marks_only_the_active_space() {
    let env = Env::new();
    let ren = env.dir("Projects/ren");
    env.add_window("1");
    env.add_terminal("s1:1", &ren);
    env.set_active("s1:1");

    assert_eq!(
        env.ok(&["ls"]),
        "  home  home  1 window\n\
         * s1    ren   1 window     ~/Projects/ren\n"
    );
}

#[test]
fn windows_of_one_process_are_told_apart() {
    let env = Env::new();
    let (a, b) = (env.dir("a"), env.dir("b"));
    let first = env.add_terminal("s1:1", &a);
    let second = env.add_terminal("s2:1", &b);
    let address = |window: &str| u32::from_str_radix(&window[2..], 16).unwrap();
    let (one, two) = (address(&first), address(&second));
    env.hypr.lock().unwrap().shared.insert(two, one);
    let shells = |pids: &[u32]| {
        let pids: Vec<String> = pids.iter().map(u32::to_string).collect();
        let file = env.cwds().join(format!("{}.shells", 1000 + one));
        fs::write(file, pids.join(" ")).unwrap();
    };
    shells(&[1000 + one, 1000 + two]);
    let folders = |rows: &[Value]| -> Vec<Value> {
        rows[1..]
            .iter()
            .map(|r| terminals(r)[0]["terminal"]["folder"].clone())
            .collect()
    };
    let (a, b) = (json!(a), json!(b));
    assert_eq!(folders(&env.ls_json()), [a.clone(), b.clone()]);
    assert_eq!(env.ls_json()[2]["label"], "b");

    // A new terminal opens where the focused one is.
    env.set_active("s1:1");
    env.ok(&["terminal"]);
    assert_eq!(json!(env.launched(1)[0]), a);

    // A shell more than there are windows, as a tab or a window on its way:
    // the watch knows which were theirs.
    let watch = Watch::start(&env);
    watch.settled(Duration::from_millis(400));
    std::os::unix::fs::symlink(env.dir("c"), env.cwds().join("5")).unwrap();
    shells(&[1000 + one, 1000 + two, 5]);
    env.cd(&second, &env.dir("d"));
    let state = watch.settled(Duration::from_millis(2500));
    assert_eq!(state["spaces"][1]["label"], "a");
    assert_eq!(state["spaces"][2]["label"], "d");
}

#[test]
fn ls_lists_each_spaces_terminals_by_what_they_run() {
    let env = Env::new();
    let ren = env.dir("Projects/ren");
    let notes = env.add_terminal("1", &env.dir(""));
    env.add_window("2");
    let agent = env.add_terminal("s1:1", &ren);
    let shell = env.add_terminal("s1:2", &ren.join("src"));
    env.run_program(&agent, Some("claude"));

    let rows = env.ls_json();
    let shells = |row: &Value| -> Vec<Value> {
        terminals(row)
            .iter()
            .map(|w| json!({ "address": w["address"], "tab": w["tab"], "terminal": w["terminal"] }))
            .collect()
    };
    assert_eq!(
        shells(&rows[0]),
        [
            json!({ "address": notes, "tab": "home:1", "terminal": { "folder": env.dir("").display().to_string(), "program": null, "label": "~", "status": null } })
        ]
    );
    // The window that isn't a terminal is listed too, without one.
    let home = rows[0]["windows"].as_array().unwrap();
    assert_eq!(home.len(), 2);
    assert_eq!(home[1]["tab"], "home:2");
    assert!(home[1].get("terminal").is_none(), "{}", home[1]);
    assert_eq!(
        shells(&rows[1]),
        [
            json!({ "address": agent, "tab": "s1:1", "terminal": { "folder": ren.display().to_string(), "program": "claude", "label": "claude", "status": null } }),
            json!({ "address": shell, "tab": "s1:2", "terminal": { "folder": ren.join("src").display().to_string(), "program": null, "label": "src", "status": null } }),
        ]
    );
    // The space still goes by its first terminal's checkout.
    assert_eq!(rows[1]["label"], "ren");

    env.run_program(&agent, None);
    assert_eq!(terminals(&env.ls_json()[1])[0]["terminal"]["label"], "ren");
}

#[test]
fn shell_is_your_own_after_the_conversation() {
    let env = Env::new();
    let shell = env.root.path().join("myshell");
    fs::write(&shell, "#!/bin/sh\necho \"$0 $*\"; env | grep SPACES_R\n").unwrap();
    fs::set_permissions(&shell, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    let run = |resume: &str| {
        let out = env
            .command(&["shell"])
            .env("SHELL", &shell)
            .env("SPACES_RESUME", resume)
            .env("SPACES_RESTORE", "1")
            .stdin(std::process::Stdio::null())
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };
    let path = shell.display();
    let id = "be6fb713-2beb-4233-86c2-266ee407ec56";
    assert_eq!(
        run(&format!("claude {id}")),
        format!("{path} -i -c claude --resume {id} || claude; exec '{path}'")
    );
    // Nothing that can be picked up: just the shell.
    assert_eq!(run("claude x; rm -rf ~"), path.to_string());
}

#[test]
fn ls_shows_what_an_agent_is_doing() {
    let env = Env::new();
    let window = env.add_terminal("s1:1", &env.dir("app"));
    env.set_active("1");
    for (word, shown) in [
        ("idle", Value::Null),
        ("working", json!("working")),
        ("waiting", json!("waiting")),
        ("", Value::Null),
    ] {
        env.agent_is(&window, word);
        let rows = env.ls_json();
        assert_eq!(rows[1]["status"], shown, "{word}");
        assert_eq!(
            terminals(&rows[1])[0]["terminal"]["status"],
            shown,
            "{word}"
        );
    }
}

#[test]
fn watch_shows_what_an_agent_is_doing_and_clears_done_once_seen() {
    use std::time::Duration;
    let env = Env::new();
    let app = env.dir("app");
    let agent = env.add_terminal("s1:1", &app);
    let other = env.add_terminal("s1:2", &app);
    env.add_window("1");
    env.set_active("s1:1");
    env.agent_is(&agent, "idle");
    env.agent_is(&other, "working");

    let watch = Watch::start(&env);
    let tabs = |wanted: [Value; 2]| {
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while watch.next_tabs(Duration::from_secs(3)) != wanted {
            assert!(std::time::Instant::now() < deadline, "never {wanted:?}");
        }
    };
    // It hasn't started: that's not done.
    tabs([Value::Null, json!("working")]);
    watch.joined(&env);
    // Its tabs show, and you are in neither window.
    env.event("activewindowv2>>");

    env.agent_is(&agent, "waiting");
    tabs([json!("waiting"), json!("working")]);
    // You answered.
    env.agent_is(&agent, "working");
    tabs([json!("working"), json!("working")]);
    env.agent_is(&agent, "idle");
    tabs([json!("done"), json!("working")]);
    env.agent_is(&other, "idle");
    tabs([json!("done"), json!("done")]);

    // Focusing the first clears its `done`, and leaves the other's alone.
    env.event(&format!(
        "activewindowv2>>{}",
        agent.trim_start_matches("0x")
    ));
    tabs([Value::Null, json!("done")]);

    // Its next turn ends while you're elsewhere: `done` again.
    env.event("activewindowv2>>");
    env.agent_is(&agent, "working");
    tabs([json!("working"), json!("done")]);
    env.agent_is(&agent, "idle");
    tabs([json!("done"), json!("done")]);

    // It exits, or is killed.
    env.agent_exits(&agent);
    tabs([Value::Null, json!("done")]);
}

#[test]
fn watch_rings_when_an_agent_needs_you_or_finishes_unseen() {
    use std::time::Duration;
    let env = Env::new();
    let bin = env.root.path().join("bin");
    fs::create_dir_all(&bin).unwrap();
    let played = env.root.path().join("played");
    fs::write(
        bin.join("pw-play"),
        format!("#!/bin/sh\necho \"$1\" >> '{}'\n", played.display()),
    )
    .unwrap();
    fs::set_permissions(
        bin.join("pw-play"),
        std::os::unix::fs::PermissionsExt::from_mode(0o755),
    )
    .unwrap();
    // Its own sound for done; Herdr's, built in, for waiting.
    env.write_config("[sounds]\nenabled = true\ndone = \"/s/done.oga\"\n");
    let heard = || {
        thread::sleep(Duration::from_millis(300));
        fs::read_to_string(&played)
            .unwrap_or_default()
            .lines()
            .map(String::from)
            .collect::<Vec<_>>()
    };

    let agent = env.add_terminal("s1:1", &env.dir("app"));
    // Waiting since before `watch` started: no sound for that.
    env.agent_is(&agent, "waiting");
    env.add_window("1");
    env.set_active("s1:1");

    let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap());
    let mut command = env.command(&["watch", "--sounds"]);
    command.env("PATH", path);
    let watch = Watch::run(command);
    assert_eq!(
        watch.next_rows(Duration::from_secs(3))[1]["status"],
        "waiting"
    );
    watch.joined(&env);
    env.event("activewindowv2>>");
    assert!(heard().is_empty());

    let set = |word: &str| {
        env.agent_is(&agent, word);
        let _ = watch.next_rows(Duration::from_secs(1));
    };
    set("working");
    set("waiting");
    let request = env.root.path().join("run/omarchy-spaces/request.mp3");
    assert_eq!(heard(), [request.display().to_string()]);
    assert_eq!(
        fs::read(&request).unwrap(),
        fs::read("assets/sounds/request.mp3").unwrap()
    );

    // Asking again in the same turn rings again.
    set("working");
    set("waiting");
    assert_eq!(heard().len(), 2);

    set("working");
    set("idle");
    assert_eq!(heard().len(), 3);
    assert_eq!(heard()[2], "/s/done.oga");

    // Finishing while you're looking at the window: silent.
    env.event(&format!(
        "activewindowv2>>{}",
        agent.trim_start_matches("0x")
    ));
    let _ = watch.next_rows(Duration::from_secs(1));
    set("working");
    set("idle");
    assert_eq!(heard().len(), 3);

    // Unless you turn them on, there are none.
    env.write_config("[sounds]\ndone = \"/s/done.oga\"\n");
    thread::sleep(Duration::from_millis(300));
    set("working");
    set("waiting");
    assert_eq!(heard().len(), 3);
}

#[test]
fn ls_without_hyprland_lists_what_it_remembers() {
    let env = Env::new();
    env.add_terminal("s1:1", &env.dir("ren"));
    env.ok(&["ls"]);
    let out = env
        .command(&["ls"])
        .env_remove("HYPRLAND_INSTANCE_SIGNATURE")
        .output()
        .unwrap();
    assert!(out.status.success());
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "  home  home  -\n  s1    ren   -            ~/ren\n"
    );
}

#[test]
fn watch_captures_browsers_even_with_restore_off() {
    // `space restore` still opens them when you ask.
    for config in ["", "[restore]\nenabled = false\n", "[restore]\nenabled = "] {
        let env = Env::new();
        env.write_config(config);
        env.add_terminal("s1:1", &env.dir("app"));
        let window = env.add_window("s1:1");
        let address = u32::from_str_radix(window.trim_start_matches("0x"), 16).unwrap();
        let mut hypr = env.hypr.lock().unwrap();
        hypr.classes.insert(address, "chromium".into());
        drop(hypr);
        env.set_active("s1:1");
        // What a watch before this one saved.
        fs::create_dir_all(env.state()).unwrap();
        let session = env.state().join("session-restored.json");
        let saved = json!({ "instance": "test", "spaces": [{ "windows": [
            { "tab": 1, "address": window, "browser":
                { "name": "chromium", "profile": "Default", "urls": ["https://a/"] } },
        ] }] });
        fs::write(&session, saved.to_string()).unwrap();

        let watch = Watch::start(&env);
        watch.next_rows(Duration::from_secs(3));
        let file = env.state().join("session.json");
        let deadline = Instant::now() + Duration::from_secs(5);
        while !file.exists() {
            assert!(Instant::now() < deadline, "never saved");
            thread::sleep(Duration::from_millis(20));
        }
        let text = fs::read_to_string(&file).unwrap();
        assert!(
            text.contains("https://a/"),
            "capture ignores config: {config}: {text}"
        );
    }
}

#[test]
fn watch_saves_other_apps_and_skips_dialogs_and_incognito_browsers() {
    let env = Env::new();
    env.add_terminal("s1:1", &env.dir("app"));
    let addr = |w: String| u32::from_str_radix(w.trim_start_matches("0x"), 16).unwrap();
    let files = addr(env.add_window("s1:1"));
    let dialog = addr(env.add_window("s1:1"));
    let incognito = addr(env.add_window("s1:1"));
    let mystery = addr(env.add_window("s1:1"));
    let placeholder = addr(env.add_window("s1:1"));
    {
        let mut hypr = env.hypr.lock().unwrap();
        hypr.classes.insert(files, "Files".into());
        hypr.classes.insert(dialog, "Files".into());
        hypr.floating.insert(dialog);
        hypr.shared.insert(dialog, files);
        // Unnoted chromium (incognito): browser source returns Skip so it must
        // NOT fall through to chromium.desktop.
        hypr.classes.insert(incognito, "chromium".into());
        hypr.classes.insert(mystery, "Mystery".into());
        hypr.classes.insert(placeholder, "org.quickshell".into());
        hypr.titles
            .insert(placeholder, "omarchy-spaces placeholder 1-s1-0".into());
    }
    env.set_active("s1:1");

    let watch = Watch::start(&env);
    watch.next_rows(Duration::from_secs(3));
    let file = env.state().join("session.json");
    let deadline = Instant::now() + Duration::from_secs(5);
    while !file.exists() {
        assert!(Instant::now() < deadline, "never saved");
        thread::sleep(Duration::from_millis(20));
    }
    let saved: Value = serde_json::from_str(&fs::read_to_string(&file).unwrap()).unwrap();
    let windows = saved["spaces"][0]["windows"].as_array().unwrap();
    assert_eq!(windows.len(), 2, "{saved}");
    assert!(windows[0].get("terminal").is_some(), "{saved}");
    assert_eq!(
        windows[1]["app"],
        json!({ "class": "Files", "entry": "files" })
    );
}

#[test]
fn watch_saves_and_restores_reported_non_terminal_app() {
    let env = Env::new();
    let docs = env.dir("docs");
    let win = env.add_window("s1:1");
    let addr = u32::from_str_radix(win.trim_start_matches("0x"), 16).unwrap();
    let pid = 1000 + addr;
    {
        let mut hypr = env.hypr.lock().unwrap();
        hypr.classes.insert(addr, "org.pwmt.zathura".into());
        hypr.custom_apps
            .insert("/opt/zathura-resume".into(), "org.pwmt.zathura".into());
    }
    fs::write(
        env.cwds().join(format!("{pid}.window")),
        json!({
            "restore": {
                "argv": ["/opt/zathura-resume", "/secret-token/doc.pdf"],
                "cwd": docs
            }
        })
        .to_string(),
    )
    .unwrap();
    env.set_active("s1:1");

    // 1. Capture saves the reported `restore` on the App record.
    let watch = Watch::start(&env);
    watch.next_rows(Duration::from_secs(3));
    let file = env.state().join("session.json");
    let deadline = Instant::now() + Duration::from_secs(5);
    while !file.exists() {
        assert!(Instant::now() < deadline, "never saved");
        thread::sleep(Duration::from_millis(20));
    }
    let saved_text = fs::read_to_string(&file).unwrap();
    let saved: Value = serde_json::from_str(&saved_text).unwrap();
    assert_eq!(
        saved["spaces"][0]["windows"][0]["app"],
        json!({
            "class": "org.pwmt.zathura",
            "entry": "org.pwmt.zathura",
            "restore": {
                "argv": ["/opt/zathura-resume", "/secret-token/doc.pdf"],
                "cwd": docs
            }
        })
    );
    drop(watch);

    // 2. A reported `restore` runs its own argv + cwd, not the desktop entry.
    let env2 = Env::new();
    env2.hypr
        .lock()
        .unwrap()
        .custom_apps
        .insert("/opt/zathura-resume".into(), "org.pwmt.zathura".into());
    fs::create_dir_all(env2.state()).unwrap();
    let mut prev: Value = serde_json::from_str(&saved_text).unwrap();
    prev["instance"] = json!("before");
    fs::write(env2.state().join("session.json"), prev.to_string()).unwrap();

    let out = env2.ok(&["restore"]);
    assert!(out.contains("Restored 1 space"), "{out}");
    let hypr = env2.hypr.lock().unwrap();
    assert_eq!(hypr.windows, ["s1:1"]);
    assert!(hypr.classes_on.is_empty());
    let expected = format!("cd -- '{}' && export SPACES_RESTORE=", docs.display());
    assert!(
        hypr.dispatched.iter().any(|d| d.contains(&expected)
            && d.contains("'/opt/zathura-resume' '/secret-token/doc.pdf'")),
        "{:#?}",
        hypr.dispatched
    );
    assert!(
        !hypr
            .dispatched
            .iter()
            .any(|d| d.contains("zathura.desktop")),
        "reported restore must beat desktop entry"
    );

    // 3. When `cwd` is gone, restore skips it, drops the empty space before
    //    `fresh_space`, and logs the skip reason without leaking command args.
    fs::remove_dir_all(&docs).unwrap();
    let env3 = Env::new();
    fs::create_dir_all(env3.state()).unwrap();
    fs::write(env3.state().join("session.json"), prev.to_string()).unwrap();
    let output = env3.command(&["restore"]).output().unwrap();
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stdout.contains("Restored 0 spaces"), "{stdout}");
    assert!(stderr.contains("org.pwmt.zathura"), "{stderr}");
    assert!(
        !stderr.contains("secret-token"),
        "must never log command: {stderr}"
    );
    assert!(env3.hypr.lock().unwrap().windows.is_empty());
}

#[test]
fn restore_opens_desktop_entry_apps_and_fills_multiple_windows_from_one_start() {
    let saved = json!({ "version": 1, "instance": "before", "spaces": [
        { "id": "s1", "name": "Files", "windows": [
            { "tab": 1, "app": { "class": "Files", "entry": "files" } },
            { "tab": 2, "app": { "class": "Files", "entry": "files" } },
        ] },
    ] });
    // An app that reopens 2 windows on 1 start (even without keeping
    // SPACES_RESTORE) fills both identical places without being launched a
    // second time.
    let env = Env::new();
    {
        let mut hypr = env.hypr.lock().unwrap();
        hypr.windows_per_start.insert("Files".into(), 2);
        hypr.drops_token.insert("Files".into());
    }
    fs::create_dir_all(env.state()).unwrap();
    fs::write(env.state().join("session.json"), saved.to_string()).unwrap();
    let out = env.ok(&["restore"]);
    assert!(out.contains("Restored 1 space"), "{out}");
    let hypr = env.hypr.lock().unwrap();
    let mut windows = hypr.windows.clone();
    windows.sort();
    assert_eq!(windows, ["s1:1", "s1:2"]);
    assert!(hypr.classes_on.is_empty(), "class rule cleaned up");
    let starts = hypr
        .dispatched
        .iter()
        .filter(|d| d.contains("'files.desktop'"))
        .count();
    assert_eq!(
        starts, 1,
        "one start filled both places: {:#?}",
        hypr.dispatched
    );
}

#[test]
fn watch_brings_out_strays_and_disables_leftover_restore_rules() {
    let env = Env::new();
    env.add_window("s1:1");
    env.set_active("s1:1");
    let watch = Watch::start(&env);
    watch.next_rows(Duration::from_secs(3));

    let cleared = |within: Duration| {
        let deadline = Instant::now() + within;
        while Instant::now() < deadline {
            let hypr = env.hypr.lock().unwrap();
            let no_hidden = !hypr
                .windows
                .iter()
                .any(|w| w.starts_with("special:omarchy-spaces"));
            let no_rules = hypr.classes_on.is_empty();
            if no_hidden && no_rules {
                return true;
            }
            drop(hypr);
            thread::sleep(Duration::from_millis(20));
        }
        false
    };

    // Simulate a running restore holding `.restore.lock` with active rules and
    // both a stray app window and a stray placeholder.
    fs::create_dir_all(env.state()).unwrap();
    let restoring = fs::File::create(env.state().join(".restore.lock")).unwrap();
    restoring.lock().unwrap();
    {
        let mut hypr = env.hypr.lock().unwrap();
        hypr.classes_on.insert(
            "omarchy-spaces-restore-1".into(),
            ("^Files$".into(), "special:omarchy-spaces-1".into()),
        );
        hypr.classes_on.insert(
            "omarchy-spaces-restore-placeholders".into(),
            (r"^org\.quickshell$".into(), "special:omarchy-spaces".into()),
        );
    }
    let late = env.add_window("special:omarchy-spaces-1");
    let late = late.trim_start_matches("0x");
    let stray_ph = env.add_window("special:omarchy-spaces");
    let stray_ph_addr = u32::from_str_radix(stray_ph.trim_start_matches("0x"), 16).unwrap();
    {
        let mut hypr = env.hypr.lock().unwrap();
        hypr.classes.insert(stray_ph_addr, "org.quickshell".into());
        hypr.titles
            .insert(stray_ph_addr, "omarchy-spaces placeholder 99-s1-0".into());
    }
    env.event(&format!(
        "openwindow>>{late},special:omarchy-spaces-1,Files,Home"
    ));
    assert!(!cleared(Duration::from_millis(600)));

    // Once the restore lock is released (as when `space restore` is killed),
    // `watch` closes the stray placeholder, moves the stray window out, and
    // turns off all leftover restore rules.
    drop(restoring);
    assert!(cleared(Duration::from_secs(3)));
    assert_eq!(env.windows(), ["s1:1", "s1:1"]);
    assert!(env.hypr.lock().unwrap().classes_on.is_empty());
}

#[test]
fn ls_json_hides_restore_placeholders() {
    let env = Env::new();
    let real = env.add_window("s1:1");
    let ph = env.add_window("s1:1");
    let ph_addr = u32::from_str_radix(ph.trim_start_matches("0x"), 16).unwrap();
    {
        let mut hypr = env.hypr.lock().unwrap();
        hypr.classes.insert(ph_addr, "org.quickshell".into());
        hypr.titles
            .insert(ph_addr, "omarchy-spaces placeholder 1-s1-1".into());
    }
    env.set_active("s1:1");

    let rows = env.ls_json();
    let s1 = rows.iter().find(|row| row["id"] == "s1").unwrap();
    let ls_addrs: Vec<&str> = s1["windows"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|w| w["address"].as_str())
        .collect();
    assert_eq!(
        ls_addrs,
        [real.as_str()],
        "placeholder hidden from ls --json"
    );

    let listed: Value = serde_json::from_str(&env.ok(&["window", "ls", "--json"])).unwrap();
    let addrs: Vec<&str> = listed["windows"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|w| w["address"].as_str())
        .collect();
    assert_eq!(addrs, [real.as_str()]);
}

/// A running `space watch`, its lines read on a thread.
struct Watch {
    child: std::process::Child,
    lines: std::sync::mpsc::Receiver<String>,
}

impl Watch {
    fn start(env: &Env) -> Self {
        Self::run(env.command(&["watch"]))
    }

    fn run(mut command: Command) -> Self {
        let mut child = command
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let stdout = child.stdout.take().unwrap();
        let (send, lines) = std::sync::mpsc::channel();
        thread::spawn(move || {
            use std::io::BufRead;
            for line in std::io::BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                if send.send(line).is_err() {
                    break;
                }
            }
        });
        Self { child, lines }
    }

    /// The labels in the next list it prints within `within`.
    #[track_caller]
    fn next(&self, within: std::time::Duration) -> Vec<String> {
        self.next_rows(within)
            .iter()
            .map(|r| r["label"].as_str().unwrap().to_string())
            .collect()
    }

    /// The spaces in the next line it prints within `within`.
    #[track_caller]
    fn next_rows(&self, within: std::time::Duration) -> Vec<Value> {
        self.next_state(within)["spaces"]
            .as_array()
            .unwrap()
            .clone()
    }

    /// What the agents in the first monitor's tabs are doing, in the next line
    /// it prints within `within`.
    #[track_caller]
    fn next_tabs(&self, within: std::time::Duration) -> Vec<Value> {
        let state = self.next_state(within);
        let tabs = state["monitors"][0]["tabs"].as_array().unwrap().iter();
        tabs.map(|tab| tab["status"].clone()).collect()
    }

    /// The next line it prints within `within`.
    #[track_caller]
    fn next_state(&self, within: std::time::Duration) -> Value {
        let line = self
            .lines
            .recv_timeout(within)
            .expect("space watch printed nothing new in time");
        serde_json::from_str(&line).unwrap()
    }

    /// The last line it prints before saying nothing for `quiet`.
    #[track_caller]
    fn settled(&self, quiet: std::time::Duration) -> Value {
        let mut last = None;
        while let Ok(line) = self.lines.recv_timeout(quiet) {
            last = Some(line);
        }
        serde_json::from_str(&last.expect("space watch printed nothing")).unwrap()
    }

    /// Waits for its listener to join, so events reach it.
    fn joined(&self, env: &Env) {
        for _ in 0..100 {
            if !env.listeners.lock().unwrap().is_empty() {
                return;
            }
            thread::sleep(std::time::Duration::from_millis(10));
        }
        panic!("space watch never listened to events");
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn watch_prints_the_spaces_again_as_they_change() {
    use std::time::Duration;
    let env = Env::new();
    let (notes, japanese, mail, inbox) = (
        env.dir("notes"),
        env.dir("japanese"),
        env.dir("mail"),
        env.dir("inbox"),
    );
    let watch = Watch::start(&env);
    assert_eq!(watch.next(Duration::from_secs(2)), ["home"]);
    watch.joined(&env);

    // A window opens: Hyprland says so.
    let first = env.add_terminal("s1:1", &notes);
    env.event("openwindow>>1,s1:1,kitty,zsh");
    assert_eq!(watch.next(Duration::from_secs(1)), ["home", "notes"]);

    // In the space you're in, a `cd` shows within a fraction of a second,
    // though nothing says so.
    env.set_active("s1:1");
    env.event("workspacev2>>-1,s1:1");
    let _ = watch.next(Duration::from_secs(1));
    env.cd(&first, &japanese);
    assert_eq!(watch.next(Duration::from_millis(800)), ["home", "japanese"]);

    // Elsewhere, a terminal's new title is enough, well before the slow
    // round would read it.
    let other = env.add_terminal("s2:1", &mail);
    env.event("openwindow>>2,s2:1,kitty,zsh");
    assert_eq!(
        watch.next(Duration::from_secs(1)),
        ["home", "japanese", "mail"]
    );
    env.cd(&other, &inbox);
    env.event("windowtitlev2>>2,~/inbox");
    assert_eq!(
        watch.next(Duration::from_millis(1500)),
        ["home", "japanese", "inbox"]
    );

    // A name given by another `space` command.
    env.ok(&["rename", "s2", "Inbox"]);
    assert_eq!(
        watch.next(Duration::from_secs(1)),
        ["home", "japanese", "Inbox"]
    );

    // Nothing changed: nothing printed.
    assert!(
        watch
            .lines
            .recv_timeout(Duration::from_millis(500))
            .is_err()
    );
}

/// The space each monitor shows, and the one that's active, in a line of
/// `space watch`.
fn places(state: &Value) -> (Vec<(String, String)>, Vec<String>) {
    let text = |v: &Value| v.as_str().unwrap().to_string();
    let monitors = state["monitors"].as_array().unwrap().iter();
    let spaces = state["spaces"].as_array().unwrap().iter();
    (
        monitors
            .map(|m| (text(&m["name"]), text(&m["space"])))
            .collect(),
        spaces
            .filter(|row| row["active"] == true)
            .map(|row| text(&row["id"]))
            .collect(),
    )
}

#[test]
fn watch_shows_where_you_are_after_switching_quickly() {
    let env = Env::new();
    env.add_window("s1:1");
    env.add_window("s2:1");
    env.add_window("s3:1");
    env.set_active("s1:1");
    let watch = Watch::start(&env);
    watch.joined(&env);
    let _ = watch.settled(Duration::from_millis(400));

    for round in 0..10 {
        let to = ["s2:1", "s3:1", "s1:1"];
        for name in to {
            env.set_active(name);
            env.event(&format!("workspacev2>>-1,{name}"));
            thread::sleep(Duration::from_millis(round * 5));
        }
        // Each line is right in itself, and the last one is where you are.
        let mut last = None;
        while let Ok(line) = watch.lines.recv_timeout(Duration::from_millis(300)) {
            let state: Value = serde_json::from_str(&line).unwrap();
            let (monitors, active) = places(&state);
            assert_eq!(monitors, [("eDP-1".to_string(), active[0].clone())]);
            assert_eq!(active.len(), 1);
            last = Some(active[0].clone());
        }
        // Nothing printed is nothing changed: back before it looked.
        if let Some(last) = last {
            assert_eq!(last, "s1");
        }
    }
}

#[test]
fn watch_shows_a_switch_and_the_space_it_left_at_once() {
    let env = Env::new();
    env.add_window("s1:1");
    env.add_window("s2:1");
    env.set_active("s1:1");
    let watch = Watch::start(&env);
    watch.joined(&env);
    let _ = watch.settled(Duration::from_millis(400));

    env.ok(&["go", "s2"]);
    env.event("workspacev2>>-1,s2:1");
    let state = watch.next_state(Duration::from_secs(1));
    assert_eq!(places(&state).1, ["s2"]);
    let left = |i: usize| state["spaces"][i]["left_at"].as_u64().unwrap();
    assert!(
        left(1) > 0,
        "the space you left, for the search to start on"
    );
    assert!(left(1) > left(2));
}

#[test]
fn watch_keeps_what_it_knew_when_hyprland_cant_be_read() {
    let env = Env::new();
    env.add_window("s1:1");
    env.add_window("s2:1");
    env.set_active("s1:1");
    let mut watch = Watch::start(&env);
    watch.joined(&env);
    let _ = watch.settled(Duration::from_millis(400));

    env.hypr.lock().unwrap().garbled = true;
    env.set_active("s2:1");
    env.event("workspacev2>>-1,s2:1");
    let quiet = watch.lines.recv_timeout(Duration::from_millis(400));
    assert!(quiet.is_err(), "{quiet:?}");
    assert!(watch.child.try_wait().unwrap().is_none(), "and goes on");

    // The slow round catches up without another event.
    env.hypr.lock().unwrap().garbled = false;
    let state = watch.next_state(Duration::from_secs(4));
    assert_eq!(places(&state).1, ["s2"]);
}

#[test]
fn watch_shows_each_monitors_tabs() {
    let env = Env::new();
    let (ren, notes) = (env.dir("ren"), env.dir("notes"));
    env.add_terminal("s1:1", &ren);
    let agent = env.add_terminal("s1:3", &notes);
    env.add_window("s1:12");
    env.add_window("s2:1");
    env.add_window("2");
    env.set_active("s1:3");
    env.plug_in("s1:12");
    let class = |address: u32, class: &str| {
        let mut hypr = env.hypr.lock().unwrap();
        hypr.classes.insert(address, class.into());
    };
    class(3, "org.mozilla.firefox");
    env.ok(&["tab", "rename", "s1:1", "server"]);

    let tabs = |state: &Value, monitor: usize| -> Vec<Value> {
        let tabs = state["monitors"][monitor]["tabs"].as_array().unwrap();
        tabs.iter()
            .map(|t| {
                json!([
                    t["id"],
                    t["slot"],
                    t["label"],
                    t["named"],
                    t["windows"],
                    t["active"]
                ])
            })
            .collect()
    };
    let watch = Watch::start(&env);
    let state = watch.settled(Duration::from_millis(400));
    assert_eq!(state["version"], 2);
    assert_eq!(state["focused"], "eDP-1");
    assert_eq!(state["monitors"][0]["space"], "s1");
    assert_eq!(state["monitors"][0]["tab"], "s1:3");
    assert_eq!(state["monitors"][0]["tiled"], true);
    assert_eq!(
        tabs(&state, 0),
        [
            json!(["s1:1", 1, "server", true, 1, false]),
            json!(["s1:3", 3, "notes", false, 1, true]),
        ]
    );
    assert_eq!(state["monitors"][1]["name"], "DP-1");
    assert_eq!(
        tabs(&state, 1),
        [json!(["s1:12", 2, "Firefox", false, 1, true])],
        "another monitor's are its own"
    );

    env.agent_is(&agent, "waiting");
    let state = watch.settled(Duration::from_millis(600));
    let shown: Vec<_> = state["monitors"][0]["tabs"]
        .as_array()
        .unwrap()
        .iter()
        .collect();
    assert_eq!(shown[0]["status"], Value::Null);
    assert_eq!(shown[1]["status"], "waiting");
    assert_eq!(state["spaces"][1]["status"], "waiting");

    // A new tab is empty until something opens on it.
    watch.joined(&env);
    env.set_active("s1:4");
    env.event("workspacev2>>-1,s1:4");
    let state = watch.settled(Duration::from_millis(400));
    assert_eq!(tabs(&state, 0)[2], json!(["s1:4", 4, "", false, 0, true]));
    assert_eq!(state["monitors"][0]["tiled"], false);

    // `home`'s are numbers until named.
    env.set_active("2");
    env.event("workspacev2>>2,2");
    let state = watch.settled(Duration::from_millis(400));
    assert_eq!(state["monitors"][0]["space"], "home");
    assert_eq!(tabs(&state, 0)[1], json!(["home:2", 2, "", false, 1, true]));

    // Unplugged, its tabs come after the ones left.
    env.set_active("s1:3");
    env.unplug();
    env.event("monitorremoved>>DP-1");
    let state = watch.settled(Duration::from_millis(400));
    assert_eq!(state["monitors"].as_array().unwrap().len(), 1);
    let keys: Vec<Value> = tabs(&state, 0)
        .iter()
        .map(|t| json!([t[0], t[1]]))
        .filter(|t| t[0] != "s1:4")
        .collect();
    assert_eq!(
        keys,
        [json!(["s1:1", 1]), json!(["s1:12", 2]), json!(["s1:3", 3])]
    );
}

#[test]
fn stepping_twice_at_once_goes_two_spaces_on() {
    let env = Env::new();
    for name in ["s1:1", "s2:1", "s3:1", "s4:1"] {
        env.add_window(name);
    }
    env.set_active("s1:1");
    env.hypr.lock().unwrap().slow = Duration::from_millis(30);
    let mut steps: Vec<_> = (0..3)
        .map(|_| env.command(&["next"]).spawn().unwrap())
        .collect();
    for step in &mut steps {
        assert!(step.wait().unwrap().success());
    }
    assert_eq!(env.active(), "s4:1");
}

#[test]
fn watch_ends_with_hyprland() {
    let env = Env::new();
    let mut watch = Watch::start(&env);
    let _ = watch.next(std::time::Duration::from_secs(2));
    watch.joined(&env);
    env.end_events();
    for _ in 0..100 {
        if let Some(status) = watch.child.try_wait().unwrap() {
            assert!(
                !status.success(),
                "it ends with an error, to be started again"
            );
            return;
        }
        thread::sleep(std::time::Duration::from_millis(20));
    }
    panic!("space watch kept running without Hyprland");
}

#[test]
fn new_without_exec_rules_goes_there_and_then_opens_the_terminal() {
    let env = Env::new();
    env.hypr.lock().unwrap().exec_rules = false;
    env.ok(&["new"]);
    assert_eq!(env.active(), "s1:1");
    assert_eq!(env.launched(1), [env.dir("").display().to_string()]);
}

#[test]
fn each_monitor_has_its_own_tabs() {
    let env = Env::new();
    env.add_window("s1:1");
    env.add_window("s1:2");
    env.add_window("s1:11");
    env.set_active("s1:2");
    env.plug_in("s1:11");

    // Next and previous keep to the monitor's own.
    env.ok(&["tab", "next"]);
    assert_eq!(env.active(), "s1:1");

    // On the second monitor, its tab 2 is s1:12, and a new one comes after.
    env.hypr.lock().unwrap().go("s1:11".into());
    env.ok(&["tab", "go", "2"]);
    assert_eq!(env.active(), "s1:12");
    assert_eq!(env.elsewhere(), "s1:1");
    env.ok(&["tab", "go", "1"]);
    env.ok(&["tab", "new"]);
    assert_eq!(env.active(), "s1:12");
    env.ok(&["window", "tab", "3"]);
    assert_eq!(env.windows().last().unwrap(), "s1:13");

    // A tab by its workspace is the one, wherever you are.
    env.ok(&["tab", "go", "s1:2"]);
    assert_eq!(env.active(), "s1:2");
    env.ok(&["tab", "rename", "s1:13", "logs"]);
    assert_eq!(env.tab_names(1), json!({ "s1:13": "logs" }));
    let err = env.fails(&["tab", "go", "s1:9"]);
    assert!(err.contains("there's no tab s1:9"), "{err}");
}

#[test]
fn a_space_opens_where_you_are_on_the_monitor_you_are_on() {
    let env = Env::new();
    env.add_window("s1:2");
    env.add_window("s1:12");
    env.add_window("s1:13");
    env.add_window("s2:1");
    env.set_active("s1:2");
    env.plug_in("s1:12");

    // Left from the second monitor, gone back to from the first: where you
    // were on the first.
    env.hypr.lock().unwrap().go("s1:12".into());
    env.ok(&["go", "s2"]);
    assert_eq!(env.active(), "s2:11", "nothing there yet, on this monitor");
    env.hypr.lock().unwrap().go("s2:1".into());
    env.ok(&["go", "s1"]);
    assert_eq!(env.active(), "s1:2");

    // Back from the second, the tab it was left on.
    env.hypr.lock().unwrap().go("s2:11".into());
    env.ok(&["go", "s1"]);
    assert!(env.active().starts_with("s1:1"), "{}", env.active());
    assert_ne!(env.active(), "s1:1");
}

#[test]
fn a_new_space_and_a_new_tab_open_on_this_monitor() {
    let env = Env::new();
    env.add_window("1");
    env.add_window("11");
    env.set_active("11");
    env.hypr.lock().unwrap().elsewhere = Some("1".into());
    env.plug_in("1");
    env.ok(&["new", env.dir("ren").to_str().unwrap()]);
    assert_eq!(env.active(), "s1:11");

    // An empty tab, as the other monitor has, takes the new one's terminal.
    env.hypr.lock().unwrap().go("s1:1".into());
    env.ok(&["tab", "new"]);
    assert_eq!(env.active(), "s1:1");
    assert_eq!(env.windows().last().unwrap(), "s1:1");
    env.ok(&["tab", "new"]);
    assert_eq!(env.active(), "s1:2");
}

#[test]
fn a_tab_sent_to_another_space_stays_on_its_monitor() {
    let env = Env::new();
    env.add_window("s1:1");
    env.add_window("s1:12");
    env.add_window("s2:1");
    env.set_active("s1:1");
    env.plug_in("s1:12");

    assert_eq!(
        env.ok(&["tab", "send", "s1:12", "s2"]),
        "Moved tab 2 to 's2'\n"
    );
    assert_eq!(env.active(), "s2:11", "the first of that monitor's");
    assert_eq!(env.windows(), ["s1:1", "s2:11", "s2:1"]);
    let synced = env.hypr.lock().unwrap().evaluated.clone();
    assert!(synced.last().unwrap().contains("spaces.internal.sync()"));

    // Reordered among its own monitor's.
    env.add_window("s2:12");
    env.ok(&["tab", "reorder", "s2:12", "1"]);
    assert_eq!(env.windows(), ["s1:1", "s2:12", "s2:1", "s2:11"]);
}

#[test]
fn an_unplugged_monitors_tabs_are_numbered_among_the_ones_left() {
    let env = Env::new();
    env.add_window("s1:1");
    env.add_window("s1:2");
    env.add_window("s1:11");
    env.add_window("s1:11");
    env.set_active("s1:2");
    env.unplug();
    env.ok(&["tab", "rename", "s1:11", "test"]);
    assert_eq!(
        env.tab_slots(),
        json!([["s1:1", 1], ["s1:2", 2], ["s1:11", 3]])
    );

    // By its number, or stepping to it as they show.
    env.ok(&["tab", "go", "3"]);
    assert_eq!(env.active(), "s1:11");
    env.ok(&["tab", "next"]);
    assert_eq!(env.active(), "s1:1");
    env.ok(&["tab", "prev"]);
    assert_eq!(env.active(), "s1:11");

    // A window to it, and from it; a new tab leaves it its number.
    env.ok(&["window", "tab", "2"]);
    assert_eq!(env.active(), "s1:2");
    env.ok(&["window", "tab", "3"]);
    assert_eq!(env.active(), "s1:11");
    env.ok(&["tab", "new"]);
    assert_eq!(env.active(), "s1:4");
    assert_eq!(env.tab_slots()[2], json!(["s1:11", 3]));

    // Where you left the space is still there.
    env.ok(&["tab", "go", "3"]);
    env.ok(&["go", "home"]);
    env.ok(&["go", "s1"]);
    assert_eq!(env.active(), "s1:11");

    // Back, it's the other monitor's tab 1 again, with the name it had.
    env.plug_in("s1:11");
    assert!(
        env.tab_slots()
            .as_array()
            .unwrap()
            .contains(&json!(["s1:11", 1]))
    );
    assert_eq!(env.tab_names(1), json!({ "s1:11": "test" }));
}

#[test]
fn an_unplugged_monitors_tab_put_somewhere_by_hand_stays() {
    let env = Env::new();
    env.add_window("s1:1");
    env.add_window("s1:2");
    env.add_window("s1:11");
    env.set_active("s1:2");
    env.unplug();
    env.ok(&["tab", "rename", "s1:11", "test"]);

    assert_eq!(
        env.ok(&["tab", "reorder", "s1:11", "1"]),
        "Moved tab 3 to 1\n"
    );
    assert_eq!(env.windows(), ["s1:2", "s1:3", "s1:1"]);
    assert_eq!(env.active(), "s1:3", "with you on the tab you were on");
    assert_eq!(
        env.tab_slots(),
        json!([["s1:1", 1], ["s1:2", 2], ["s1:3", 3]])
    );
    assert_eq!(env.tab_names(1), json!({ "s1:1": "test" }));
}

#[test]
fn the_plugin_has_the_same_version_as_space() {
    let manifest: Value =
        serde_json::from_str(include_str!("../manifest.json")).expect("manifest.json");
    assert_eq!(manifest["version"], env!("CARGO_PKG_VERSION"));
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    for file in manifest["entryPoints"].as_object().unwrap().values() {
        assert!(root.join(file.as_str().unwrap()).is_file(), "{file}");
    }
}

/// A stand-in `space-rex` to pack into a release beside `space`.
fn fake_space_rex(dir: &Path, says: &str) -> PathBuf {
    let path = dir.join("rex/space-rex");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, format!("#!/bin/sh\necho '{says}'\n")).unwrap();
    fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    path
}

/// A `systemctl` in `stubs` that notes in `log` what it was asked for, so the
/// scripts never reach your own session; `space-rex.service` runs if `active`.
fn stub_systemctl(stubs: &Path, log: &Path, active: bool) {
    let path = stubs.join("systemctl");
    fs::create_dir_all(stubs).unwrap();
    let running = if active { "exit 0" } else { "exit 3" };
    fs::write(
        &path,
        format!(
            "#!/bin/bash\n[[ $2 == is-active ]] && {running}\necho \"${{0##*/}} $*\" >>'{}'\n",
            log.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
}

#[test]
fn install_takes_the_release_of_the_plugins_version() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let version = env!("CARGO_PKG_VERSION");
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let installed = home.join(".local/bin/space");
    let rex = home.join(".local/bin/space-rex");
    let unit = home.join(".local/share/systemd/user/space-rex.service");
    let release = tmp.path().join(format!("v{version}"));
    let arch = std::env::consts::ARCH;
    let stubs = tmp.path().join("stubs");
    let log = tmp.path().join("log");
    stub_systemctl(&stubs, &log, false);
    let install = || {
        Command::new(root.join("install.sh"))
            .env("HOME", &home)
            .env_remove("XDG_STATE_HOME")
            .env_remove("XDG_DATA_HOME")
            .env(
                "PATH",
                format!("{}:{}", stubs.display(), std::env::var("PATH").unwrap()),
            )
            .env(
                "SPACES_RELEASES",
                format!("file://{}", tmp.path().display()),
            )
            .output()
            .unwrap()
    };

    let missing = install();
    assert!(!missing.status.success());
    let said = String::from_utf8_lossy(&missing.stderr).into_owned();
    assert!(said.contains("is version"), "{said}");
    assert!(!installed.exists());

    // An older release archive without `space-rex` still installs `space`.
    let archive = release.join(format!("space-{version}-{arch}-linux.tar.gz"));
    let old_stage = tmp.path().join("old-stage");
    fs::create_dir_all(&release).unwrap();
    fs::create_dir_all(&old_stage).unwrap();
    fs::copy(env!("CARGO_BIN_EXE_space"), old_stage.join("space")).unwrap();
    let tar = Command::new("tar")
        .args(["-czf", archive.to_str().unwrap(), "-C"])
        .arg(&old_stage)
        .arg("space")
        .output()
        .unwrap();
    assert!(tar.status.success(), "{tar:?}");
    let sum = Command::new("sha256sum")
        .arg(archive.file_name().unwrap())
        .current_dir(&release)
        .output()
        .unwrap();
    assert!(sum.status.success(), "{sum:?}");
    fs::write(
        release.join(format!("space-{version}-{arch}-linux.tar.gz.sha256")),
        &sum.stdout,
    )
    .unwrap();
    let old_done = install();
    assert!(old_done.status.success(), "{old_done:?}");
    assert!(installed.exists() && !rex.exists() && !unit.exists());

    let package = Command::new(root.join("scripts/package.sh"))
        .arg(env!("CARGO_BIN_EXE_space"))
        .arg(fake_space_rex(tmp.path(), "space-rex"))
        .arg(arch)
        .arg(&release)
        .output()
        .unwrap();
    assert!(package.status.success(), "{package:?}");
    for again in [false, true] {
        let done = install();
        assert!(done.status.success(), "{again}: {done:?}");
        let space = Command::new(&installed).arg("--version").output().unwrap();
        assert_eq!(
            String::from_utf8_lossy(&space.stdout),
            format!("space {version}\n")
        );
    }
    // `space-rex` comes with it, and its unit, which nothing turns on.
    assert!(fs::read_to_string(&rex).unwrap().contains("space-rex"));
    let service = fs::read_to_string(&unit).unwrap();
    assert!(
        service.contains("ExecStart=%h/.local/bin/space-rex daemon"),
        "{service}"
    );
    assert_eq!(fs::read_to_string(&log).unwrap_or_default(), "");

    // Not what was released: the one there stays.
    let archive = release.join(format!("space-{version}-{arch}-linux.tar.gz"));
    fs::write(&archive, "something else").unwrap();
    let before = fs::read(&installed).unwrap();
    assert!(!install().status.success());
    assert!(fs::read(&installed).unwrap() == before);

    // Nor does it replace another program of that name.
    fs::write(&installed, "#!/bin/sh\n").unwrap();
    let said = String::from_utf8_lossy(&install().stderr).into_owned();
    assert!(said.contains("is another program"), "{said}");
}

#[test]
fn install_update_replaces_only_its_own_outdated_binary() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let version = env!("CARGO_PKG_VERSION");
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let installed = home.join(".local/bin/space");
    let plugin = tmp.path().join("plugin");
    let arch = std::env::consts::ARCH;
    fs::create_dir_all(&plugin).unwrap();
    fs::copy(root.join("install.sh"), plugin.join("install.sh")).unwrap();
    let set_manifest = |ver: &str| {
        let text = format!("{{\n  \"version\": \"{ver}\",\n  \"id\": \"com.t4t5.spaces\"\n}}\n");
        fs::write(plugin.join("manifest.json"), text).unwrap();
    };
    let pack = |ver: &str, bin: &Path| {
        let rex = fake_space_rex(
            &tmp.path().join(format!("rex-{ver}")),
            &format!("space-rex {ver}"),
        );
        let release = tmp.path().join(format!("v{ver}"));
        let stage = tmp.path().join(format!("stage-{ver}"));
        fs::create_dir_all(&stage).unwrap();
        fs::copy(root.join("LICENSE"), stage.join("LICENSE")).unwrap();
        fs::create_dir_all(stage.join("assets/sounds")).unwrap();
        fs::copy(
            root.join("assets/sounds/LICENSE"),
            stage.join("assets/sounds/LICENSE"),
        )
        .unwrap();
        fs::create_dir_all(stage.join("scripts")).unwrap();
        fs::copy(
            root.join("scripts/package.sh"),
            stage.join("scripts/package.sh"),
        )
        .unwrap();
        fs::create_dir_all(stage.join("sessions/rex/systemd")).unwrap();
        fs::copy(
            root.join("sessions/rex/systemd/space-rex.service"),
            stage.join("sessions/rex/systemd/space-rex.service"),
        )
        .unwrap();
        fs::write(
            stage.join("manifest.json"),
            format!("{{\n  \"version\": \"{ver}\",\n  \"id\": \"com.t4t5.spaces\"\n}}\n"),
        )
        .unwrap();
        let out = Command::new("bash")
            .arg(stage.join("scripts/package.sh"))
            .arg(bin)
            .arg(&rex)
            .arg(arch)
            .arg(&release)
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
    };
    let rex = home.join(".local/bin/space-rex");
    let stubs = tmp.path().join("stubs");
    let log = tmp.path().join("log");
    // As if you had turned the daemon on.
    stub_systemctl(&stubs, &log, true);
    let run_install = |args: &[&str]| {
        Command::new("bash")
            .arg(plugin.join("install.sh"))
            .args(args)
            .env("HOME", &home)
            .env_remove("XDG_STATE_HOME")
            .env_remove("XDG_DATA_HOME")
            .env(
                "PATH",
                format!(
                    "{}:{}:{}",
                    stubs.display(),
                    home.join(".local/bin").display(),
                    std::env::var("PATH").unwrap()
                ),
            )
            .env(
                "SPACES_RELEASES",
                format!("file://{}", tmp.path().display()),
            )
            .output()
            .unwrap()
    };

    // Unmanaged (never installed by install.sh): `--update` does nothing.
    set_manifest(version);
    let out = run_install(&["--update"]);
    assert!(out.status.success(), "{out:?}");
    assert!(!installed.exists());

    // First install records the marker; `--update` on the same version is a no-op.
    // package.sh names the archive after the binary.
    let old_bin = tmp.path().join("old/space");
    fs::create_dir_all(old_bin.parent().unwrap()).unwrap();
    fs::write(
        &old_bin,
        "#!/bin/sh\n# omarchy-spaces\necho 'space 0.0.1'\n",
    )
    .unwrap();
    pack("0.0.1", &old_bin);
    set_manifest("0.0.1");
    assert!(run_install(&[]).status.success());
    let noop = run_install(&["--update"]);
    assert!(noop.status.success());
    assert!(
        noop.stdout.is_empty(),
        "{}",
        String::from_utf8_lossy(&noop.stdout)
    );

    // Plugin bumps version: `--update` fetches and installs the matching release.
    pack(version, Path::new(env!("CARGO_BIN_EXE_space")));
    set_manifest(version);
    let updated = run_install(&["--update"]);
    assert!(updated.status.success(), "{updated:?}");
    assert!(
        String::from_utf8_lossy(&updated.stdout).contains(&format!("Installed space {version}"))
    );
    let space = Command::new(&installed).arg("--version").output().unwrap();
    assert_eq!(
        String::from_utf8_lossy(&space.stdout),
        format!("space {version}\n")
    );
    // `space-rex` with it, and the daemon you turned on runs the new one.
    let said = fs::read_to_string(&rex).unwrap();
    assert!(said.contains(&format!("space-rex {version}")), "{said}");
    let did = fs::read_to_string(&log).unwrap();
    assert!(
        did.ends_with(
            "systemctl --user daemon-reload\nsystemctl --user restart space-rex.service\n"
        ),
        "{did}"
    );

    // A `space-rex` of your own stays, while `space` still updates.
    fs::write(&rex, "#!/bin/sh\necho 'space-rex mine'\n").unwrap();
    fs::write(&log, "").unwrap();
    set_manifest("0.0.1");
    let updated = run_install(&["--update"]);
    assert!(updated.status.success(), "{updated:?}");
    assert!(String::from_utf8_lossy(&updated.stdout).contains("Installed space 0.0.1"));
    assert!(fs::read_to_string(&rex).unwrap().contains("mine"));
    assert_eq!(fs::read_to_string(&log).unwrap(), "");

    // User replaces `~/.local/bin/space` with a local/source build: `--update` leaves it alone.
    fs::write(
        &installed,
        "#!/bin/sh\n# omarchy-spaces custom build\necho 'space 0.0.9'\n",
    )
    .unwrap();
    set_manifest("0.0.1");
    let skipped = run_install(&["--update"]);
    assert!(skipped.status.success());
    assert!(skipped.stdout.is_empty());
    let kept = fs::read_to_string(&installed).unwrap();
    assert!(kept.contains("custom build"), "{kept}");
}

#[test]
fn install_setup_replaces_omarchys_menu_and_workspaces_once() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let version = env!("CARGO_PKG_VERSION");
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let installed = home.join(".local/bin/space");
    let link = home.join(".config/hypr/omarchy-spaces.lua");
    let claude_skill = home.join(".claude/skills/omarchy-spaces");
    let gemini_skill = home.join(".gemini/config/skills/omarchy-spaces");
    let agents_skill = home.join(".agents/skills/omarchy-spaces");
    let replaced = home.join(".local/state/omarchy-spaces/bar");
    let plugin = tmp.path().join("plugin");
    fs::create_dir_all(plugin.join("hypr")).unwrap();
    fs::create_dir_all(plugin.join("skills/omarchy-spaces")).unwrap();
    for file in [
        "install.sh",
        "uninstall.sh",
        "manifest.json",
        "hypr/omarchy-spaces.lua",
        "skills/omarchy-spaces/SKILL.md",
    ] {
        fs::copy(root.join(file), plugin.join(file)).unwrap();
    }

    // Omarchy's commands, which note what they were asked for.
    let stubs = tmp.path().join("stubs");
    let log = tmp.path().join("log");
    fs::create_dir_all(&stubs).unwrap();
    let stub = |name: &str, body: &str| {
        let path = stubs.join(name);
        fs::write(&path, format!("#!/bin/bash\n{body}\n")).unwrap();
        fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    };
    let note = format!("echo \"${{0##*/}} $*\" >>'{}'", log.display());
    stub("omarchy", &note);
    stub_systemctl(&stubs, &log, false);
    stub("omarchy-notification-send", &note);
    stub("hyprctl", &note);
    stub(
        "omarchy-shell",
        &format!("cat '{}/'$2.json", tmp.path().display()),
    );
    let shell = |left: &[&str], workspaces: bool, spaces: bool| {
        let left: Vec<Value> = left.iter().map(|id| json!({ "id": id })).collect();
        let config = json!({ "bar": { "layout": { "left": left } } });
        fs::write(tmp.path().join("listShellConfig.json"), config.to_string()).unwrap();
        let plugins = json!([
            { "id": "com.t4t5.spaces", "enabled": spaces },
            { "id": "omarchy.menu", "enabled": false },
            { "id": "omarchy.workspaces", "enabled": workspaces },
        ]);
        fs::write(tmp.path().join("listPlugins.json"), plugins.to_string()).unwrap();
    };
    let run = |dir: &Path, args: &[&str]| {
        fs::write(&log, "").unwrap();
        let out = Command::new("bash")
            .arg(dir.join("install.sh"))
            .args(args)
            .env("HOME", &home)
            .env_remove("XDG_STATE_HOME")
            .env_remove("XDG_DATA_HOME")
            .env("PATH", format!("{}:/usr/bin:/bin", stubs.display()))
            .env(
                "SPACES_RELEASES",
                format!("file://{}", tmp.path().display()),
            )
            .output()
            .unwrap();
        (out, fs::read_to_string(&log).unwrap())
    };
    shell(&["omarchy.workspaces", "com.t4t5.spaces"], true, true);

    // Nothing in a clone someone works in.
    let clone = tmp.path().join("clone");
    std::os::unix::fs::symlink(&plugin, &clone).unwrap();
    let (out, did) = run(&clone, &["--setup"]);
    assert!(out.status.success(), "{out:?}");
    assert_eq!(did, "");
    assert!(!home.exists());

    // Offline: the keys and skills for present agents have what they load, but the bar isn't brought up.
    fs::create_dir_all(home.join(".claude")).unwrap();
    fs::create_dir_all(home.join(".gemini/config")).unwrap();
    let (out, did) = run(&plugin, &["--setup"]);
    assert!(!out.status.success());
    assert!(did.contains("Couldn't install"), "{did}");
    assert!(!did.contains("omarchy plugin"), "{did}");
    assert!(did.contains("hyprctl reload"), "{did}");
    assert_eq!(
        fs::read_link(&link).unwrap(),
        plugin.join("hypr/omarchy-spaces.lua")
    );
    assert_eq!(
        fs::read_link(&claude_skill).unwrap(),
        plugin.join("skills/omarchy-spaces")
    );
    assert_eq!(
        fs::read_link(&gemini_skill).unwrap(),
        plugin.join("skills/omarchy-spaces")
    );
    assert!(!agents_skill.exists(), "doesn't create absent agent dirs");

    let package = Command::new(root.join("scripts/package.sh"))
        .arg(env!("CARGO_BIN_EXE_space"))
        .arg(fake_space_rex(tmp.path(), "space-rex"))
        .arg(std::env::consts::ARCH)
        .arg(tmp.path().join(format!("v{version}")))
        .output()
        .unwrap();
    assert!(package.status.success(), "{package:?}");
    let (out, did) = run(&plugin, &["--setup"]);
    assert!(out.status.success(), "{out:?}");
    assert!(String::from_utf8_lossy(&out.stdout).starts_with("Installed space "));
    assert!(installed.exists());
    assert_eq!(
        did,
        "omarchy plugin enable com.t4t5.spaces --section left --index 0\n\
         omarchy plugin disable omarchy.menu\n\
         omarchy plugin disable omarchy.workspaces\n"
    );
    assert_eq!(fs::read_to_string(&replaced).unwrap(), "replace\n");

    // Only once, and it installs only once: putting the workspaces back later
    // keeps them.
    let (out, did) = run(&plugin, &["--setup"]);
    assert!(out.stdout.is_empty(), "{out:?}");
    assert_eq!(did, "");

    // Not with the tabs elsewhere on the bar, or nothing to replace.
    fs::remove_file(&replaced).unwrap();
    shell(&["omarchy.workspaces"], true, true);
    assert_eq!(run(&plugin, &["--setup"]).1, "");
    shell(&["com.t4t5.spaces"], false, true);
    assert_eq!(run(&plugin, &["--setup"]).1, "");
    assert!(!replaced.exists());

    // There's no asking, and nothing else to pass.
    shell(&["omarchy.workspaces", "com.t4t5.spaces"], true, true);
    let (out, did) = run(&plugin, &["--bar", "replace"]);
    assert!(!out.status.success());
    assert_eq!(did, "");

    // A Hyprland file or skill that's the user's own stays.
    fs::remove_file(&link).unwrap();
    fs::write(&link, "-- mine\n").unwrap();
    fs::remove_file(&claude_skill).unwrap();
    fs::create_dir_all(&claude_skill).unwrap();
    fs::write(claude_skill.join("SKILL.md"), "mine\n").unwrap();
    assert!(run(&plugin, &["--setup"]).0.status.success());
    assert_eq!(fs::read_to_string(&link).unwrap(), "-- mine\n");
    assert!(!claude_skill.is_symlink());
    assert_eq!(
        fs::read_to_string(claude_skill.join("SKILL.md")).unwrap(),
        "mine\n"
    );
}

#[test]
fn uninstall_undoes_the_setup_once_the_plugin_is_gone() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let plugin = home.join(".config/omarchy/plugins/com.t4t5.spaces");
    let link = home.join(".config/hypr/omarchy-spaces.lua");
    let skill_link = home.join(".claude/skills/omarchy-spaces");
    let config = home.join(".config/omarchy/shell.json");
    let state = home.join(".local/state/omarchy-spaces");
    let space = home.join(".local/bin/space");
    let rex = home.join(".local/bin/space-rex");
    let unit = home.join(".local/share/systemd/user/space-rex.service");
    let mine = home.join(".config/omarchy-spaces/config.toml");
    for dir in [&link, &skill_link, &config, &space, &unit, &mine] {
        fs::create_dir_all(dir.parent().unwrap()).unwrap();
    }
    fs::create_dir_all(&state).unwrap();
    fs::write(&mine, "").unwrap();

    let stubs = tmp.path().join("stubs");
    let log = tmp.path().join("log");
    fs::create_dir_all(&stubs).unwrap();
    let stub = |name: &str, body: &str| {
        let path = stubs.join(name);
        let note = format!("echo \"${{0##*/}} $*\" >>'{}'", log.display());
        fs::write(&path, format!("#!/bin/bash\n{note}\n{body}\n")).unwrap();
        fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    };
    stub("omarchy", "");
    // The daemon runs from the unit install.sh put there.
    stub(
        "systemctl",
        &format!("[[ $2 == show ]] && echo '{}'", unit.display()),
    );
    let clients = json!([
        { "address": "0x1", "workspace": { "name": "s1:2" } },
        { "address": "0x2", "workspace": { "name": "3" } },
        { "address": "0x3", "workspace": { "name": "special:s1:2" } },
        { "address": "0x4", "workspace": { "name": "s12:11" } },
    ]);
    stub(
        "hyprctl",
        &format!(
            "case $1 in clients) echo '{clients}' ;; activeworkspace) echo '{{\"name\":\"s1:2\"}}' ;; esac"
        ),
    );

    let built = "#!/bin/sh\n# omarchy-spaces\n";
    let set_up = || {
        fs::create_dir_all(plugin.join("hypr")).unwrap();
        fs::create_dir_all(plugin.join("skills/omarchy-spaces")).unwrap();
        fs::create_dir_all(&state).unwrap();
        fs::copy(root.join("uninstall.sh"), state.join("uninstall.sh")).unwrap();
        let _ = fs::remove_file(&link);
        std::os::unix::fs::symlink(plugin.join("hypr/omarchy-spaces.lua"), &link).unwrap();
        let _ = fs::remove_file(&skill_link);
        std::os::unix::fs::symlink(plugin.join("skills/omarchy-spaces"), &skill_link).unwrap();
        fs::write(&space, built).unwrap();
        let sum = Command::new("sha256sum").arg(&space).output().unwrap();
        let sum = String::from_utf8(sum.stdout).unwrap();
        let sum = sum.split_whitespace().next().unwrap();
        fs::write(state.join("installed"), format!("{sum}\n")).unwrap();
        fs::write(&rex, "#!/bin/sh\necho space-rex\n").unwrap();
        let sum = Command::new("sha256sum").arg(&rex).output().unwrap();
        let sum = String::from_utf8(sum.stdout).unwrap();
        let sum = sum.split_whitespace().next().unwrap();
        fs::write(state.join("installed-rex"), format!("{sum}\n")).unwrap();
        fs::write(&unit, "[Service]\n").unwrap();
        fs::write(state.join("bar"), "replace\n").unwrap();
    };
    let run = || {
        fs::write(&log, "").unwrap();
        let out = Command::new("bash")
            .arg(state.join("uninstall.sh"))
            .env("HOME", &home)
            .env_remove("XDG_STATE_HOME")
            .env_remove("XDG_DATA_HOME")
            .env("SPACES_TRIES", "1")
            .env("PATH", format!("{}:/usr/bin:/bin", stubs.display()))
            .output()
            .unwrap();
        assert!(out.stderr.is_empty(), "{out:?}");
        fs::read_to_string(&log).unwrap()
    };
    let put_back = "omarchy bar put omarchy.menu --section left --index 0\n\
                    omarchy bar put omarchy.workspaces --after omarchy.menu\n";

    // The shell restarting, or its config not to be read, changes nothing.
    set_up();
    for text in [
        r#"{"bar":{"layout":{"left":[{"id":"com.t4t5.spaces"}]}}}"#,
        "{",
        "",
    ] {
        fs::write(&config, text).unwrap();
        assert_eq!(run(), "", "{text}");
    }
    fs::remove_file(&config).unwrap();
    assert_eq!(run(), "");

    // Turned off, it only puts the bar back, once.
    fs::write(&config, r#"{"bar":{"layout":{"left":[]}}}"#).unwrap();
    assert_eq!(run(), put_back);
    assert_eq!(run(), "");
    assert!(link.is_symlink() && space.exists() && state.exists());

    // Removed, it undoes all of it.
    set_up();
    fs::remove_dir_all(&plugin).unwrap();
    let did = run();
    let moved = |address: &str, key: &str| {
        format!(
            "hyprctl dispatch hl.dsp.window.move({{ workspace = \"{key}\", follow = false, window = \"address:{address}\" }})\n"
        )
    };
    assert!(did.contains(&moved("0x1", "2")), "{did}");
    assert!(did.contains(&moved("0x4", "11")), "{did}");
    assert_eq!(did.matches("window.move").count(), 2, "{did}");
    assert!(did.contains("hl.dsp.focus({ workspace = \"2\" })"), "{did}");
    assert!(did.ends_with(put_back), "{did}");
    assert!(!link.is_symlink() && !skill_link.is_symlink() && !space.exists() && !state.exists());
    assert!(mine.exists());
    assert!(
        did.contains("systemctl --user disable --now space-rex.service"),
        "{did}"
    );
    assert!(!rex.exists() && !unit.exists());

    // But not what it didn't make, nor a bar that kept Omarchy's.
    set_up();
    fs::remove_dir_all(&plugin).unwrap();
    fs::remove_file(&link).unwrap();
    fs::write(&link, "-- mine\n").unwrap();
    fs::write(&space, "#!/bin/sh\n# omarchy-spaces, built here\n").unwrap();
    fs::write(&rex, "#!/bin/sh\n# built here\n").unwrap();
    fs::remove_file(state.join("bar")).unwrap();
    let did = run();
    assert!(!did.contains("omarchy bar"), "{did}");
    assert!(link.exists() && space.exists() && rex.exists() && !state.exists());
}

#[test]
fn the_keys_run_commands_there_are() {
    let lua = include_str!("../hypr/omarchy-spaces.lua");
    let env = Env::new();
    let commands: Vec<&str> = lua
        .split("run(\"")
        .skip(1)
        .filter_map(|rest| rest.split_once('"'))
        .map(|(command, _)| command)
        .collect();
    assert!(commands.contains(&"tab new"), "{commands:?}");
    for command in commands {
        let mut args: Vec<&str> = command.split(' ').collect();
        args.push("--help");
        env.ok(&args);
    }
    env.ok(&["window", "send", "--silent", "--help"]);
}

#[test]
fn caller_context_resolves_live_window_and_falls_back_to_env() {
    let env = Env::new();
    let (alpha, beta) = (env.dir("alpha"), env.dir("beta"));
    let w1 = env.add_terminal("s1:1", &alpha);
    let _w2 = env.add_terminal("s2:1", &beta);
    env.set_active("s2:1");

    // Without caller ancestry or SPACE_ID, `current` falls back to the focused space.
    assert_eq!(env.ok(&["current"]).trim(), "s2");
    let focused: Value = serde_json::from_str(&env.ok(&["current", "--json"])).unwrap();
    assert_eq!(focused["version"], 1);
    assert_eq!(focused["space"], "s2");
    assert_eq!(focused["tab"], "s2:1");
    assert_eq!(focused["source"], "focused");
    assert_eq!(focused["focused"]["space"], "s2");

    // SPACE_ID fallback works for live spaces and ignores closed/bogus IDs.
    let out = env
        .command(&["current", "--json"])
        .env("SPACE_ID", "s1")
        .output()
        .unwrap();
    assert!(out.status.success());
    let from_env: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(from_env["space"], "s1");
    assert_eq!(from_env["tab"], Value::Null);
    assert_eq!(from_env["source"], "env");
    assert_eq!(from_env["focused"]["space"], "s2");

    // From inside s1 with no window to tell its tab by, a tab command needs
    // the tab's id, rather than acting on the tab you're looking at in s2.
    for args in [
        &["tab", "close"][..],
        &["tab", "rename", "oops"],
        &["tab", "send", "home"],
    ] {
        let out = env.command(args).env("SPACE_ID", "s1").output().unwrap();
        assert!(!out.status.success(), "space {args:?} should have failed");
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("can't tell which tab of s1"),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    let list: Value = serde_json::from_str(&env.ok(&["ls", "--json"])).unwrap();
    let s2 = &list["spaces"].as_array().unwrap()[2];
    assert_eq!(s2["id"], json!("s2"));
    assert_eq!(s2["windows"].as_array().unwrap().len(), 1);
    assert_eq!(s2["tabs"][0]["named"], false);
    assert_eq!(env.active(), "s2:1");

    let stale = env
        .command(&["current", "--json"])
        .env("SPACE_ID", "s99")
        .output()
        .unwrap();
    let from_stale: Value = serde_json::from_slice(&stale.stdout).unwrap();
    assert_eq!(from_stale["space"], "s2");
    assert_eq!(from_stale["source"], "focused");

    // Live `/proc` window match: register our own test runner PID on `w1` (s1:1)
    // while focus stays on s2:1. Every child `space` command inherits us as parent.
    env.set_pid(&w1, std::process::id());
    assert_eq!(env.ok(&["current"]).trim(), "s1");
    let live: Value = serde_json::from_str(&env.ok(&["current", "--json"])).unwrap();
    assert_eq!(live["space"], "s1");
    assert_eq!(live["tab"], "s1:1");
    assert_eq!(live["window"], w1);
    assert_eq!(live["source"], "window");
    assert_eq!(live["focused"]["space"], "s2");
    assert_eq!(live["focused"]["tab"], "s2:1");

    // Bare mutations act on caller's space/tab (s1), not focused (s2)!
    env.ok(&["rename", "AlphaBg"]);
    env.ok(&["meta", "set", "branch", "feat/bg"]);
    env.ok(&["tab", "rename", "agent"]);
    let created_tab: Value =
        serde_json::from_str(&env.ok(&["tab", "new", "--silent", "--json"])).unwrap();
    assert_eq!(created_tab["space"], "s1");
    assert_eq!(created_tab["id"], "s1:2");
    assert_eq!(env.active(), "s2:1", "focus never left s2");

    let list: Value = serde_json::from_str(&env.ok(&["ls", "--json"])).unwrap();
    let spaces = list["spaces"].as_array().unwrap();
    let s1 = spaces.iter().find(|s| s["id"] == "s1").unwrap();
    let s2 = spaces.iter().find(|s| s["id"] == "s2").unwrap();
    assert_eq!(s1["label"], "AlphaBg");
    assert_eq!(s1["meta"]["branch"], "feat/bg");
    assert_eq!(s1["tabs"][0]["label"], "agent");
    assert_eq!(s2["label"], "beta");

    // Moving the window to s2 updates caller context immediately (never stale).
    env.move_window(&w1, "s2:2");
    let moved: Value = serde_json::from_str(&env.ok(&["current", "--json"])).unwrap();
    assert_eq!(moved["space"], "s2");
    assert_eq!(moved["tab"], "s2:2");
    assert_eq!(moved["source"], "window");
}

#[test]
fn new_and_tab_new_support_silent_json_and_space_targeting() {
    let env = Env::new();
    let (one, two, extra) = (env.dir("one"), env.dir("two"), env.dir("extra"));
    env.add_terminal("s1:1", &one);
    env.set_active("s1:1");

    // Create s2 in the background with a name and JSON output.
    let created: Value = serde_json::from_str(&env.ok(&[
        "new",
        two.to_str().unwrap(),
        "--name",
        "Worker",
        "--silent",
        "--json",
    ]))
    .unwrap();
    assert_eq!(created["version"], 1);
    assert_eq!(created["id"], "s2");
    assert_eq!(created["tab"], "s2:1");
    assert_eq!(created["dir"], two.to_str().unwrap());
    assert!(created["window"].as_str().unwrap().starts_with("0x"));
    assert_eq!(env.active(), "s1:1", "silent new keeps focus on s1");

    // Open a named background tab in s2 from s1, with a custom folder.
    let tab: Value = serde_json::from_str(&env.ok(&[
        "tab",
        "new",
        "--space",
        "Worker",
        "--dir",
        extra.to_str().unwrap(),
        "--name",
        "logs",
        "--silent",
        "--json",
    ]))
    .unwrap();
    assert_eq!(tab["version"], 1);
    assert_eq!(tab["space"], "s2");
    assert_eq!(tab["id"], "s2:2");
    assert_eq!(tab["slot"], 2);
    assert_eq!(tab["dir"], extra.to_str().unwrap());
    assert_eq!(env.active(), "s1:1", "silent tab new keeps focus on s1");

    // Verify launched terminals received SPACE_ID=s2.
    assert_eq!(
        env.launched(2),
        [two.display().to_string(), extra.display().to_string()]
    );
    let space_ids = fs::read_to_string(env.home().join("space_ids")).unwrap();
    assert_eq!(space_ids.lines().collect::<Vec<_>>(), ["s2", "s2"]);

    // Verify s2's name and named tab show up in `space ls --json`.
    let list: Value = serde_json::from_str(&env.ok(&["ls", "--json"])).unwrap();
    let s2 = list["spaces"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["id"] == "s2")
        .unwrap();
    assert_eq!(s2["label"], "Worker");
    let tabs = s2["tabs"].as_array().unwrap();
    assert_eq!(tabs.len(), 2);
    assert_eq!(tabs[1]["label"], "logs");
    assert_eq!(tabs[1]["named"], true);
}

#[test]
fn meta_round_trips_through_ls_and_restore() {
    let env = Env::new();
    let app = env.dir("app");
    env.add_terminal("s1:1", &app);
    env.set_active("s1:1");

    // Meta set (string and --json), get (whole object and single key), rm.
    env.ok(&["meta", "set", "-s", "s1", "branch", "feat/events"]);
    env.ok(&[
        "meta",
        "set",
        "-s",
        "s1",
        "pr",
        r#"{"number":412,"draft":false}"#,
        "--json",
    ]);
    let all: Value = serde_json::from_str(&env.ok(&["meta", "get", "-s", "s1"])).unwrap();
    assert_eq!(all["branch"], "feat/events");
    assert_eq!(all["pr"]["number"], 412);
    let pr: Value = serde_json::from_str(&env.ok(&["meta", "get", "-s", "s1", "pr"])).unwrap();
    assert_eq!(pr["draft"], false);
    assert!(
        env.fails(&["meta", "get", "-s", "s1", "missing"])
            .contains("no metadata key")
    );

    // Write a session containing meta via a simulated previous session,
    // clear live state, and verify `space restore` brings it back.
    let saved_session = json!({
        "version": 1,
        "instance": "old-instance",
        "spaces": [{
            "id": "s1",
            "name": "App",
            "meta": {
                "branch": "feat/events",
                "pr": { "number": 412, "draft": false }
            },
            "active": true,
            "last": 1,
            "folder": app.to_str().unwrap(),
            "windows": [{
                "tab": 1,
                "terminal": { "folder": app.to_str().unwrap() },
                "address": "0xold"
            }]
        }]
    });
    let restored_env = Env::new();
    fs::create_dir_all(restored_env.state()).unwrap();
    fs::write(
        restored_env.state().join("session-previous.json"),
        serde_json::to_string(&saved_session).unwrap(),
    )
    .unwrap();
    restored_env.ok(&["restore"]);

    let list: Value = serde_json::from_str(&restored_env.ok(&["ls", "--json"])).unwrap();
    let s1 = list["spaces"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["id"] == "s1")
        .unwrap();
    assert_eq!(s1["label"], "App");
    assert_eq!(s1["meta"]["branch"], "feat/events");
    assert_eq!(s1["meta"]["pr"]["number"], 412);

    // Removing a metadata key updates ls.
    restored_env.ok(&["meta", "rm", "-s", "s1", "branch"]);
    restored_env.ok(&["meta", "rm", "-s", "s1", "nonexistent"]);
    let after: Value = serde_json::from_str(&restored_env.ok(&["ls", "--json"])).unwrap();
    let s1 = after["spaces"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["id"] == "s1")
        .unwrap();
    assert!(s1["meta"].get("branch").is_none());
    assert_eq!(s1["meta"]["pr"]["number"], 412);
}

#[test]
fn events_come_from_the_watch_and_agree_with_it() {
    use std::time::Duration;

    let env = Env::new();
    let app = env.dir("app");

    // Before there's a watch, `space events` waits for one.
    let stream = Watch::run(env.command(&["events"]));
    assert!(
        stream
            .lines
            .recv_timeout(Duration::from_millis(300))
            .is_err()
    );
    let watch = Watch::start(&env);
    let first = stream.next_state(Duration::from_secs(3));
    assert_eq!(first["version"], 2);
    assert_eq!(first["type"], "snapshot");
    assert_eq!(first["focused"]["space"], "home");
    assert_eq!(first["spaces"].as_array().unwrap().len(), 1);
    watch.joined(&env);

    let collect_until = |stream: &Watch, want: &str| -> Vec<Value> {
        let mut seen = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(3);
        while let Some(left) = deadline.checked_duration_since(Instant::now()) {
            let ev = stream.next_state(left);
            let done = ev["type"] == want;
            seen.push(ev);
            if done {
                return seen;
            }
        }
        panic!("never saw event '{want}'; saw: {seen:?}");
    };

    // Open a terminal on s1:1 and switch focus there -> space.created + space.focused.
    let w1 = env.add_terminal("s1:1", &app);
    env.set_active("s1:1");
    env.event("openwindow>>1,s1:1,kitty,zsh");
    env.event("workspacev2>>-1,s1:1");
    let evs = collect_until(&stream, "space.focused");
    assert!(
        evs.iter()
            .any(|e| e["type"] == "space.created" && e["space"]["id"] == "s1")
    );
    let focused = evs.iter().find(|e| e["type"] == "space.focused").unwrap();
    assert_eq!(focused["space"], "s1");
    assert_eq!(focused["previous"], "home");
    assert_eq!(focused["tab"], "s1:1");
    // Each change counts up by one from the snapshot.
    let seqs: Vec<u64> = evs.iter().map(|e| e["seq"].as_u64().unwrap()).collect();
    assert_eq!(seqs, (1..=seqs.len() as u64).collect::<Vec<_>>());

    // Mutate meta -> space.changed with changed fields.
    env.ok(&["meta", "set", "-s", "s1", "pr", "42", "--json"]);
    let evs = collect_until(&stream, "space.changed");
    let changed = evs.last().unwrap();
    assert_eq!(changed["space"]["meta"]["pr"], 42);
    assert!(
        changed["changed"]
            .as_array()
            .unwrap()
            .contains(&json!("meta"))
    );

    // Agent status transitions -> status.changed (working -> done).
    env.set_active("1");
    env.event("workspacev2>>1,1");
    env.event("activewindowv2>>");
    let _ = collect_until(&stream, "space.focused");

    env.agent_is(&w1, "working");
    let evs = collect_until(&stream, "status.changed");
    let st = evs.last().unwrap();
    assert_eq!(st["space"], "s1");
    assert_eq!(st["address"], w1);
    assert_eq!(st["status"], "working");
    assert_eq!(st["previous"], Value::Null);

    env.agent_is(&w1, "idle");
    let evs = collect_until(&stream, "status.changed");
    let st = evs.last().unwrap();
    assert_eq!(st["status"], "done");
    assert_eq!(st["previous"], "working");

    // A subscriber that joins after the agent finished still sees it done,
    // as the sidebar does: the watch is what knows.
    let late = Watch::run(env.command(&["events"]));
    let snapshot = late.next_state(Duration::from_secs(3));
    assert_eq!(snapshot["type"], "snapshot");
    let s1 = snapshot["spaces"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["id"] == "s1")
        .unwrap();
    assert_eq!(s1["status"], "done");
    assert_eq!(terminals(s1)[0]["terminal"]["status"], "done");

    // Focusing it clears `done` for both.
    env.event(&format!("activewindowv2>>{}", w1.trim_start_matches("0x")));
    for stream in [&stream, &late] {
        let st = collect_until(stream, "status.changed").pop().unwrap();
        assert_eq!(
            (&st["status"], &st["previous"]),
            (&Value::Null, &json!("done"))
        );
    }

    // Filtered stream with --no-snapshot and --type.
    let filtered = Watch::run(env.command(&["events", "--no-snapshot", "--type", "space.changed"]));
    // It's connected once the watch has a third subscriber; nothing shows it,
    // so give it a moment.
    thread::sleep(Duration::from_millis(300));
    env.ok(&["meta", "set", "-s", "s1", "pass", "filtered"]);
    let ev = filtered.next_state(Duration::from_secs(3));
    assert_eq!(ev["type"], "space.changed");
    assert_eq!(ev["space"]["meta"]["pass"], "filtered");
    assert!(ev["seq"].as_u64().unwrap() > 1, "the watch's count: {ev}");

    // The watch restarts, as the plugin restarts it: a new snapshot comes.
    drop(watch);
    let watch = Watch::start(&env);
    let again = collect_until(&stream, "snapshot").pop().unwrap();
    assert_eq!(again["seq"], 0, "a new watch counts from 0");
    assert!(
        again["spaces"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["meta"]["pass"] == "filtered")
    );
    drop(watch);

    // Invalid --type fails immediately with a clear error.
    assert!(
        env.fails(&["events", "--type", "bogus"])
            .contains("unknown event type")
    );
}

#[test]
fn overlapping_watch_takes_over_events_when_first_ends() {
    use std::time::Duration;

    let env = Env::new();
    let first = Watch::start(&env);
    let stream = Watch::run(env.command(&["events"]));
    assert_eq!(
        stream.next_state(Duration::from_secs(3))["type"],
        "snapshot"
    );

    // A second watch starts while the first is still alive (as during a shell
    // restart), so it starts without serving events.
    let second = Watch::start(&env);
    assert_eq!(second.next(Duration::from_secs(2)), ["home"]);

    // Once the first watch exits, the second takes over on its slow tick and
    // `space events` reconnects with a fresh snapshot.
    drop(first);
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut saw_snapshot = false;
    while let Some(left) = deadline.checked_duration_since(Instant::now()) {
        let ev = stream.next_state(left);
        if ev["type"] == "snapshot" {
            saw_snapshot = true;
            break;
        }
    }
    assert!(saw_snapshot, "second watch should take over events.sock");
    drop(second);
}

#[test]
fn shell_runs_command_verbatim_then_returns_to_shell() {
    let env = Env::new();
    let shell = env.root.path().join("myshell");
    // A fake shell that prints every arg on its own line (verifying no
    // splitting or expansion) and confirms SPACES_RUN was removed.
    fs::write(
        &shell,
        "#!/bin/sh\nfor a in \"$@\"; do printf '<%s>\\n' \"$a\"; done\nenv | grep SPACES_R || true\n",
    )
    .unwrap();
    fs::set_permissions(&shell, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();

    let encoded =
        serde_json::to_string(&["claude", "fix $HOME; 'quotes'", "--model", "opus"]).unwrap();
    let out = env
        .command(&["shell", "--in-shell"])
        .env("SHELL", &shell)
        .env("SPACES_RUN", &encoded)
        .env("SPACES_RESTORE", "1")
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap();
    assert!(out.status.success());
    let lines: Vec<&str> = std::str::from_utf8(&out.stdout).unwrap().lines().collect();
    assert_eq!(
        lines,
        [
            "<-i>",
            "<-c>",
            "<\"$@\"; exec \"$0\">",
            &format!("<{}>", shell.display()),
            "<claude>",
            "<fix $HOME; 'quotes'>",
            "<--model>",
            "<opus>",
        ]
    );
}

#[test]
fn new_tab_new_and_terminal_run_commands() {
    let env = Env::new();
    let (one, two) = (env.dir("one"), env.dir("two"));
    env.add_terminal("s1:1", &one);
    env.set_active("s1:1");

    // 1. `space new [dir] -- <cmd...>`
    let created: Value = serde_json::from_str(&env.ok(&[
        "new",
        two.to_str().unwrap(),
        "--name",
        "Worker",
        "--silent",
        "--json",
        "--",
        "claude",
        "--model",
        "opus",
    ]))
    .unwrap();
    assert_eq!(created["id"], "s2");
    assert_eq!(env.active(), "s1:1");

    // 2. `space tab new -s <space> -- <cmd...>`
    let tab: Value = serde_json::from_str(&env.ok(&[
        "tab", "new", "-s", "Worker", "--silent", "--json", "--", "npm", "run", "dev",
    ]))
    .unwrap();
    assert_eq!(tab["space"], "s2");
    assert_eq!(tab["id"], "s2:2");

    // 3. `space tab new -s home -- <cmd...>` opens a terminal on home's new tab.
    let home_tab: Value = serde_json::from_str(&env.ok(&[
        "tab", "new", "-s", "home", "--silent", "--json", "--", "lazygit",
    ]))
    .unwrap();
    assert_eq!(home_tab["space"], "home");

    // 4. `space terminal -s <space> -- <cmd...>`
    env.ok(&["terminal", "-s", "Worker", "--", "htop", "-t"]);

    assert_eq!(env.launched(4).len(), 4);
    let ran = fs::read_to_string(env.home().join("ran")).unwrap();
    let ran_lines: Vec<&str> = ran.lines().collect();
    assert_eq!(ran_lines.len(), 4);
    for line in &ran_lines {
        assert!(
            line.ends_with(" shell --in-shell"),
            "expected space shell --in-shell: {line}"
        );
    }
    let runs = fs::read_to_string(env.home().join("runs")).unwrap();
    let decoded: Vec<Value> = runs
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(
        decoded,
        vec![
            json!(["claude", "--model", "opus"]),
            json!(["npm", "run", "dev"]),
            json!(["lazygit"]),
            json!(["htop", "-t"]),
        ]
    );

    // Empty command after `--` is rejected before creating a space.
    assert!(env.fails(&["new", "--", ""]).contains("empty"));
    assert!(env.fails(&["tab", "new", "--", ""]).contains("empty"));
    assert!(env.fails(&["terminal", "--", ""]).contains("empty"));
}

#[test]
fn watch_exposes_folder_meta_and_terminals_for_widgets() {
    use std::time::Duration;

    let env = Env::new();
    let app = env.dir("app");
    let w1 = env.add_terminal("s1:1", &app);
    env.title_window(&w1, "kitty", "Claude Code — fix sidebar");
    env.set_active("s1:1");
    env.ok(&[
        "meta",
        "set",
        "-s",
        "s1",
        "git",
        r#"{"branch":"main","dirty":true}"#,
        "--json",
    ]);
    env.agent_is(&w1, "working");

    let watch = Watch::start(&env);
    let state = watch.next_state(Duration::from_secs(3));
    let s1 = state["spaces"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["id"] == "s1")
        .unwrap();
    assert_eq!(s1["folder"], app.to_str().unwrap());
    assert_eq!(s1["meta"]["git"]["branch"], "main");
    assert_eq!(s1["meta"]["git"]["dirty"], true);
    assert_eq!(s1["terminals"][0]["address"], w1);
    assert_eq!(s1["terminals"][0]["tab"], "s1:1");
    assert_eq!(s1["terminals"][0]["folder"], app.to_str().unwrap());
    assert_eq!(s1["terminals"][0]["title"], "Claude Code — fix sidebar");
    assert_eq!(s1["terminals"][0]["status"], "working");
    assert!(s1["terminals"][0]["status_changed_at"].as_u64().unwrap() > 0);
    drop(watch);
}

#[test]
fn window_ls_lists_windows_across_spaces() {
    let env = Env::new();
    let notes = env.dir("notes");
    let first = env.add_terminal("s1:1", &notes);
    let second = env.add_window("s1:2");
    let other = env.add_window("s1:12");
    let home = env.add_window("3");
    let scratch = env.add_window("special:scratch");
    let bare = env.add_window("-5");
    env.set_active("s1:1");
    env.title_window(&first, "foot", "zz-first");
    env.title_window(&second, "antigravity", "Antigravity - plan");
    env.title_window(&other, "firefox", "Docs");
    env.title_window(&home, "obsidian", "Notes");
    env.title_window(&scratch, "foot", "scratchpad console");
    env.title_window(&bare, "chat", "Chat");

    let listed: Value = serde_json::from_str(&env.ok(&["window", "ls", "--json"])).unwrap();
    assert_eq!(listed["version"], 1);
    assert_eq!(
        listed["windows"],
        json!([
            { "address": bare, "space": "home", "space_label": "home", "tab": null, "slot": null, "monitor": null, "class": "chat", "title": "Chat", "focused": false },
            { "address": home, "space": "home", "space_label": "home", "tab": "home:3", "slot": 3, "monitor": "eDP-1", "class": "obsidian", "title": "Notes", "focused": false },
            { "address": first, "space": "s1", "space_label": "notes", "tab": "s1:1", "slot": 1, "monitor": "eDP-1", "class": "foot", "title": "zz-first", "focused": true },
            { "address": second, "space": "s1", "space_label": "notes", "tab": "s1:2", "slot": 2, "monitor": "eDP-1", "class": "antigravity", "title": "Antigravity - plan", "focused": false },
            { "address": other, "space": "s1", "space_label": "notes", "tab": "s1:12", "slot": 2, "monitor": "DP-1", "class": "firefox", "title": "Docs", "focused": false },
        ])
    );
    let all = serde_json::to_string(&listed).unwrap();
    assert!(!all.contains("scratchpad console"), "{all}");

    // `space ls --json` stays focused on spaces and doesn't carry `clients`.
    for row in env.ls_json() {
        assert!(row.get("clients").is_none(), "{row}");
    }

    // Human-readable output marks the focused window with `*`.
    let plain = env.ok(&["window", "ls"]);
    let lines: Vec<&str> = plain.lines().collect();
    assert_eq!(lines.len(), 5, "{plain}");
    assert!(lines[0].starts_with("  ") && lines[0].contains(&bare) && lines[0].contains("Chat"));
    assert!(
        lines[2].starts_with("* ")
            && lines[2].contains(&first)
            && lines[2].contains("tab 1")
            && lines[2].contains("zz-first"),
        "{}",
        lines[2]
    );
}

#[test]
fn a_window_on_a_renamed_tab_is_listed_by_the_tab_it_shows_as() {
    let env = Env::new();
    let first = env.add_window("s1:1");
    let second = env.add_window("s1:2");
    env.set_active("s1:2");
    env.title_window(&second, "foot", "kept");
    // The first tab ends and the second becomes the first: its workspace is
    // renamed, so its address is still `s1:2`.
    env.close_window(&first);
    env.ok(&["renumber"]);
    assert_eq!(env.active(), "s1:1");

    let listed: Value = serde_json::from_str(&env.ok(&["window", "ls", "--json"])).unwrap();
    assert_eq!(
        listed["windows"],
        json!([{
            "address": second,
            "space": "s1",
            "space_label": "s1",
            "tab": "s1:1",
            "slot": 1,
            "monitor": "eDP-1",
            "class": "foot",
            "title": "kept",
            "focused": true,
        }])
    );
}

#[test]
fn window_go_goes_to_the_windows_own_tab_not_the_one_last_left() {
    let env = Env::new();
    let one = env.add_terminal("s1:1", &env.dir("ren"));
    let two = env.add_window("s1:2");
    env.add_window("s2:1");
    env.set_active("s2:1");
    env.ok(&["ls"]);
    env.dispatched();

    // A space that isn't active, on a tab that isn't the one it was left on.
    env.ok(&["tab", "go", "s1:1"]);
    env.ok(&["tab", "go", "s2:1"]);
    env.dispatched();
    env.ok(&["window", "go", &two]);
    assert_eq!(env.active(), "s1:2");
    assert_eq!(
        env.dispatched(),
        [format!(r#"hl.dsp.focus({{ window = "address:{two}" }})"#)]
    );

    // It is the tab the space is now on, so going back to the space lands there.
    env.ok(&["go", "s2"]);
    assert_eq!(env.active(), "s2:1");
    env.ok(&["go", "s1"]);
    assert_eq!(env.active(), "s1:2");

    // And again, to the other tab, by its address.
    env.ok(&["window", "go", &one]);
    assert_eq!(env.active(), "s1:1");
    env.ok(&["go", "s2"]);
    env.ok(&["go", "s1"]);
    assert_eq!(env.active(), "s1:1");
}

#[test]
fn window_go_reaches_a_window_on_another_monitor_and_in_home() {
    let env = Env::new();
    let here = env.add_window("s1:1");
    let there = env.add_window("s1:11");
    let plain = env.add_window("3");
    env.plug_in("s1:11");
    env.set_active("s1:1");
    env.ok(&["ls"]);

    env.ok(&["window", "go", &there]);
    assert_eq!(env.active(), "s1:11");
    env.ok(&["window", "go", &plain]);
    assert_eq!(env.active(), "3");
    env.ok(&["window", "go", &here]);
    assert_eq!(env.active(), "s1:1");
}

#[test]
fn window_go_finds_a_window_on_a_renamed_tab() {
    let env = Env::new();
    let first = env.add_window("s1:1");
    let second = env.add_window("s1:2");
    env.add_window("s2:1");
    env.set_active("s1:2");
    // The first tab ends and the second becomes the first: its workspace is
    // renamed, so its address is still `s1:2`.
    env.close_window(&first);
    env.ok(&["renumber"]);
    env.ok(&["go", "s2"]);
    assert_eq!(env.active(), "s2:1");

    env.ok(&["window", "go", &second]);
    assert_eq!(env.active(), "s1:1");
    assert_eq!(
        env.dispatched().last().unwrap(),
        &format!(r#"hl.dsp.focus({{ window = "address:{second}" }})"#)
    );
}

#[test]
fn window_go_takes_a_scratchpad_window_without_recording_a_tab() {
    let env = Env::new();
    env.add_window("s1:1");
    env.add_window("s1:2");
    env.add_window("s2:1");
    let scratch = env.add_window("special:scratch");
    env.set_active("s1:2");
    env.ok(&["ls"]);
    // s1 was left on its second tab.
    env.ok(&["go", "s2"]);
    env.dispatched();

    // It is in no space: it is only focused, and nothing is remembered.
    env.ok(&["window", "go", &scratch]);
    assert_eq!(
        env.dispatched(),
        [format!(
            r#"hl.dsp.focus({{ window = "address:{scratch}" }})"#
        )]
    );
    env.set_active("s2:1");
    env.ok(&["go", "s1"]);
    assert_eq!(env.active(), "s1:2");
}

#[test]
fn window_go_does_nothing_for_a_window_that_is_gone() {
    let env = Env::new();
    let window = env.add_window("s1:1");
    env.add_window("s2:1");
    env.set_active("s2:1");
    env.ok(&["ls"]);
    env.close_window(&window);
    env.dispatched();

    env.ok(&["window", "go", &window]);
    assert_eq!(env.active(), "s2:1");
    assert!(env.dispatched().is_empty());
    // Not an address at all.
    env.fails(&["window", "go", "nope"]);
}

#[test]
fn external_status_drives_ls_watch_events_and_clears_on_exit() {
    use std::time::Duration;

    let env = Env::new();
    let app = env.dir("app");
    let w1 = env.add_terminal("s1:1", &app);
    env.set_active("1");

    // 1. Window-targeted status (`-w`), including OSC 7501 synonyms (`blocked`, `error`, `clear`).
    env.ok(&["status", "set", "working", "-w", &w1]);
    let ls: Value = serde_json::from_str(&env.ok(&["ls", "--json"])).unwrap();
    let s1 = ls["spaces"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["id"] == "s1")
        .unwrap();
    assert_eq!(s1["status"], "working");
    assert_eq!(terminals(s1)[0]["terminal"]["status"], "working");

    env.ok(&["status", "set", "blocked", "-w", &w1]);
    let ls: Value = serde_json::from_str(&env.ok(&["ls", "--json"])).unwrap();
    let s1 = ls["spaces"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["id"] == "s1")
        .unwrap();
    assert_eq!(s1["status"], "waiting");

    env.ok(&["status", "set", "error", "-w", &w1]);
    let ls: Value = serde_json::from_str(&env.ok(&["ls", "--json"])).unwrap();
    let s1 = ls["spaces"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["id"] == "s1")
        .unwrap();
    assert_eq!(s1["status"], "waiting");

    // `clear` as a state word removes the report.
    env.ok(&["status", "set", "clear", "-w", &w1]);
    let ls: Value = serde_json::from_str(&env.ok(&["ls", "--json"])).unwrap();
    let s1 = ls["spaces"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["id"] == "s1")
        .unwrap();
    assert_eq!(s1["status"], Value::Null);

    // 2. Watch + events: working -> explicit done -> focus clears done -> repeated done shows again.
    let watch = Watch::start(&env);
    let stream = Watch::run(env.command(&["events"]));
    assert_eq!(
        stream.next_state(Duration::from_secs(3))["type"],
        "snapshot"
    );

    let wait_status = |want: Value| {
        let deadline = Instant::now() + Duration::from_secs(3);
        while let Some(left) = deadline.checked_duration_since(Instant::now()) {
            let ev = stream.next_state(left);
            if ev["type"] == "status.changed" && ev["address"] == w1 && ev["status"] == want {
                return ev;
            }
        }
        panic!("never saw status.changed to {want} for {w1}");
    };

    env.ok(&["status", "set", "working", "-w", &w1]);
    let ev = wait_status(json!("working"));
    assert_eq!(ev["space"], "s1");

    env.ok(&["status", "set", "done", "-w", &w1]);
    let ev = wait_status(json!("done"));
    assert_eq!(ev["previous"], "working");

    // Focusing the window clears `done`.
    env.event(&format!("activewindowv2>>{}", w1.trim_start_matches("0x")));
    wait_status(Value::Null);

    // Leaving focus and reporting `done` again starts a new turn.
    env.event("activewindowv2>>");
    thread::sleep(Duration::from_millis(250));
    env.ok(&["status", "set", "done", "-w", &w1]);
    wait_status(json!("done"));
    env.ok(&["status", "clear", "-w", &w1]);
    wait_status(Value::Null);

    // 3. Space-level status (`-s`) shows on the space badge and clears `done` when focused.
    env.ok(&["status", "set", "working", "-s", "s1"]);
    let wait_space_status = |want: Value| {
        let deadline = Instant::now() + Duration::from_secs(3);
        while let Some(left) = deadline.checked_duration_since(Instant::now()) {
            let ev = stream.next_state(left);
            if ev["type"] == "space.changed"
                && ev["space"]["id"] == "s1"
                && ev["space"]["status"] == want
            {
                return ev;
            }
        }
        panic!("never saw space.changed status {want} for s1");
    };
    wait_space_status(json!("working"));
    env.ok(&["status", "set", "idle", "-s", "s1"]);
    wait_space_status(json!("done"));
    env.set_active("s1:1");
    env.event("workspacev2>>-1,s1:1");
    wait_space_status(Value::Null);
    env.ok(&["status", "clear", "-s", "s1"]);

    // 4. PID-targeted status (Kitty watcher fast-path): needs no Hyprland env,
    //    matches the window by shell PID, and auto-clears when the process exits.
    env.set_active("1");
    env.event("workspacev2>>1,1");
    let mut child = Command::new("sleep").arg("60").spawn().unwrap();
    let child_pid = child.id();
    let w2 = env.add_window("s2:1");
    env.set_pid(&w2, child_pid);
    std::os::unix::fs::symlink(&app, env.cwds().join(child_pid.to_string())).unwrap();
    env.event(&format!(
        "openwindow>>{},s2:1,kitty,zsh",
        w2.trim_start_matches("0x")
    ));

    // Wait for watch to notice s2.
    let deadline = Instant::now() + Duration::from_secs(3);
    while let Some(left) = deadline.checked_duration_since(Instant::now()) {
        let ev = stream.next_state(left);
        if ev["type"] == "space.created" && ev["space"]["id"] == "s2" {
            break;
        }
    }

    // Works without HYPRLAND_INSTANCE_SIGNATURE (zero Hyprland IPC).
    let pid_str = child_pid.to_string();
    let out = env
        .command(&["status", "set", "working", "--pid", &pid_str])
        .env_remove("HYPRLAND_INSTANCE_SIGNATURE")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "status set --pid failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let left = deadline
            .checked_duration_since(Instant::now())
            .expect("never saw s2 working via --pid");
        let ev = stream.next_state(left);
        if ev["type"] == "status.changed" && ev["address"] == w2 && ev["status"] == "working" {
            break;
        }
    }

    // Killing the process auto-clears the status and removes its runtime file.
    child.kill().unwrap();
    child.wait().unwrap();
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let left = deadline
            .checked_duration_since(Instant::now())
            .expect("never saw s2 clear after pid exited");
        let ev = stream.next_state(left);
        if ev["type"] == "status.changed" && ev["address"] == w2 && ev["status"] == Value::Null {
            break;
        }
    }
    assert!(
        !env.root
            .path()
            .join(format!("run/omarchy-spaces/status/pid-{child_pid}.json"))
            .exists(),
        "dead pid status file should be pruned"
    );

    // 5. Validation errors.
    assert!(
        env.fails(&["status", "set", "bogus", "-w", &w1])
            .contains("unknown status")
    );
    assert!(
        env.fails(&["status", "set", "working", "--pid", &pid_str])
            .contains("no running process")
    );
    assert!(
        env.fails(&["status", "set", "working", "-w", "../bad"])
            .contains("window address")
    );

    drop(stream);
    drop(watch);
}

#[test]
fn kitty_socket_osc_7501_drives_ls_watch_and_events() {
    use std::io::{Read, Write};
    use std::os::unix::net::UnixListener;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    let env = Env::new();
    let app = env.dir("app");
    let w1 = env.add_terminal("s1:1", &app);
    env.set_active("1");

    // In tests/cli.rs, `w1`'s fake pid is `1000 + address_num`.
    let kitty_pid = 1000 + u32::from_str_radix(w1.trim_start_matches("0x"), 16).unwrap();
    let run_dir = env.root.path().join("run");
    fs::create_dir_all(&run_dir).unwrap();
    let sock_path = run_dir.join(format!("omarchy-kitty-{kitty_pid}"));
    let listener = UnixListener::bind(&sock_path).unwrap();

    // Shared mutable program_status payload returned by the fake Kitty socket.
    let status_records: Arc<Mutex<Value>> = Arc::new(Mutex::new(json!([
        { "state": "working", "app": "pi" }
    ])));
    let records_bg = status_records.clone();
    thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let mut stream = stream;
            let mut buf = [0u8; 512];
            let _ = stream.read(&mut buf);
            let recs = records_bg.lock().unwrap().clone();
            // Simulate a Kitty window with two panes (one idle, one running pi)
            // to verify single-window Kitty pane aggregation too.
            let ls = json!([{
                "tabs": [{
                    "windows": [
                        { "id": 1, "pid": kitty_pid, "program_status": [] },
                        { "id": 2, "pid": kitty_pid + 99, "program_status": recs }
                    ]
                }]
            }]);
            let outer = json!({ "ok": true, "data": ls.to_string() });
            let frame = format!("\x1bP@kitty-cmd{outer}\x1b\\");
            let _ = stream.write_all(frame.as_bytes());
        }
    });

    // `space ls --json` reads Kitty's OSC 7501 status directly with zero config.
    let ls: Value = serde_json::from_str(&env.ok(&["ls", "--json"])).unwrap();
    let s1 = ls["spaces"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["id"] == "s1")
        .unwrap();
    assert_eq!(s1["status"], "working");
    assert_eq!(terminals(s1)[0]["terminal"]["status"], "working");

    // `space watch` + `space events` track working -> blocked -> done -> focus clears done.
    let watch = Watch::start(&env);
    let stream = Watch::run(env.command(&["events"]));
    let snap = stream.next_state(Duration::from_secs(3));
    assert_eq!(snap["type"], "snapshot");
    let s1 = snap["spaces"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["id"] == "s1")
        .unwrap();
    assert_eq!(s1["status"], "working");

    let wait_status = |want: Value| {
        let deadline = Instant::now() + Duration::from_secs(3);
        while let Some(left) = deadline.checked_duration_since(Instant::now()) {
            let ev = stream.next_state(left);
            if ev["type"] == "status.changed" && ev["address"] == w1 && ev["status"] == want {
                return ev;
            }
        }
        panic!("never saw status.changed to {want} for {w1}");
    };

    *status_records.lock().unwrap() = json!([
        { "state": "blocked", "kind": "permission", "app": "pi" }
    ]);
    wait_status(json!("waiting"));

    *status_records.lock().unwrap() = json!([{ "state": "done", "app": "pi" }]);
    let ev = wait_status(json!("done"));
    assert_eq!(ev["previous"], "waiting");

    // Focusing the window clears `done`.
    env.event(&format!("activewindowv2>>{}", w1.trim_start_matches("0x")));
    wait_status(Value::Null);

    drop(stream);
    drop(watch);
}

#[test]
fn space_shell_pty_answers_osc_7501_query_and_reports_status() {
    use std::io::Read;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::fs::PermissionsExt;
    use std::process::Stdio;
    use std::time::Duration;

    let tmp = tempfile::tempdir().unwrap();
    let run_dir = tmp.path().join("run");
    let status_dir = run_dir.join("omarchy-spaces/status");
    let log_file = tmp.path().join("probe.log");

    // Fake interactive shell script that simulates Pi: probes OSC 7501 support,
    // emits working -> blocked -> done, verifies the runtime status file at each
    // transition, and exits cleanly.
    let fake_shell = tmp.path().join("fake-shell");
    fs::write(
        &fake_shell,
        format!(
            r#"#!/bin/sh
stty raw -echo min 0 time 5 2>/dev/null
printf '\033]7501;?\033\\'
reply=$(dd bs=128 count=1 2>/dev/null)
printf '%s' "$reply" > '{}'
printf '\033]7501;state=working:app=pi\033\\'
sleep 0.15
cp "{}/pid-$$.json" '{}/s1.json' 2>/dev/null || true
printf '\033]7501;state=blocked:kind=permission\033\\'
sleep 0.15
cp "{}/pid-$$.json" '{}/s2.json' 2>/dev/null || true
printf '\033]7501;state=done:app=pi\033\\'
sleep 0.15
cp "{}/pid-$$.json" '{}/s3.json' 2>/dev/null || true
exit 0
"#,
            log_file.display(),
            status_dir.display(),
            tmp.path().display(),
            status_dir.display(),
            tmp.path().display(),
            status_dir.display(),
            tmp.path().display(),
        ),
    )
    .unwrap();
    fs::set_permissions(&fake_shell, fs::Permissions::from_mode(0o755)).unwrap();

    // Open a real outer PTY so `space shell` engages its PTY proxy.
    let mut master_fd = -1;
    let mut slave_fd = -1;
    assert_eq!(
        unsafe {
            libc::openpty(
                &mut master_fd,
                &mut slave_fd,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        },
        0
    );
    let master = unsafe { OwnedFd::from_raw_fd(master_fd) };
    let slave = unsafe { OwnedFd::from_raw_fd(slave_fd) };
    unsafe {
        for fd in [master.as_raw_fd(), slave.as_raw_fd()] {
            let flags = libc::fcntl(fd, libc::F_GETFD);
            if flags >= 0 {
                libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC);
            }
        }
    }
    let dup = |fd| unsafe { OwnedFd::from_raw_fd(libc::dup(fd)) };

    let mut child = isolated_space(tmp.path())
        .arg("shell")
        .env("SHELL", &fake_shell)
        .env("XDG_RUNTIME_DIR", &run_dir)
        .stdin(Stdio::from(dup(slave.as_raw_fd())))
        .stdout(Stdio::from(dup(slave.as_raw_fd())))
        .stderr(Stdio::from(dup(slave.as_raw_fd())))
        .spawn()
        .unwrap();
    drop(slave);

    // Drain outer master output until EOF.
    let mut outer_file = std::fs::File::from(master);
    let mut outer_output = Vec::new();
    let _ = outer_file.read_to_end(&mut outer_output);

    let exit = child.wait().unwrap();
    assert!(exit.success(), "space shell exited with {exit}");

    // 1. Query was answered directly to the child and swallowed before outer stdout.
    let reply = fs::read_to_string(&log_file).unwrap();
    assert!(
        reply.starts_with("\x1b]7501;?:states="),
        "unexpected query reply: {reply:?}"
    );
    assert!(
        !outer_output
            .windows(b"\x1b]7501;?".len())
            .any(|w| w == b"\x1b]7501;?"),
        "query should be swallowed before outer terminal"
    );

    // 2. Each OSC 7501 transition updated the runtime status sink.
    for (file, want) in [
        ("s1.json", "working"),
        ("s2.json", "waiting"),
        ("s3.json", "done"),
    ] {
        let text = fs::read_to_string(tmp.path().join(file))
            .unwrap_or_else(|e| panic!("missing {file}: {e}"));
        let parsed: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(parsed["word"], want, "{file}: {text}");
    }

    // 3. Status report was cleaned up when the shell exited.
    thread::sleep(Duration::from_millis(50));
    let remaining: Vec<_> = fs::read_dir(&status_dir)
        .into_iter()
        .flatten()
        .flatten()
        .collect();
    assert!(
        remaining.is_empty(),
        "status file should be cleared on shell exit: {remaining:?}"
    );
}

#[test]
fn space_shell_exec_proxies_osc_7501_exits_directly_and_signals_restore() {
    use std::io::Read;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::fs::PermissionsExt;
    use std::process::Stdio;

    let tmp = tempfile::tempdir().unwrap();
    let run_dir = tmp.path().join("run");
    let status_dir = run_dir.join("omarchy-spaces/status");
    let restore_dir = run_dir.join("omarchy-spaces/restore");
    fs::create_dir_all(&restore_dir).unwrap();
    let waiting_marker = restore_dir.join("999-s1-0");
    fs::write(&waiting_marker, "").unwrap();
    let seen_file = tmp.path().join("seen.json");

    // Companion command run via `--exec`: emits OSC 7501 and exits with code 7.
    let cmd_script = tmp.path().join("fake-attach");
    fs::write(
        &cmd_script,
        format!(
            r#"#!/bin/sh
printf '\033]7501;state=working:app=rex\033\\'
sleep 0.15
cp "{}/pid-$$.json" '{}' 2>/dev/null || true
exit 7
"#,
            status_dir.display(),
            seen_file.display(),
        ),
    )
    .unwrap();
    fs::set_permissions(&cmd_script, fs::Permissions::from_mode(0o755)).unwrap();

    // Poison SHELL so we prove `--exec` never invokes or falls back to `$SHELL`.
    let poison_shell = tmp.path().join("poison-shell");
    fs::write(&poison_shell, "#!/bin/sh\necho POISON >&2\nexit 99\n").unwrap();
    fs::set_permissions(&poison_shell, fs::Permissions::from_mode(0o755)).unwrap();

    let mut master_fd = -1;
    let mut slave_fd = -1;
    assert_eq!(
        unsafe {
            libc::openpty(
                &mut master_fd,
                &mut slave_fd,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        },
        0
    );
    let master = unsafe { OwnedFd::from_raw_fd(master_fd) };
    let slave = unsafe { OwnedFd::from_raw_fd(slave_fd) };
    let dup = |fd| unsafe { OwnedFd::from_raw_fd(libc::dup(fd)) };

    let mut child = isolated_space(tmp.path())
        .args(["shell", "--"])
        .arg(&cmd_script)
        .env("SHELL", &poison_shell)
        .env("XDG_RUNTIME_DIR", &run_dir)
        .env("SPACES_RESTORE", "999-s1-0")
        .stdin(Stdio::from(dup(slave.as_raw_fd())))
        .stdout(Stdio::from(dup(slave.as_raw_fd())))
        .stderr(Stdio::from(dup(slave.as_raw_fd())))
        .spawn()
        .unwrap();
    drop(slave);

    let mut outer_file = std::fs::File::from(master);
    let mut outer_output = Vec::new();
    let _ = outer_file.read_to_end(&mut outer_output);

    let exit = child.wait().unwrap();
    assert_eq!(
        exit.code(),
        Some(7),
        "expected child's exit code without invoking $SHELL"
    );
    let parsed: Value = serde_json::from_str(&fs::read_to_string(&seen_file).unwrap()).unwrap();
    assert_eq!(parsed["word"], "working");
    assert!(
        !waiting_marker.exists(),
        "space shell --exec should remove the restore waiting marker on exit"
    );
}

#[test]
fn exec_flag_and_terminal_beside_silent_json() {
    let env = Env::new();
    let app = env.dir("app");
    let other = env.dir("other");
    let w1 = env.add_terminal("s1:1", &app);
    let _w2 = env.add_terminal("s2:1", &other);
    env.set_active("s2:1");

    // `--exec` without a command is rejected on all three entry points.
    assert!(env.fails(&["new", "--exec"]).contains("--exec requires"));
    assert!(
        env.fails(&["tab", "new", "--exec"])
            .contains("--exec requires")
    );
    assert!(
        env.fails(&["terminal", "--exec"])
            .contains("--exec requires")
    );

    // `space terminal --beside <window> --silent --json --exec -- <cmd...>`
    // opens on `w1`'s workspace (`s1:1`) without stealing focus from `s2:1`.
    let out: Value = serde_json::from_str(&env.ok(&[
        "terminal",
        "--beside",
        &w1,
        "--silent",
        "--json",
        "--exec",
        "--",
        "space-rex",
        "attach",
        "hal-1:pane-2",
    ]))
    .unwrap();
    assert_eq!(out["version"], 1);
    assert_eq!(out["space"], "s1");
    assert_eq!(out["tab"], "s1:1");
    assert_eq!(out["dir"], app.to_string_lossy().as_ref());
    let opened = out["window"].as_str().expect("window address");
    assert_eq!(env.window_place(opened), "s1:1");
    assert_eq!(env.active(), "s2:1", "--silent must not steal focus");

    // Verify `space shell` (without `--in-shell`) and JSON `SPACES_RUN` were passed.
    let ran = fs::read_to_string(env.home().join("ran")).unwrap();
    assert!(
        ran.lines().last().unwrap().ends_with(" shell"),
        "expected plain `space shell` for --exec, got: {ran}"
    );
    let runs = fs::read_to_string(env.home().join("runs")).unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(runs.lines().last().unwrap()).unwrap(),
        json!(["space-rex", "attach", "hal-1:pane-2"])
    );

    // `space tab new --silent --exec -- ...` also invokes `space shell` without `--in-shell`.
    env.ok(&[
        "tab", "new", "-s", "s1", "--silent", "--exec", "--", "ssh", "hal-1",
    ]);
    let ran = fs::read_to_string(env.home().join("ran")).unwrap();
    assert!(
        ran.lines().last().unwrap().ends_with(" shell"),
        "expected plain `space shell` for tab new --exec, got: {ran}"
    );

    // `space tab new --silent -- ...` (without --exec) invokes `space shell --in-shell`.
    env.ok(&["tab", "new", "-s", "s1", "--silent", "--", "nvim"]);
    let ran = fs::read_to_string(env.home().join("ran")).unwrap();
    assert!(
        ran.lines().last().unwrap().ends_with(" shell --in-shell"),
        "expected `space shell --in-shell` for tab new -- <cmd>, got: {ran}"
    );

    // Unknown window address fails cleanly.
    assert!(
        env.fails(&["terminal", "--beside", "0xdeadbeef", "--silent"])
            .contains("no window")
    );
}

#[test]
fn attached_session_surfaces_in_ls_window_events_and_restores_via_exec() {
    let env = Env::new();
    let w1 = env.add_window("s1:1");
    let pid1 = 1000 + u32::from_str_radix(w1.trim_start_matches("0x"), 16).unwrap();

    // Write fake attached state with remote folder/checkout, session handle, and restore argv.
    fs::write(
        env.cwds().join(format!("{pid1}.attached")),
        json!({
            "session": { "provider": "rex", "token": "hal-1:pane-1" },
            "folder": "/nonexistent-remote/srv/api/src",
            "checkout": "/nonexistent-remote/srv/api",
            "program": "claude",
            "restore": { "argv": ["space-rex", "attach", "hal-1:pane-1"] }
        })
        .to_string(),
    )
    .unwrap();

    // 1. `space ls --json` exposes `session` and names the space after `checkout`.
    let rows = env.ls_json();
    let s1 = rows.iter().find(|r| r["id"] == "s1").unwrap();
    assert_eq!(s1["label"], "api");
    assert_eq!(s1["folder"], "/nonexistent-remote/srv/api");
    assert_eq!(
        terminals(s1)[0]["session"],
        json!({ "provider": "rex", "token": "hal-1:pane-1" })
    );
    assert_eq!(terminals(s1)[0]["terminal"]["label"], "claude");

    // 2. `space window ls --json` exposes `session` on the attached window.
    let win_list: Value = serde_json::from_str(&env.ok(&["window", "ls", "--json"])).unwrap();
    let win = win_list["windows"]
        .as_array()
        .unwrap()
        .iter()
        .find(|w| w["address"] == w1)
        .unwrap();
    assert_eq!(
        win["session"],
        json!({ "provider": "rex", "token": "hal-1:pane-1" })
    );

    // 3. `space events` emits `space.changed` with `"windows"` when `session` changes
    //    even while window count stays 1.
    let watch = Watch::start(&env);
    let stream = Watch::run(env.command(&["events"]));
    let snap = stream.next_state(Duration::from_secs(3));
    assert_eq!(snap["type"], "snapshot");

    fs::write(
        env.cwds().join(format!("{pid1}.attached")),
        json!({
            "session": { "provider": "rex", "token": "hal-1:pane-2" },
            "folder": "/nonexistent-remote/srv/api/src",
            "checkout": "/nonexistent-remote/srv/api",
            "program": "claude",
            "restore": { "argv": ["space-rex", "attach", "hal-1:pane-2"] }
        })
        .to_string(),
    )
    .unwrap();

    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let left = deadline
            .checked_duration_since(Instant::now())
            .expect("never saw space.changed with windows");
        let ev = stream.next_state(left);
        if ev["type"] == "space.changed"
            && ev["space"]["id"] == "s1"
            && ev["changed"]
                .as_array()
                .is_some_and(|arr| arr.iter().any(|f| f == "windows"))
        {
            assert_eq!(
                terminals(&ev["space"])[0]["session"],
                json!({ "provider": "rex", "token": "hal-1:pane-2" })
            );
            break;
        }
    }

    // Wait for `session.json` to settle with the updated `restore` argv.
    let session_path = env.state().join("session.json");
    let want_restore = json!({ "argv": ["space-rex", "attach", "hal-1:pane-2"] });
    let deadline = Instant::now() + Duration::from_secs(4);
    loop {
        if let Ok(text) = fs::read_to_string(&session_path)
            && let Ok(val) = serde_json::from_str::<Value>(&text)
            && val["spaces"].as_array().is_some_and(|spaces| {
                spaces.iter().any(|s| {
                    s["id"] == "s1" && s["windows"][0]["terminal"]["restore"] == want_restore
                })
            })
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "session.json never settled with updated restore argv: {}",
            fs::read_to_string(&session_path).unwrap_or_default()
        );
        thread::sleep(Duration::from_millis(50));
    }

    drop(stream);
    drop(watch);

    // 4. Simulate a Hyprland restart and run `space restore`: it launches
    //    `space shell --exec` in `$HOME` (since remote dir doesn't exist locally)
    //    with `SPACES_RUN` set to the saved `restore` argv.
    env.close_window(&w1);
    let mut prev: Value =
        serde_json::from_str(&fs::read_to_string(&session_path).unwrap()).unwrap();
    prev["instance"] = json!("older-hypr");
    fs::write(&session_path, serde_json::to_string_pretty(&prev).unwrap()).unwrap();

    let restored_out = env.ok(&["restore"]);
    assert!(restored_out.contains("Restored 1 space"), "{restored_out}");

    let launched = env.launched(1);
    assert_eq!(
        launched.last().unwrap(),
        &env.home().to_string_lossy().to_string(),
        "remote restore should launch in $HOME"
    );
    let ran = fs::read_to_string(env.home().join("ran")).unwrap();
    assert!(
        ran.lines().last().unwrap().ends_with(" shell"),
        "expected direct `space shell` on restore, got: {ran}"
    );
    let runs = fs::read_to_string(env.home().join("runs")).unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(runs.lines().last().unwrap()).unwrap(),
        json!(["space-rex", "attach", "hal-1:pane-2"])
    );
}

#[test]
fn restore_fast_exit_returns_immediately_instead_of_timing_out() {
    use std::os::unix::fs::PermissionsExt;

    let env = Env::new();
    // Simulate a terminal whose `space shell --exec` command exits immediately
    // before Hyprland maps a window: run the actual `space shell --exec` passed
    // to `xdg-terminal-exec` so it clears the waiting marker itself.
    env.hypr.lock().unwrap().terminal_start = Duration::from_secs(30);
    let stub = env.home().join("stubs/xdg-terminal-exec");
    fs::write(&stub, "#!/bin/sh\nshift\nexec \"$@\"\n").unwrap();
    fs::set_permissions(&stub, fs::Permissions::from_mode(0o755)).unwrap();

    fs::create_dir_all(env.state()).unwrap();
    fs::write(
        env.state().join("session.json"),
        json!({
            "version": 1,
            "instance": "older-hypr",
            "spaces": [{
                "id": "s1",
                "windows": [{
                    "tab": 1,
                    "terminal": {
                        "folder": "/nonexistent-remote/srv/gone",
                        "restore": { "argv": ["/bin/sh", "-c", "exit 0"] }
                    },
                    "address": "0x1"
                }]
            }]
        })
        .to_string(),
    )
    .unwrap();

    let started = Instant::now();
    let out = env.ok(&["restore"]);
    let elapsed = started.elapsed();
    assert!(out.contains("Restored 1 space"), "{out}");
    assert!(
        elapsed < Duration::from_secs(2),
        "expected early exit without 10s RESTORE_TIMEOUT stall, took {elapsed:?}"
    );
    // Reservation should have been cleaned up since no window opened.
    let reserved = env.root.path().join("run/omarchy-spaces/reserved/s1:1");
    assert!(
        !reserved.exists(),
        "reservation should be released on early exit"
    );
}

#[test]
fn new_exec_without_dir_does_not_stamp_focused_local_folder_onto_remote_space() {
    let env = Env::new();
    let local_app = env.dir("local-app");
    env.add_terminal("s1:1", &local_app);
    env.set_active("s1:1");

    // A background companion opens a remote space while `s1` (`local-app`) is focused.
    let created: Value = serde_json::from_str(&env.ok(&[
        "new",
        "--silent",
        "--json",
        "--exec",
        "--",
        "space-rex",
        "attach",
        "hal-1:pane-1",
    ]))
    .unwrap();
    let id = created["id"].as_str().unwrap();
    let win = created["window"].as_str().unwrap();
    let pid = 1000 + u32::from_str_radix(win.trim_start_matches("0x"), 16).unwrap();

    fs::write(
        env.cwds().join(format!("{pid}.attached")),
        json!({
            "session": { "provider": "rex", "token": "hal-1:pane-1" },
            "folder": "/nonexistent-remote/srv/api/src",
            "checkout": "/nonexistent-remote/srv/api",
            "program": "claude",
            "restore": { "argv": ["/usr/bin/space-rex", "attach", "hal-1:pane-1"] }
        })
        .to_string(),
    )
    .unwrap();

    let rows = env.ls_json();
    let remote = rows.iter().find(|r| r["id"] == id).unwrap();
    assert_eq!(remote["label"], "api");
    assert_eq!(remote["folder"], "/nonexistent-remote/srv/api");

    // Passing an explicit local dir still keeps that local folder for the space.
    let pinned_dir = env.dir("pinned-local");
    let created_explicit: Value = serde_json::from_str(&env.ok(&[
        "new",
        pinned_dir.to_str().unwrap(),
        "--silent",
        "--json",
        "--exec",
        "--",
        "space-rex",
        "attach",
        "hal-1:pane-2",
    ]))
    .unwrap();
    let id2 = created_explicit["id"].as_str().unwrap();
    let win2 = created_explicit["window"].as_str().unwrap();
    let pid2 = 1000 + u32::from_str_radix(win2.trim_start_matches("0x"), 16).unwrap();

    fs::write(
        env.cwds().join(format!("{pid2}.attached")),
        json!({
            "session": { "provider": "rex", "token": "hal-1:pane-2" },
            "folder": "/nonexistent-remote/srv/api/src",
            "checkout": "/nonexistent-remote/srv/api",
            "program": "claude",
            "restore": { "argv": ["/usr/bin/space-rex", "attach", "hal-1:pane-2"] }
        })
        .to_string(),
    )
    .unwrap();

    let rows = env.ls_json();
    let pinned = rows.iter().find(|r| r["id"] == id2).unwrap();
    assert_eq!(pinned["label"], "api");
    assert_eq!(pinned["folder"], pinned_dir.to_str().unwrap());

    // Writing `windows/<pid>.json` at startup with `folder: None` (before
    // connecting, while the process's cwd is an existing local dir) must not
    // lock the space's folder to that local dir once the remote folder arrives.
    let created_connecting: Value = serde_json::from_str(&env.ok(&[
        "new",
        "--silent",
        "--json",
        "--exec",
        "--",
        "space-rex",
        "attach",
        "hal-1:pane-3",
    ]))
    .unwrap();
    let id3 = created_connecting["id"].as_str().unwrap();
    let win3 = created_connecting["window"].as_str().unwrap();
    let pid3 = 1000 + u32::from_str_radix(win3.trim_start_matches("0x"), 16).unwrap();

    // Process's own cwd is the focused local folder, and startup attached state
    // only reports `session` before connecting.
    std::os::unix::fs::symlink(&local_app, env.cwds().join(pid3.to_string())).unwrap();
    fs::write(
        env.cwds().join(format!("{pid3}.attached")),
        json!({
            "session": { "provider": "rex", "token": "hal-1:pane-3" }
        })
        .to_string(),
    )
    .unwrap();

    let rows = env.ls_json();
    let connecting = rows.iter().find(|r| r["id"] == id3).unwrap();
    assert_eq!(connecting["label"], id3);
    assert!(connecting["folder"].is_null());

    // Once connected, the remote checkout cleanly becomes the space's folder.
    fs::write(
        env.cwds().join(format!("{pid3}.attached")),
        json!({
            "session": { "provider": "rex", "token": "hal-1:pane-3" },
            "folder": "/nonexistent-remote/srv/api/src",
            "checkout": "/nonexistent-remote/srv/api",
            "program": "claude",
            "restore": { "argv": ["/usr/bin/space-rex", "attach", "hal-1:pane-3"] }
        })
        .to_string(),
    )
    .unwrap();

    let rows = env.ls_json();
    let connected = rows.iter().find(|r| r["id"] == id3).unwrap();
    assert_eq!(connected["label"], "api");
    assert_eq!(connected["folder"], "/nonexistent-remote/srv/api");
}

#[test]
fn restore_finished_refreshes_background_space_sessions_before_firing() {
    let env = Env::new();
    let app = env.dir("app");
    env.add_terminal("s1:1", &app);
    let bg = env.add_terminal("s2:1", &app);
    let bg_pid = 1000 + u32::from_str_radix(bg.trim_start_matches("0x"), 16).unwrap();
    env.set_active("s1:1");

    // Simulate a restore in progress where the background space's attach client
    // hasn't written `windows/<pid>.json` yet when `watch` first starts.
    let restoring = env.root.path().join("run/omarchy-spaces/restoring");
    fs::create_dir_all(restoring.parent().unwrap()).unwrap();
    let pid = std::process::id();
    let started = space_session::process_started(pid).unwrap();
    fs::write(&restoring, format!("{pid} {started}\n")).unwrap();

    let watch = Watch::start(&env);
    let stream = Watch::run(env.command(&["events"]));
    let snap = stream.next_state(Duration::from_secs(3));
    assert_eq!(snap["type"], "snapshot");
    assert_eq!(snap["restoring"], true);
    let s2 = snap["spaces"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["id"] == "s2")
        .unwrap();
    assert!(terminals(s2)[0].get("session").is_none());

    // Now the background attach client reports its session and restore ends —
    // with no Hyprland events and well before `watch`'s 2s `SLOW` tick.
    fs::write(
        env.cwds().join(format!("{bg_pid}.attached")),
        json!({
            "session": { "provider": "rex", "token": "hal-1:bg" },
            "folder": "/nonexistent-remote/srv/bg",
            "program": "claude",
            "restore": { "argv": ["/usr/bin/space-rex", "attach", "hal-1:bg"] }
        })
        .to_string(),
    )
    .unwrap();
    fs::remove_file(&restoring).unwrap();

    let deadline = Instant::now() + Duration::from_millis(1500);
    let mut saw_bg_session = false;
    loop {
        let left = deadline
            .checked_duration_since(Instant::now())
            .expect("never saw restore.finished before SLOW tick");
        let ev = stream.next_state(left);
        if ev["type"] == "space.changed"
            && ev["space"]["id"] == "s2"
            && terminals(&ev["space"])[0]["session"]
                == json!({ "provider": "rex", "token": "hal-1:bg" })
        {
            saw_bg_session = true;
        } else if ev["type"] == "restore.finished" {
            assert!(
                saw_bg_session,
                "background space's session should be published before restore.finished"
            );
            break;
        }
    }

    drop(stream);
    drop(watch);
}

#[test]
fn events_reports_restoring_at_login_before_auto_restore_starts() {
    let env = Env::new();
    let app = env.dir("app");
    let state = env.home().join(".local/state/omarchy-spaces");
    fs::create_dir_all(&state).unwrap();
    let saved = json!({
        "instance": "before",
        "spaces": [{
            "name": "Work",
            "windows": [{ "tab": 1, "terminal": { "folder": app } }]
        }]
    });
    fs::write(state.join("session.json"), saved.to_string()).unwrap();

    // `space watch` starts before `space restore --auto` has launched: its
    // initial `space events` snapshot already reports `restoring: true`.
    let watch = Watch::start(&env);
    let stream = Watch::run(env.command(&["events"]));
    let snap = stream.next_state(Duration::from_secs(3));
    assert_eq!(snap["type"], "snapshot");
    assert_eq!(snap["restoring"], true);

    // Once `space restore --auto` runs and finishes, the restored space appears
    // and `restore.finished` fires without any premature gap.
    env.ok(&["restore", "--auto"]);
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut saw_work = false;
    loop {
        let left = deadline
            .checked_duration_since(Instant::now())
            .expect("never saw restore.finished after auto-restore");
        let ev = stream.next_state(left);
        assert_ne!(
            ev["type"], "restore.started",
            "should stay restoring continuously from startup until restore.finished"
        );
        if (ev["type"] == "space.created" || ev["type"] == "space.changed")
            && ev["space"]["label"] == "Work"
        {
            saw_work = true;
        } else if ev["type"] == "restore.finished" {
            assert!(
                saw_work,
                "restored space should arrive before restore.finished"
            );
            break;
        }
    }
    drop(stream);
    drop(watch);

    // With `[restore] enabled = false`, a waiting session does not hold `restoring`.
    let env_off = Env::new();
    let app_off = env_off.dir("app");
    let state_off = env_off.home().join(".local/state/omarchy-spaces");
    fs::create_dir_all(&state_off).unwrap();
    fs::write(
        state_off.join("session.json"),
        json!({
            "instance": "before",
            "spaces": [{
                "name": "Work",
                "windows": [{ "tab": 1, "terminal": { "folder": app_off } }]
            }]
        })
        .to_string(),
    )
    .unwrap();
    env_off.write_config("[restore]\nenabled = false\n");

    let watch_off = Watch::start(&env_off);
    let stream_off = Watch::run(env_off.command(&["events"]));
    let snap_off = stream_off.next_state(Duration::from_secs(3));
    assert_eq!(snap_off["type"], "snapshot");
    assert_eq!(snap_off["restoring"], false);
    drop(stream_off);
    drop(watch_off);
}

/// What a `[new_space]` or `[new_tab]` command that notes where it ran wrote
/// to `hook`, once it has: it runs on its own, after `space` is done.
fn hook_lines(env: &Env, count: usize) -> Vec<String> {
    let file = env.home().join("hook");
    let mut lines = Vec::new();
    for _ in 0..100 {
        let text = fs::read_to_string(&file).unwrap_or_default();
        lines = text.lines().map(str::to_string).collect();
        if lines.len() >= count && text.ends_with('\n') {
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }
    lines
}

const NOTE: &str =
    r#"printf '%s|%s|%s|%s\n' "$SPACE_ID" "$SPACE_DIR" "$SPACE_TAB" "$PWD" >> "$HOME/hook""#;

#[test]
fn a_new_space_runs_the_command_from_the_config_in_its_folder() {
    let env = Env::new();
    let alex = env.dir("Projects/alex");
    env.add_terminal("1", &alex);
    env.write_config(&format!("[new_space]\ncommand = '''{NOTE}'''\n"));

    let out = env.ok(&["new", alex.to_str().unwrap()]);
    assert_eq!(out, "Opened a space in ~/Projects/alex\n");
    let here = alex.display();
    assert_eq!(hook_lines(&env, 1), [format!("s1|{here}|s1:1|{here}")]);

    // You went to the new space first, and no terminal was opened in its
    // place. Hyprland ran the command, with its windows placed there.
    assert_eq!(env.active(), "s1:1");
    assert_eq!(env.launched(0), Vec::<String>::new());
    let dispatched = env.dispatched();
    let ran = dispatched
        .iter()
        .position(|d| d.contains("exec_cmd"))
        .unwrap();
    assert_eq!(
        dispatched[ran - 1],
        r#"hl.dsp.focus({ workspace = "name:s1:1" })"#
    );
    assert!(dispatched[ran].contains(r#"workspace = "name:s1:1 silent""#));
    // Nothing turns its windows' animations back on, so they keep them.
    assert!(!dispatched[ran].contains("no_anim"));
    let rows = env.ls_json();
    assert_eq!(rows[1]["id"], "s1");
    assert_eq!(rows[1]["active"], true);
    assert_eq!(rows[1]["folder"], here.to_string());
}

#[test]
fn an_empty_new_space_command_opens_an_empty_space() {
    let env = Env::new();
    let alex = env.dir("Projects/alex");
    env.write_config("[new_space]\ncommand = \"\"\n");

    env.ok(&["new", alex.to_str().unwrap()]);
    assert_eq!(env.active(), "s1:1");
    assert_eq!(env.windows(), Vec::<String>::new());
    assert_eq!(env.launched(0), Vec::<String>::new());
    let rows = env.ls_json();
    assert_eq!(rows[1]["id"], "s1");
    assert_eq!(rows[1]["active"], true);
    assert_eq!(rows[1]["windows"].as_array().unwrap().len(), 0);

    // Another space doesn't take its id while you are still on it.
    env.ok(&["new", alex.to_str().unwrap()]);
    assert_eq!(env.active(), "s2:1");
}

#[test]
fn a_command_after_new_wins_over_the_config_and_so_does_silent() {
    let env = Env::new();
    let alex = env.dir("Projects/alex");
    env.write_config(&format!("[new_space]\ncommand = '''{NOTE}'''\n"));

    env.ok(&["new", alex.to_str().unwrap(), "--", "htop"]);
    assert_eq!(env.launched(1), [alex.display().to_string()]);
    env.ok(&["new", alex.to_str().unwrap(), "--exec", "--", "htop"]);
    env.ok(&["new", alex.to_str().unwrap(), "--silent"]);
    assert_eq!(env.launched(3).len(), 3, "each opened its terminal");
    thread::sleep(Duration::from_millis(300));
    assert_eq!(hook_lines(&env, 0), Vec::<String>::new());
}

#[test]
fn without_the_setting_a_new_space_opens_the_terminal() {
    let env = Env::new();
    let alex = env.dir("Projects/alex");
    env.write_config("[new_tab]\ncommand = \"\"\n");

    env.ok(&["new", alex.to_str().unwrap()]);
    assert_eq!(env.launched(1), [alex.display().to_string()]);
    assert_eq!(env.windows(), ["s1:1"]);
}

#[test]
fn a_new_tab_runs_the_command_from_the_config_with_its_own_id() {
    let env = Env::new();
    let alex = env.dir("Projects/alex");
    env.add_terminal("s1:1", &alex);
    env.set_active("s1:1");
    env.write_config(&format!("[new_tab]\ncommand = '''{NOTE}'''\n"));

    env.ok(&["tab", "new"]);
    let here = alex.display();
    assert_eq!(hook_lines(&env, 1), [format!("s1|{here}|s1:2|{here}")]);
    assert_eq!(env.active(), "s1:2");
    assert_eq!(env.launched(0), Vec::<String>::new());

    // Its folder can be another's, and a command after it is the one that
    // runs: the hook doesn't run again.
    let other = env.dir("Projects/other");
    env.ok(&["tab", "new", "--dir", other.to_str().unwrap(), "--", "htop"]);
    assert_eq!(env.launched(1), [other.display().to_string()]);
    thread::sleep(Duration::from_millis(300));
    assert_eq!(hook_lines(&env, 0).len(), 1, "only the first ran the hook");
}

#[test]
fn an_empty_new_tab_command_opens_an_empty_tab() {
    let env = Env::new();
    let alex = env.dir("Projects/alex");
    env.add_terminal("s1:1", &alex);
    env.set_active("s1:1");
    env.write_config("[new_tab]\ncommand = \"\"\n");

    env.ok(&["tab", "new"]);
    assert_eq!(env.active(), "s1:2");
    assert_eq!(env.launched(0), Vec::<String>::new());
    assert_eq!(env.windows(), ["s1:1"]);
}

#[test]
fn shell_runs_configured_wrapper_and_falls_back_when_missing() {
    use std::os::unix::fs::PermissionsExt;

    let env = Env::new();
    let custom = env.home().join("my-shell");
    fs::write(
        &custom,
        "#!/bin/sh\nprintf 'CUSTOM:%s:%s' \"${SPACE_ID:-}\" \"${SPACES_RUN:-}\"\nfor a in \"$@\"; do printf '|%s' \"$a\"; done\nprintf '\\n'\n",
    )
    .unwrap();
    fs::set_permissions(&custom, fs::Permissions::from_mode(0o755)).unwrap();

    let companion_dir = env.home().join("companions");
    fs::create_dir_all(&companion_dir).unwrap();
    let companion = companion_dir.join("space-demo");
    fs::write(
        &companion,
        "#!/bin/sh\nprintf 'COMPANION:%s' \"${SPACE_ID:-}\"\nfor a in \"$@\"; do printf '|%s' \"$a\"; done\nprintf '\\n'\n",
    )
    .unwrap();
    fs::set_permissions(&companion, fs::Permissions::from_mode(0o755)).unwrap();

    let fallback = env.home().join("fallback-shell");
    fs::write(&fallback, "#!/bin/sh\necho FALLBACK\n").unwrap();
    fs::set_permissions(&fallback, fs::Permissions::from_mode(0o755)).unwrap();

    let path_with_companion = format!(
        "{}:{}",
        companion_dir.display(),
        std::env::var("PATH").unwrap_or_default()
    );

    // 1. `[terminal] wrapper = ["space", "demo", "shell"]` resolves `space-demo shell`.
    env.write_config("[terminal]\nwrapper = [\"space\", \"demo\", \"shell\"]\n");
    let out = env
        .command(&["shell"])
        .env("PATH", &path_with_companion)
        .env("SHELL", &fallback)
        .env("SPACE_ID", "s7")
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "COMPANION:s7|shell\n");

    let out = env
        .command(&["shell", "--in-shell", "--", "claude", "--model", "opus"])
        .env("PATH", &path_with_companion)
        .env("SHELL", &fallback)
        .env("SPACE_ID", "s7")
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "COMPANION:s7|shell|--|claude|--model|opus\n"
    );

    // A missing companion in `["space", "<missing>", "shell"]` warns and falls back to `$SHELL`.
    env.write_config("[terminal]\nwrapper = [\"space\", \"missing\", \"shell\"]\n");
    let out = env
        .command(&["shell"])
        .env("PATH", &path_with_companion)
        .env("SHELL", &fallback)
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "FALLBACK\n");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("falling back to $SHELL"),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    // 2. Any other `[terminal] wrapper = [...]` runs as given in place of `$SHELL`.
    env.write_config(&format!(
        "[terminal]\nwrapper = [\"{}\", \"--flag\"]\n",
        custom.display()
    ));
    let out = env
        .command(&["shell"])
        .env("SHELL", &fallback)
        .env("SPACE_ID", "s7")
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "CUSTOM:s7:|--flag\n");

    // With `--in-shell -- <cmd...>`, the wrapper gets `<wrapper...> -- <argv...>` and never sees `SPACES_RUN`.
    let out = env
        .command(&["shell", "--in-shell", "--", "claude", "--model", "opus"])
        .env("SHELL", &fallback)
        .env("SPACE_ID", "s7")
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "CUSTOM:s7:|--flag|--|claude|--model|opus\n"
    );

    // 3. Direct `space shell -- <cmd...>` (and internal `SPACES_RUN` without `--in-shell`) bypasses `[terminal] wrapper`.
    let out = env
        .command(&["shell", "--", "/bin/echo", "DIRECT"])
        .env("SHELL", &fallback)
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "DIRECT\n");

    let out = env
        .command(&["shell"])
        .env("SHELL", &fallback)
        .env("SPACES_RUN", r#"["/bin/echo","DIRECT_ENV"]"#)
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "DIRECT_ENV\n");

    // 4. A missing `[terminal] wrapper` warns and falls back to `$SHELL` instead of failing.
    env.write_config("[terminal]\nwrapper = [\"definitely-missing-companion-binary\"]\n");
    let out = env
        .command(&["shell"])
        .env("SHELL", &fallback)
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "FALLBACK\n");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("falling back to $SHELL"),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn external_subcommand_dispatches_to_companion_binary() {
    use std::os::unix::fs::PermissionsExt;

    let tmp = tempfile::tempdir().unwrap();
    let bin_dir = tmp.path().join("bin");
    fs::create_dir_all(&bin_dir).unwrap();
    let plugin = bin_dir.join("space-demo");
    fs::write(
        &plugin,
        "#!/bin/sh\nprintf 'DEMO'\nfor a in \"$@\"; do printf '|%s' \"$a\"; done\nprintf '\\n'\nexit 7\n",
    )
    .unwrap();
    fs::set_permissions(&plugin, fs::Permissions::from_mode(0o755)).unwrap();

    let path = format!(
        "{}:{}",
        bin_dir.display(),
        std::env::var("PATH").unwrap_or_default()
    );

    // `space demo ...` execs `space-demo ...` and preserves args (including `--help`) and exit status.
    let out = isolated_space(tmp.path())
        .env("PATH", &path)
        .args(["demo", "ls", "--help", "--flag", "val"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(7));
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "DEMO|ls|--help|--flag|val\n"
    );

    // Unknown subcommand with no `space-<name>` exits 2 with clap-style error.
    let out = isolated_space(tmp.path())
        .env("PATH", &path)
        .args(["definitely-not-a-subcommand"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert!(
        String::from_utf8_lossy(&out.stderr)
            .contains("unrecognized subcommand 'definitely-not-a-subcommand'"),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn space_shell_pty_tracks_osc_7577_and_local_osc7_and_ignores_spoofed_output() {
    use std::io::Read;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::fs::PermissionsExt;
    use std::process::Stdio;

    let tmp = tempfile::tempdir().unwrap();
    let run_dir = tmp.path().join("run");
    let local_dir = tmp.path().join("local-project");
    fs::create_dir_all(&run_dir).unwrap();
    fs::create_dir_all(&local_dir).unwrap();
    let seen_file = tmp.path().join("seen-report.json");
    let spoof_seen_file = tmp.path().join("spoof-report.json");

    // Child script:
    // 1. Prints a spoofed OSC 7577 (wrong token, like `cat` of a file) -> must NOT create a record.
    // 2. Prints a remote OSC 7 (`file://other-host/srv/api`) -> must NOT set folder.
    // 3. Prints a local OSC 7 (`file://localhost/<local_dir>`) -> sets folder.
    // 4. Spawns a subshell (`sh -c ...`) implementing `resume-wrap ssh hal-1` -> sets `restore` with `in_shell: true`.
    let script = tmp.path().join("osc-test.sh");
    fs::write(
        &script,
        format!(
            r#"#!/bin/sh
set -eu
ADAPTER_PID=$(awk '{{print $4}}' /proc/$$/stat)
REPORT="{run_dir}/omarchy-spaces/windows/$ADAPTER_PID.json"

# 1. Spoofed report (wrong token) + remote OSC 7.
printf '\033]7577;pid=%s:time=%s:argv=bm9wZQ==:mac=0000000000000000000000000000000000000000000000000000000000000000\033\\' "$$" "$(date +%s)"
printf '\033]7;file://definitely-remote-host/srv/api\033\\'
sleep 0.15
if [ -f "$REPORT" ]; then
  cp "$REPORT" "{spoof}"
fi

# 2. Local OSC 7 + real signed OSC 7577 from a child process (simulating resume-wrap inside shell).
printf '\033]7;file://localhost{local_dir}\033\\'
sh -c '
  args=$(for a in resume-wrap ssh hal-1; do printf "%s" "$a" | base64 | tr -d "\n"; echo; done | paste -sd, -)
  body=$(printf "pid=%s:time=%s:argv=%s" "$$" "$(date +%s)" "$args")
  mac=$(printf "%s:%s" "$body" "$OSC7577_TOKEN" | sha256sum | cut -c1-64)
  printf "\033]7577;%s:mac=%s\033\\" "$body" "$mac"
  for i in $(seq 1 40); do
    if [ -f "$1" ] && grep -q "resume-wrap" "$1"; then
      cp "$1" "$2"
      exit 0
    fi
    sleep 0.05
  done
  exit 1
' _ "$REPORT" "{seen}"
"#,
            run_dir = run_dir.display(),
            local_dir = local_dir.display(),
            spoof = spoof_seen_file.display(),
            seen = seen_file.display(),
        ),
    )
    .unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();

    let mut master_fd = -1;
    let mut slave_fd = -1;
    assert_eq!(
        unsafe {
            libc::openpty(
                &mut master_fd,
                &mut slave_fd,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        },
        0
    );
    let master = unsafe { OwnedFd::from_raw_fd(master_fd) };
    let slave = unsafe { OwnedFd::from_raw_fd(slave_fd) };
    let dup = |fd| unsafe { OwnedFd::from_raw_fd(libc::dup(fd)) };

    let mut child = isolated_space(tmp.path())
        .args(["shell", "--"])
        .arg(&script)
        .env("XDG_RUNTIME_DIR", &run_dir)
        .stdin(Stdio::from(dup(slave.as_raw_fd())))
        .stdout(Stdio::from(dup(slave.as_raw_fd())))
        .stderr(Stdio::from(dup(slave.as_raw_fd())))
        .spawn()
        .unwrap();
    drop(slave);

    let mut outer_file = std::fs::File::from(master);
    let mut outer_output = Vec::new();
    let _ = outer_file.read_to_end(&mut outer_output);

    let exit = child.wait().unwrap();
    assert!(exit.success(), "child script failed: {exit:?}");
    assert!(
        !spoof_seen_file.exists(),
        "spoofed OSC 7577 and remote OSC 7 must not write a report"
    );

    let report: Value = serde_json::from_str(&fs::read_to_string(&seen_file).unwrap()).unwrap();
    assert_eq!(
        report["folder"],
        json!(local_dir.to_string_lossy().as_ref())
    );
    assert_eq!(
        report["restore"],
        json!({ "argv": ["resume-wrap", "ssh", "hal-1"], "in_shell": true })
    );
}

#[test]
fn osc_7577_record_takes_precedence_over_agent_conversation_and_restores() {
    let env = Env::new();
    let app = env.dir("app");
    let w1 = env.add_terminal("s1:1", &app);
    let pid1 = 1000 + u32::from_str_radix(w1.trim_start_matches("0x"), 16).unwrap();

    // Terminal has BOTH an agent conversation fallback AND an OSC 7577 restore
    // record (plus agent status). OSC 7577 must take precedence for restore
    // while keeping agent status intact.
    fs::write(env.cwds().join(format!("{pid1}.agent")), "working").unwrap();
    fs::write(
        env.cwds().join(format!("{pid1}.conversation")),
        json!({
            "agent": "claude",
            "id": "be6fb713-2beb-4233-86c2-266ee407ec56",
            "folder": app.to_string_lossy().as_ref(),
        })
        .to_string(),
    )
    .unwrap();
    fs::write(
        env.cwds().join(format!("{pid1}.window")),
        json!({
            "restore": {
                "argv": ["pi", "--session", "abc123"],
                "in_shell": true,
                "cwd": app.to_string_lossy().as_ref(),
            },
        })
        .to_string(),
    )
    .unwrap();

    // Verify agent status is still reported.
    let ls = env.ls_json();
    let s1 = ls.iter().find(|s| s["id"] == "s1").unwrap();
    assert_eq!(s1["status"], "working");

    // Let `space watch` save session.json.
    let watch = Watch::run(env.command(&["watch"]));
    let _ = watch.next_state(Duration::from_secs(3));
    let session_path = env.state().join("session.json");
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline && !session_path.exists() {
        thread::sleep(Duration::from_millis(50));
    }
    drop(watch);

    let mut saved: Value =
        serde_json::from_str(&fs::read_to_string(&session_path).unwrap()).unwrap();
    let term = &saved["spaces"][0]["windows"][0]["terminal"];
    assert_eq!(
        term["restore"],
        json!({
            "argv": ["pi", "--session", "abc123"],
            "in_shell": true,
            "cwd": app.to_string_lossy().as_ref(),
        })
    );
    assert_eq!(
        term["conversation"],
        Value::Null,
        "OSC 7577 restore should supersede fallback conversation"
    );

    // Simulate Hyprland restart and restore.
    env.close_window(&w1);
    saved["instance"] = json!("older-hypr");
    fs::write(&session_path, serde_json::to_string_pretty(&saved).unwrap()).unwrap();

    let out = env.ok(&["restore"]);
    assert!(out.contains("Restored 1 space"), "{out}");
    let ran = fs::read_to_string(env.home().join("ran")).unwrap();
    assert!(
        ran.lines()
            .last()
            .unwrap()
            .ends_with(" shell --in-shell --resume"),
        "expected in-shell resume, got: {ran}"
    );
    let runs = fs::read_to_string(env.home().join("runs")).unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(runs.lines().last().unwrap()).unwrap(),
        json!(["pi", "--session", "abc123"])
    );
}

#[test]
fn non_terminal_windows_appear_in_ls_events_and_window_ls_with_session() {
    let env = Env::new();
    let app = env.dir("app");
    let term_addr = env.add_terminal("s1:1", &app);
    let browser_addr = env.add_window("s1:2");
    let browser_pid =
        1000 + u32::from_str_radix(browser_addr.trim_start_matches("0x"), 16).unwrap();
    env.hypr
        .lock()
        .unwrap()
        .classes
        .insert(2, "chromium".to_string());
    env.set_active("s1:1");

    // Non-terminal window writes its own report (`windows/<pid>.json`) with `session`.
    fs::write(
        env.cwds().join(format!("{browser_pid}.window")),
        json!({
            "session": { "provider": "rex", "token": "block:browser-1" }
        })
        .to_string(),
    )
    .unwrap();

    // 1. `space ls --json` includes both windows in `windows`, and only the
    //    terminal has a `terminal`.
    let ls = env.ls_json();
    let s1 = ls.iter().find(|s| s["id"] == "s1").unwrap();
    assert_eq!(terminals(s1).len(), 1);
    assert_eq!(terminals(s1)[0]["address"], term_addr);
    let windows = s1["windows"].as_array().unwrap();
    assert_eq!(windows.len(), 2);
    let browser_item = windows
        .iter()
        .find(|w| w["address"] == browser_addr)
        .expect("browser window in s1.windows");
    assert_eq!(browser_item["tab"], "s1:2");
    assert_eq!(browser_item["class"], "chromium");
    assert!(
        browser_item.get("title").is_none(),
        "space.windows omits volatile window titles"
    );
    assert_eq!(
        browser_item["session"],
        json!({ "provider": "rex", "token": "block:browser-1" })
    );

    // 2. `space window ls --json` also exposes the non-terminal window's `session`.
    let win_ls: Value = serde_json::from_str(&env.ok(&["window", "ls", "--json"])).unwrap();
    let win_item = win_ls["windows"]
        .as_array()
        .unwrap()
        .iter()
        .find(|w| w["address"] == browser_addr)
        .unwrap();
    assert_eq!(
        win_item["session"],
        json!({ "provider": "rex", "token": "block:browser-1" })
    );

    // 3. Updating a window's title does not emit `space.changed`; updating its
    //    session emits `space.changed` with `"windows"` in `changed`.
    let watch = Watch::run(env.command(&["watch"]));
    let _ = watch.next_state(Duration::from_secs(3));
    let stream = Watch::run(env.command(&["events"]));
    let snap = stream.next_state(Duration::from_secs(3));
    assert_eq!(snap["version"], 2);
    assert_eq!(snap["type"], "snapshot");

    // Rename the terminal window's title (tab 1's label comes from its shell,
    // not its title, so a title change must not trigger `space.changed`).
    env.title_window(&term_addr, "terminal", "spinner 42%");
    env.event("windowtitlev2>>1,spinner 42%");
    assert!(
        stream
            .lines
            .recv_timeout(Duration::from_millis(350))
            .is_err(),
        "title-only window change should not emit space.changed"
    );

    fs::write(
        env.cwds().join(format!("{browser_pid}.window")),
        json!({
            "session": { "provider": "rex", "token": "block:browser-2" }
        })
        .to_string(),
    )
    .unwrap();

    let deadline = Instant::now() + Duration::from_secs(5);
    let mut saw_windows_changed = false;
    while Instant::now() < deadline {
        if let Ok(line) = stream.lines.recv_timeout(Duration::from_millis(300))
            && let Ok(ev) = serde_json::from_str::<Value>(&line)
            && ev["type"] == "space.changed"
            && ev["space"]["id"] == "s1"
            && ev["changed"]
                .as_array()
                .is_some_and(|c| c.iter().any(|k| k == "windows"))
        {
            let updated = ev["space"]["windows"]
                .as_array()
                .unwrap()
                .iter()
                .find(|w| w["address"] == browser_addr)
                .unwrap();
            if updated["session"]["token"] == "block:browser-2" {
                saw_windows_changed = true;
                break;
            }
        }
    }
    assert!(
        saw_windows_changed,
        "expected space.changed with 'windows' when non-terminal session updated"
    );
    drop(stream);
    drop(watch);
}
