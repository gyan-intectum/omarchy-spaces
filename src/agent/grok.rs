//! Grok Build (`grok`). It notes the conversations each of its processes has
//! open in `<GROK_HOME>/active_sessions.json`, and writes what each is doing
//! to `sessions/<folder>/<id>/events.jsonl`, so this needs no hooks.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use serde::Deserialize;

use super::{Adapter, Conversation, Noted, Process, is_uuid};
use crate::paths;

pub const ADAPTER: Adapter = Adapter {
    name: "grok",
    noted,
    // One that's gone fails, and a new one takes its place. Leaving one isn't
    // a failure.
    resume: |id| is_uuid(id).then(|| format!("grok --resume {id} || grok")),
};

/// How much of the end of its events to read for what it's doing: it notes
/// each bit of a reply streaming in, so a turn's start can be far back, but
/// the last event that tells is near the end.
const TAIL: u64 = 16 * 1024;

/// A conversation a process has open.
#[derive(Deserialize)]
struct Open {
    session_id: String,
    pid: u32,
    /// When the process started, as the kernel counts it.
    pid_start: u64,
    cwd: PathBuf,
    /// When it was opened, as RFC 3339.
    opened_at: String,
}

fn noted(process: &Process) -> Option<Noted> {
    if !is_grok(process.pid) {
        return None;
    }
    let home = process
        .var("GROK_HOME")
        .map_or_else(|| paths::home().join(".grok"), PathBuf::from);
    Some(read(&home, process).unwrap_or(Noted {
        conversation: None,
        word: "",
    }))
}

fn is_grok(pid: u32) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/comm")).is_ok_and(|comm| comm.trim_end() == "grok")
}

/// The conversation it opened last of those it has open, as switching to
/// another keeps the one before noted, and what it's doing.
fn read(home: &Path, process: &Process) -> Option<Noted> {
    let text = std::fs::read_to_string(home.join("active_sessions.json")).ok()?;
    let open: Vec<Open> = serde_json::from_str(&text).ok()?;
    let open = open
        .into_iter()
        // Not another process that has its pid since.
        .filter(|open| open.pid == process.pid && open.pid_start.to_string() == process.started)
        .filter(|open| is_uuid(&open.session_id))
        .max_by(|a, b| a.opened_at.cmp(&b.opened_at))?;
    let word = events(home, &open.session_id)
        .and_then(|path| tail(&path))
        .map_or("", |tail| word(&tail));
    Some(Noted {
        conversation: Some(Conversation {
            agent: ADAPTER.name.into(),
            id: open.session_id,
            folder: open.cwd,
        }),
        word,
    })
}

/// Where the conversation `id` writes its events, under the folder it's in.
fn events(home: &Path, id: &str) -> Option<PathBuf> {
    std::fs::read_dir(home.join("sessions"))
        .ok()?
        .flatten()
        .map(|folder| folder.path().join(id).join("events.jsonl"))
        .find(|path| path.is_file())
}

fn tail(path: &Path) -> Option<String> {
    let mut file = File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    file.seek(SeekFrom::Start(len.saturating_sub(TAIL))).ok()?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).ok()?;
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

/// What its last event that tells says it's doing: working, waiting for you
/// to allow a tool, or idle once a turn has ended; empty when none tells.
fn word(events: &str) -> &'static str {
    #[derive(Deserialize)]
    struct Event {
        #[serde(rename = "type")]
        kind: String,
        #[serde(default)]
        phase: Option<String>,
    }
    events
        .lines()
        .rev()
        // The first may be cut short.
        .filter_map(|line| serde_json::from_str::<Event>(line).ok())
        .find_map(
            |event| match (event.kind.as_str(), event.phase.as_deref()) {
                ("turn_ended", _) => Some("idle"),
                ("permission_requested", _) | ("phase_changed", Some("permission_prompt")) => {
                    Some("waiting")
                }
                (
                    "turn_started"
                    | "loop_started"
                    | "first_token"
                    | "phase_changed"
                    | "tool_started"
                    | "tool_completed"
                    | "permission_resolved",
                    _,
                ) => Some("working"),
                _ => None,
            },
        )
        .unwrap_or("")
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "01a1d5ad-702a-7031-9008-a4fb8ed12604";
    const OTHER: &str = "01a2271a-26d2-7371-8bc0-9694e6fa5beb";

    fn process(pid: u32, started: &str) -> Process {
        Process {
            pid,
            started: started.into(),
            env: Vec::new(),
        }
    }

    #[test]
    fn makes_a_command_only_from_an_id() {
        assert_eq!(
            (ADAPTER.resume)(ID),
            Some(format!("grok --resume {ID} || grok"))
        );
        assert_eq!((ADAPTER.resume)("x; rm -rf ~"), None);
    }

    #[test]
    fn reads_the_conversation_it_opened_last() {
        let dir = tempfile::tempdir().unwrap();
        let open = |id: &str, pid: u32, at: &str| {
            format!(
                r#"{{"session_id":"{id}","pid":{pid},"pid_start":42,"cwd":"/p","opened_at":"2026-11-29T11:{at}:00Z"}}"#
            )
        };
        std::fs::write(
            dir.path().join("active_sessions.json"),
            format!(
                "[{},{},{}]",
                open(OTHER, 7, "39"),
                open(ID, 7, "49"),
                open(OTHER, 8, "59")
            ),
        )
        .unwrap();
        let events = dir.path().join(format!("sessions/%2Fp/{ID}"));
        std::fs::create_dir_all(&events).unwrap();
        std::fs::write(
            events.join("events.jsonl"),
            "{\"type\":\"turn_started\"}\n{\"type\":\"turn_ended\",\"outcome\":\"completed\"}\n",
        )
        .unwrap();
        let read = |pid, started| read(dir.path(), &process(pid, started));
        assert_eq!(
            read(7, "42"),
            Some(Noted {
                conversation: Some(Conversation {
                    agent: "grok".into(),
                    id: ID.into(),
                    folder: "/p".into(),
                }),
                word: "idle",
            })
        );
        assert_eq!(read(7, "43"), None, "another process's");
        assert_eq!(read(9, "42"), None);
        assert_eq!(read(8, "42").unwrap().word, "", "no events yet");
    }

    #[test]
    fn reads_what_it_is_doing() {
        let phase = |phase: &str| format!("{{\"type\":\"phase_changed\",\"phase\":\"{phase}\"}}\n");
        assert_eq!(word(""), "");
        assert_eq!(word("{\"type\":\"mcp_init_completed\"}\n"), "");
        assert_eq!(word("{\"type\":\"turn_started\"}\n"), "working");
        assert_eq!(word(&phase("streaming_text")), "working");
        assert_eq!(
            word(&format!(
                "{}{}",
                phase("tool_execution"),
                phase("permission_prompt")
            )),
            "waiting"
        );
        assert_eq!(
            word(&format!(
                "{}{{\"type\":\"permission_requested\"}}\n{{\"type\":\"permission_resolved\"}}\n",
                phase("permission_prompt")
            )),
            "working",
            "allowed by itself"
        );
        assert_eq!(
            word(
                "ype\":\"turn_started\"}\n{\"type\":\"turn_ended\"}\n{\"type\":\"mcp_server_failed\"}\n"
            ),
            "idle"
        );
    }
}
