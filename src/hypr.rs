//! A client for Hyprland's IPC socket, the same one `hyprctl` talks to.
//!
//! Talking to the socket directly instead of shelling out to `hyprctl` keeps
//! a keypress to about a millisecond. Hyprland 0.56 is configured in Lua, and
//! its `dispatch` request takes a Lua expression, which it wraps in
//! `hl.dispatch(...)`.

use std::env;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::mpsc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer};

/// Hyprland 0.57+ omits `id` for named workspaces (`s1:1`, etc.).
fn nullable_i64<'de, D: Deserializer<'de>>(deserializer: D) -> std::result::Result<i64, D::Error> {
    Ok(Option::<i64>::deserialize(deserializer)?.unwrap_or(0))
}

#[derive(Debug, Clone, Deserialize)]
pub struct Workspace {
    #[serde(default, deserialize_with = "nullable_i64")]
    pub id: i64,
    /// What a selector like `name:s1:2` matches. A named workspace is made
    /// with its name as its address, and a rename (`space renumber`) changes
    /// the name only. Hyprland 0.57+.
    #[serde(default)]
    pub address: String,
    pub name: String,
    #[serde(default)]
    pub windows: u32,
    /// The monitor it's on, by name.
    #[serde(default)]
    pub monitor: String,
    /// The layout its windows are tiled by.
    #[serde(default, rename = "tiledLayout")]
    pub layout: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Client {
    #[serde(default)]
    pub address: String,
    #[serde(default)]
    pub pid: i64,
    pub workspace: WorkspaceRef,
    #[serde(default)]
    pub class: String,
    #[serde(default)]
    pub title: String,
    /// In hex; goes up with each window opened.
    #[serde(default, rename = "stableId")]
    pub stable_id: String,
    #[serde(default)]
    pub at: (i32, i32),
    #[serde(default)]
    pub size: (i32, i32),
    #[serde(default)]
    pub floating: bool,
    /// 0 when it isn't, 1 maximized, 2 fullscreen.
    #[serde(default)]
    pub fullscreen: u8,
    /// The windows it's grouped with, itself included.
    #[serde(default)]
    pub grouped: Vec<String>,
    /// How long ago it had focus: 0 for the one that has it.
    #[serde(default, rename = "focusHistoryID")]
    pub focus: i64,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Monitor {
    pub name: String,
    pub x: i32,
    pub y: i32,
    pub width: f64,
    pub height: f64,
    pub scale: f64,
    /// Turned a quarter when odd.
    #[serde(default)]
    pub transform: u8,
    /// Whether it's the one you are on.
    #[serde(default)]
    pub focused: bool,
    /// How many frames it shows a second.
    #[serde(default, rename = "refreshRate")]
    pub refresh: f64,
    /// The workspace it shows.
    #[serde(default, rename = "activeWorkspace")]
    pub shows: Option<WorkspaceRef>,
}

impl Client {
    /// Goes up with each window opened.
    pub fn opened(&self) -> u64 {
        u64::from_str_radix(&self.stable_id, 16).unwrap_or(0)
    }
}

impl Monitor {
    /// Its size in logical pixels.
    pub fn size(&self) -> (i32, i32) {
        let scale = if self.scale > 0.0 { self.scale } else { 1.0 };
        let (w, h) = (self.width / scale, self.height / scale);
        let (w, h) = (w.round() as i32, h.round() as i32);
        if self.transform % 2 == 1 {
            (h, w)
        } else {
            (w, h)
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct WorkspaceRef {
    #[serde(default, deserialize_with = "nullable_i64")]
    pub id: i64,
    pub name: String,
}

/// What Hyprland has, as of one moment.
#[derive(Debug)]
pub struct Everything {
    pub monitors: Vec<Monitor>,
    pub workspaces: Vec<Workspace>,
    pub clients: Vec<Client>,
}

pub struct Hypr {
    /// Different each time Hyprland starts.
    pub instance: String,
    socket: PathBuf,
}

impl Hypr {
    /// The running Hyprland instance, from `HYPRLAND_INSTANCE_SIGNATURE`.
    pub fn from_env() -> Result<Self> {
        let signature = env::var("HYPRLAND_INSTANCE_SIGNATURE")
            .ok()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                anyhow!("Hyprland isn't running (HYPRLAND_INSTANCE_SIGNATURE is unset)")
            })?;
        let runtime = env::var_os("XDG_RUNTIME_DIR")
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(format!("/run/user/{}", current_uid())));
        Ok(Self {
            socket: runtime.join("hypr").join(&signature).join(".socket.sock"),
            instance: signature,
        })
    }

    /// Hyprland's events (`openwindow>>...`), one line each, read on a
    /// thread of their own. The channel closes when Hyprland does.
    pub fn events(&self) -> Result<mpsc::Receiver<String>> {
        let path = self.socket.with_file_name(".socket2.sock");
        let stream = UnixStream::connect(&path)
            .with_context(|| format!("can't reach Hyprland's events at {}", path.display()))?;
        let (send, receive) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stream).lines() {
                let Ok(line) = line else { break };
                if send.send(line).is_err() {
                    break;
                }
            }
        });
        Ok(receive)
    }

    /// Sends one request and returns Hyprland's reply.
    pub fn request(&self, request: &str) -> Result<String> {
        let mut stream = UnixStream::connect(&self.socket)
            .with_context(|| format!("can't reach Hyprland at {}", self.socket.display()))?;
        stream.set_read_timeout(Some(Duration::from_secs(2)))?;
        stream.set_write_timeout(Some(Duration::from_secs(2)))?;
        stream.write_all(request.as_bytes())?;
        let mut reply = String::new();
        stream
            .read_to_string(&mut reply)
            .with_context(|| format!("no reply from Hyprland to '{request}'"))?;
        Ok(reply)
    }

    fn query<T: DeserializeOwned>(&self, what: &str) -> Result<T> {
        let reply = self.request(&format!("j/{what}"))?;
        serde_json::from_str(&reply).with_context(|| {
            format!(
                "unexpected reply from Hyprland to '{what}': {}",
                reply.trim()
            )
        })
    }

    pub fn active_workspace(&self) -> Result<Workspace> {
        self.query("activeworkspace")
    }

    pub fn workspaces(&self) -> Result<Vec<Workspace>> {
        self.query("workspaces")
    }

    pub fn clients(&self) -> Result<Vec<Client>> {
        self.query("clients")
    }

    pub fn monitors(&self) -> Result<Vec<Monitor>> {
        self.query("monitors")
    }

    /// The monitors, workspaces and windows, all as of one moment: Hyprland
    /// answers a batch in one go, so nothing changes between them.
    pub fn everything(&self) -> Result<Everything> {
        let reply = self.request("[[BATCH]]j/monitors;j/workspaces;j/clients")?;
        // The answers follow each other, blank lines between.
        let mut answers = serde_json::Deserializer::from_str(&reply);
        let mut read = || -> serde_json::Result<Everything> {
            Ok(Everything {
                monitors: Deserialize::deserialize(&mut answers)?,
                workspaces: Deserialize::deserialize(&mut answers)?,
                clients: Deserialize::deserialize(&mut answers)?,
            })
        };
        read().context("unexpected reply from Hyprland to a batch")
    }

    /// A word from Hyprland's config, as `general:layout` is.
    pub fn option_word(&self, name: &str) -> Option<String> {
        let option: serde_json::Value = self.query(&format!("getoption {name}")).ok()?;
        Some(option.get("str")?.as_str()?.to_string())
    }

    /// A number from Hyprland's config, `None` when it has none by that name.
    pub fn option(&self, name: &str) -> Option<i32> {
        let option: serde_json::Value = self.query(&format!("getoption {name}")).ok()?;
        let on = option.get("bool").and_then(serde_json::Value::as_bool);
        let number = option.get("int").and_then(serde_json::Value::as_i64);
        on.map(i32::from)
            .or_else(|| number.and_then(|n| i32::try_from(n).ok()))
    }

    /// Runs a Lua script, all of it between two frames.
    pub fn eval(&self, script: &str) -> Result<()> {
        let reply = self.request(&format!("eval {script}"))?;
        let reply = reply.trim();
        if reply == "ok" {
            Ok(())
        } else {
            bail!("Hyprland couldn't run a script: {reply}")
        }
    }

    /// Whether any window has focus. Hyprland answers `{}` when none does.
    pub fn has_active_window(&self) -> Result<bool> {
        let window: serde_json::Value = self.query("activewindow")?;
        Ok(window.get("address").is_some())
    }

    /// The address of the focused window, if a window has focus.
    pub fn active_window_address(&self) -> Result<Option<String>> {
        let window: serde_json::Value = self.query("activewindow")?;
        Ok(window
            .get("address")
            .and_then(serde_json::Value::as_str)
            .map(String::from))
    }

    /// Runs a Lua dispatch expression, such as
    /// `hl.dsp.focus({ workspace = "name:ren:1" })`.
    pub fn dispatch(&self, expression: &str) -> Result<()> {
        let reply = self.request(&format!("dispatch {expression}"))?;
        let reply = reply.trim();
        if reply == "ok" {
            Ok(())
        } else {
            bail!("Hyprland refused `{expression}`: {reply}")
        }
    }

    /// Runs a Lua dispatch expression with `cursor.no_warps` on, so the
    /// pointer stays where it is: for a click, where the pointer jumping to
    /// the window would be in the way.
    pub fn dispatch_no_warp(&self, expression: &str) -> Result<()> {
        self.eval(&without_warps(expression))
            .with_context(|| format!("Hyprland refused `{expression}`"))
    }
}

/// A Lua string literal.
pub fn lua_string(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for c in value.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Hyprland's selector for the workspace called `name`, a tab's: `name:` and
/// its address, which isn't its name once it's been renamed (`name:` alone
/// matches the address, so it would find another workspace, or make a new one
/// by the name). A numbered one is by its number. With no workspace of that
/// name, the selector that makes one.
pub fn selector_for(workspaces: &[Workspace], name: &str) -> String {
    match workspaces.iter().find(|ws| ws.name == name) {
        Some(ws) if ws.id > 0 => ws.id.to_string(),
        Some(ws) if !ws.address.is_empty() => format!("name:{}", ws.address),
        _ if name.bytes().all(|b| b.is_ascii_digit()) => name.to_string(),
        _ => format!("name:{name}"),
    }
}

/// Whether a workspace made by the name `name` would be a new one: no
/// workspace has it as its name, and none a renamed one made by it as its address.
pub fn name_is_free(workspaces: &[Workspace], name: &str) -> bool {
    !workspaces
        .iter()
        .any(|ws| ws.name == name || ws.address == name)
}

/// Focus a workspace by Hyprland selector (`name:ren:1`, `3`), creating it if
/// it doesn't exist.
pub fn focus_workspace(selector: &str) -> String {
    format!("hl.dsp.focus({{ workspace = {} }})", lua_string(selector))
}

/// Lua that dispatches `expression` with `cursor.no_warps` on, so the pointer
/// stays where it is, and then puts it back as it was.
fn without_warps(expression: &str) -> String {
    format!(
        "local no_warps = hl.get_config(\"cursor.no_warps\")\n\
         hl.config({{ cursor = {{ no_warps = true }} }})\n\
         local ok, err = pcall(function() hl.dispatch({expression}) end)\n\
         hl.config({{ cursor = {{ no_warps = no_warps }} }})\n\
         if not ok then error(err) end"
    )
}

/// Move a window to a workspace by selector, and go along with it when
/// `follow`: the one at `address`, whether or not it has focus, or else the
/// focused one. A grouped one takes its group.
pub fn move_window(address: Option<&str>, selector: &str, follow: bool) -> String {
    let window = address
        .map(|address| format!(", window = {}", lua_string(&format!("address:{address}"))))
        .unwrap_or_default();
    format!(
        "hl.dsp.window.move({{ workspace = {}, follow = {follow}{window} }})",
        lua_string(selector)
    )
}

/// Focus the window at `address`. Hyprland shows its workspace first, on the
/// monitor that has it, and the monitor takes the focus.
pub fn focus_window(address: &str) -> String {
    format!(
        "hl.dsp.focus({{ window = {} }})",
        lua_string(&format!("address:{address}"))
    )
}

/// Focus a monitor, by its name.
pub fn focus_monitor(monitor: &str) -> String {
    format!("hl.dsp.focus({{ monitor = {} }})", lua_string(monitor))
}

/// Lua that shows a workspace on the monitor it's on, staying where you are,
/// by the Hyprland part (`hypr/omarchy-spaces.lua`).
pub fn show_workspace(name: &str) -> String {
    format!(
        "local spaces = package.loaded[\"hypr.omarchy-spaces\"]\n\
         if spaces and spaces.internal then spaces.internal.show({}) end",
        lua_string(name)
    )
}

/// Lua that has every monitor follow to the space you are in, if the Hyprland
/// part is loaded (`hypr/omarchy-spaces.lua`).
pub const FOLLOW: &str = "local spaces = package.loaded[\"hypr.omarchy-spaces\"]\n\
     if spaces and spaces.internal then spaces.internal.sync() end";

/// Move a workspace to a monitor, by its name.
pub fn move_workspace(selector: &str, monitor: &str) -> String {
    format!(
        "hl.dsp.workspace.move({{ workspace = {}, monitor = {} }})",
        lua_string(selector),
        lua_string(monitor)
    )
}

/// Rename a workspace: its windows stay as they are.
pub fn rename_workspace(selector: &str, name: &str) -> String {
    format!(
        "hl.dsp.workspace.rename({{ workspace = {}, name = {} }})",
        lua_string(selector),
        lua_string(name)
    )
}

/// Run a shell command, its first window placed on `workspace`, as
/// `name:s1:1 silent`: there, without going there, and drawn whole at once,
/// without its open animation (`animate_again` brings animations back).
pub fn exec_on(command: &str, workspace: &str) -> String {
    format!(
        "hl.dsp.exec_cmd({}, {{ workspace = {}, no_anim = true }})",
        lua_string(command),
        lua_string(workspace)
    )
}

/// `exec_on` with the windows' animations left as they are, for a command
/// whose windows open where you already are, with nothing to bring them back
/// afterwards.
pub fn exec_animated_on(command: &str, workspace: &str) -> String {
    format!(
        "hl.dsp.exec_cmd({}, {{ workspace = {} }})",
        lua_string(command),
        lua_string(workspace)
    )
}

/// Has windows of a class open on `workspace`, as `special:omarchy-spaces-1 silent`,
/// until `enabled` is false, without taking focus, even when they ask for it.
/// Rules with different names can be on at once, and are tracked in Hyprland's
/// Lua state so `disable_rules_with_prefix` can clear leftovers if restore is
/// killed mid-run.
pub fn open_class_on(name: &str, class: &str, workspace: &str, enabled: bool) -> String {
    let name_q = lua_string(name);
    let rule = format!(
        "hl.window_rule({{ name = {name_q}, match = {{ class = {} }}, \
         workspace = {}, no_initial_focus = true, focus_on_activate = false, enabled = {enabled} }})",
        lua_string(class),
        lua_string(workspace)
    );
    if enabled {
        format!(
            "_G.__omarchy_spaces_restore_rules = _G.__omarchy_spaces_restore_rules or {{}}\n\
             _G.__omarchy_spaces_restore_rules[{name_q}] = {rule}"
        )
    } else {
        format!(
            "if _G.__omarchy_spaces_restore_rules then _G.__omarchy_spaces_restore_rules[{name_q}] = nil end\n\
             {rule}"
        )
    }
}

/// Disables any leftover runtime window rules whose name starts with `prefix`
/// (left behind if `space restore` was killed before dropping its rules).
pub fn disable_rules_with_prefix(prefix: &str) -> String {
    format!(
        "local rules = _G.__omarchy_spaces_restore_rules\n\
         if rules then\n\
         for name, rule in pairs(rules) do\n\
         if type(name) == \"string\" and name:sub(1, {}) == {} then\n\
         pcall(function() rule:set_enabled(false) end)\n\
         rules[name] = nil\n\
         end\n\
         end\n\
         end",
        prefix.len(),
        lua_string(prefix)
    )
}

/// Run a shell command.
pub fn exec(command: &str) -> String {
    format!("hl.dsp.exec_cmd({})", lua_string(command))
}

/// Has a window drawn whole at once wherever it goes, as `exec_on` does,
/// until `animate_again`.
pub fn stop_animating(address: &str) -> String {
    format!(
        "hl.dsp.window.set_prop({{ prop = \"no_anim\", value = \"true\", window = {} }})",
        lua_string(&format!("address:{address}"))
    )
}

/// Lets a window placed by `exec_on` animate again, as others do. A value
/// set this way outranks the exec rule. (Lua's `false` reads as missing to
/// Hyprland, so it's the string.)
pub fn animate_again(address: &str) -> String {
    format!(
        "hl.dsp.window.set_prop({{ prop = \"no_anim\", value = \"false\", window = {} }})",
        lua_string(&format!("address:{address}"))
    )
}

/// Ask a window to close, by its address, as `super+w` does: the app can
/// still ask about unsaved work.
pub fn close_window(address: &str) -> String {
    format!(
        "hl.dsp.window.close({{ window = {} }})",
        lua_string(&format!("address:{address}"))
    )
}

fn current_uid() -> u32 {
    // Only reached when XDG_RUNTIME_DIR is unset; read the uid from /proc
    // rather than pulling in libc for one call.
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|status| {
            status
                .lines()
                .find_map(|line| line.strip_prefix("Uid:"))
                .and_then(|ids| ids.split_whitespace().next()?.parse().ok())
        })
        .unwrap_or(1000)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dispatches_without_warps_and_puts_them_back() {
        let lua = without_warps(&focus_workspace("name:ren:1"));
        assert!(lua.starts_with("local no_warps = hl.get_config(\"cursor.no_warps\")\n"));
        assert!(lua.contains(
            r#"pcall(function() hl.dispatch(hl.dsp.focus({ workspace = "name:ren:1" })) end)"#
        ));
        assert!(lua.contains("hl.config({ cursor = { no_warps = no_warps } })"));
        assert!(lua.ends_with("if not ok then error(err) end"));
    }

    #[test]
    fn builds_dispatch_expressions() {
        assert_eq!(
            focus_workspace("name:ren:1"),
            r#"hl.dsp.focus({ workspace = "name:ren:1" })"#
        );
        assert_eq!(
            move_window(None, "name:ren:2", false),
            r#"hl.dsp.window.move({ workspace = "name:ren:2", follow = false })"#
        );
        assert_eq!(
            rename_workspace("name:s1:2", "s2:3"),
            r#"hl.dsp.workspace.rename({ workspace = "name:s1:2", name = "s2:3" })"#
        );
        assert_eq!(
            move_window(Some("0x55a4"), "name:s1:2", false),
            r#"hl.dsp.window.move({ workspace = "name:s1:2", follow = false, window = "address:0x55a4" })"#
        );
        assert_eq!(lua_string(r#"a"b\c"#), r#""a\"b\\c""#);
        assert_eq!(
            exec_on("kitty", "name:s1:1 silent"),
            r#"hl.dsp.exec_cmd("kitty", { workspace = "name:s1:1 silent", no_anim = true })"#
        );
        assert_eq!(
            exec_animated_on("kitty", "name:s1:1 silent"),
            r#"hl.dsp.exec_cmd("kitty", { workspace = "name:s1:1 silent" })"#
        );
        assert_eq!(
            stop_animating("0x55a4"),
            r#"hl.dsp.window.set_prop({ prop = "no_anim", value = "true", window = "address:0x55a4" })"#
        );
        assert_eq!(
            animate_again("0x55a4"),
            r#"hl.dsp.window.set_prop({ prop = "no_anim", value = "false", window = "address:0x55a4" })"#
        );
        let rule_on = open_class_on(
            "omarchy-spaces-restore-1",
            "^Files$",
            "special:omarchy-spaces-1 silent",
            true,
        );
        assert!(
            rule_on.contains("_G.__omarchy_spaces_restore_rules[\"omarchy-spaces-restore-1\"]")
        );
        assert!(rule_on.contains("enabled = true"));
        let rule_off = open_class_on(
            "omarchy-spaces-restore-1",
            "^Files$",
            "special:omarchy-spaces-1 silent",
            false,
        );
        assert!(rule_off.contains("= nil"));
        assert!(rule_off.contains("enabled = false"));
        let clear = disable_rules_with_prefix("omarchy-spaces-restore-");
        assert!(clear.contains("name:sub(1, 23) == \"omarchy-spaces-restore-\""));
        assert!(clear.contains("rule:set_enabled(false)"));
        assert_eq!(
            close_window("0x55a4"),
            r#"hl.dsp.window.close({ window = "address:0x55a4" })"#
        );
    }

    fn named(address: &str, name: &str) -> Workspace {
        serde_json::from_str(&format!(
            r#"{{"address":"{address}","name":"{name}","monitor":"eDP-1","windows":1}}"#
        ))
        .unwrap()
    }

    #[test]
    fn selects_renamed_workspaces_by_address() {
        // `s4:2` renamed `s4:1`, and `s6:1` and `s6:2` with their names swapped.
        let all = [
            named("s4:2", "s4:1"),
            named("s6:1", "s6:2"),
            named("s6:2", "s6:1"),
            named("s5:1", "s5:1"),
        ];
        assert_eq!(selector_for(&all, "s4:1"), "name:s4:2");
        assert_eq!(selector_for(&all, "s6:1"), "name:s6:2");
        assert_eq!(selector_for(&all, "s6:2"), "name:s6:1");
        assert_eq!(selector_for(&all, "s5:1"), "name:s5:1");
        // None has the name: the selector that makes one.
        assert_eq!(selector_for(&all, "s4:3"), "name:s4:3");
        assert_eq!(selector_for(&all, "3"), "3");
        assert!(name_is_free(&all, "s4:3"));
        // `s4:2` is a workspace's address, so a new one can't be made by it.
        assert!(!name_is_free(&all, "s4:2"));
        assert!(!name_is_free(&all, "s4:1"));
    }

    #[test]
    fn parses_hyprland_057_named_workspaces_without_id() {
        let ws: Workspace = serde_json::from_str(
            r#"{"address":"s1:1","type":"normal","name":"s1:1","monitor":"eDP-1","windows":1}"#,
        )
        .unwrap();
        assert_eq!(ws.id, 0);
        assert_eq!(ws.name, "s1:1");

        let ws_null: Workspace =
            serde_json::from_str(r#"{"id":null,"name":"s1:2","monitor":"eDP-1","windows":0}"#)
                .unwrap();
        assert_eq!(ws_null.id, 0);

        let client: Client = serde_json::from_str(
            r#"{"address":"0x55a4","pid":123,"workspace":{"address":"s1:1","type":"normal","name":"s1:1"}}"#,
        )
        .unwrap();
        assert_eq!(client.workspace.id, 0);
        assert_eq!(client.workspace.name, "s1:1");

        let monitor: Monitor = serde_json::from_str(
            r#"{"name":"eDP-1","x":0,"y":0,"width":1920,"height":1080,"scale":1.0,"activeWorkspace":{"address":"s1:1","type":"normal","name":"s1:1"}}"#,
        )
        .unwrap();
        let shows = monitor.shows.unwrap();
        assert_eq!(shows.id, 0);
        assert_eq!(shows.name, "s1:1");
    }
}
