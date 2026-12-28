//! Live state for a Claude Code tab.
//!
//! Each Claude tab starts `claude --settings <file>`. That file adds hooks for this one
//! session only (the user's own settings are never edited). Every hook appends the event
//! Claude Code sends it, one JSON object per line, to the tab's events file, which the app
//! reads as it grows.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, PartialEq)]
pub enum TabState {
    /// A plain shell, or a Claude session that has ended.
    Shell,
    /// Claude is open and waiting for a prompt.
    Ready,
    Working,
    /// Claude is blocked on the person. Carries what it is asking for.
    NeedsYou(String),
    /// Claude finished its turn.
    Done,
}

const EVENTS: [&str; 8] = [
    "SessionStart",
    "UserPromptSubmit",
    "PreToolUse",
    "PostToolUse",
    "PermissionRequest",
    "Notification",
    "Stop",
    "SessionEnd",
];

/// The settings JSON for one tab. The hook payload is a single line that often has no
/// trailing newline (checked against Claude Code 2.1.346), so `echo` ends it; the reader
/// skips the blank line left when it did have one.
pub fn settings_json(events_file: &Path) -> String {
    let command = format!("(cat; echo) >> {}", shell_quote(&events_file.to_string_lossy()));
    let entry = serde_json::json!([{ "hooks": [{ "type": "command", "command": command }] }]);
    let hooks: serde_json::Map<String, serde_json::Value> = EVENTS
        .iter()
        .map(|event| ((*event).to_owned(), entry.clone()))
        .collect();
    serde_json::json!({ "hooks": hooks }).to_string()
}

pub fn shell_quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', r"'\''"))
}

/// Written by the tab's own shell line once `claude` has exited, so it comes even when
/// Claude never started and no hook ran.
const CLAUDE_EXIT: &str = "ClaudeExit";

pub fn exit_marker(events_file: &Path) -> String {
    format!(
        "echo '{{\"hook_event_name\":\"{CLAUDE_EXIT}\"}}' >> {}",
        shell_quote(&events_file.to_string_lossy())
    )
}

fn wants(tool: &str) -> String {
    format!("Wants to use {tool}")
}

/// The state a hook event moves the tab to. `None` leaves the state as it is.
pub fn next_state(event: &serde_json::Value, current: &TabState) -> Option<TabState> {
    let text = |key: &str| event.get(key).and_then(|value| value.as_str());
    let waiting = |state: &TabState| matches!(state, TabState::NeedsYou(_));
    let name = text("hook_event_name")?;
    let next = match name {
        // Claude Code also starts a session when it compacts in the middle of a turn.
        "SessionStart" if text("source") == Some("compact") => return None,
        "SessionStart" => TabState::Ready,
        "UserPromptSubmit" => TabState::Working,
        "PreToolUse" | "PostToolUse" => match current {
            // Other tools and subagents keep running while an ask is open. Only the asked
            // tool finishing says the ask was answered.
            TabState::NeedsYou(ask)
                if name == "PreToolUse" || text("tool_name").map(wants).as_ref() != Some(ask) =>
            {
                return None;
            }
            _ => TabState::Working,
        },
        "PermissionRequest" => TabState::NeedsYou(wants(text("tool_name").unwrap_or("a tool"))),
        "Notification" => match text("notification_type")? {
            "permission_prompt" | "elicitation_dialog" | "elicitation_url_dialog"
            | "agent_needs_input" => TabState::NeedsYou(
                text("message").unwrap_or("Needs your answer").to_owned(),
            ),
            // Claude is back at its prompt: whatever it was doing has stopped.
            "idle_prompt" if *current == TabState::Working => TabState::Ready,
            _ => return None,
        },
        "Stop" => TabState::Done,
        "SessionEnd" | CLAUDE_EXIT => TabState::Shell,
        _ => return None,
    };
    // The first ask names the tool; the reminder a few seconds later does not.
    (next != *current && !(waiting(&next) && waiting(current))).then_some(next)
}

/// Whether a question may still be on screen after this event, where a typed Return would answer it.
/// Strict on purpose: several can wait at once and one can have several parts, so neither a key in
/// the tab nor a finished tool ends it, only the end of the turn.
pub fn still_asking(event: &serde_json::Value, state: &TabState, asking: bool) -> bool {
    let text = |key: &str| event.get(key).and_then(|value| value.as_str());
    match text("hook_event_name") {
        Some("Stop" | "SessionEnd" | CLAUDE_EXIT) => false,
        Some("SessionStart") if text("source") != Some("compact") => false,
        Some("Notification") if text("notification_type") == Some("idle_prompt") => false,
        _ => asking || matches!(state, TabState::NeedsYou(_)),
    }
}

/// The Claude Code session the event came from.
pub fn session_id(event: &serde_json::Value) -> Option<String> {
    Some(event.get("session_id")?.as_str()?.to_owned())
}

/// Follows one tab's events file, returning the events added since the last read.
pub struct EventTail {
    path: PathBuf,
    offset: u64,
    partial: Vec<u8>,
}

impl EventTail {
    pub fn new(path: PathBuf) -> Self {
        Self { path, offset: 0, partial: Vec::new() }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn read_new(&mut self) -> Vec<serde_json::Value> {
        let Ok(mut file) = File::open(&self.path) else {
            return Vec::new();
        };
        // Bytes, not text: a write cut inside a character must not stop every later read.
        let mut added = Vec::new();
        if file.seek(SeekFrom::Start(self.offset)).is_err() || file.read_to_end(&mut added).is_err()
        {
            return Vec::new();
        }
        self.offset += added.len() as u64;
        self.partial.extend_from_slice(&added);
        let mut lines: Vec<Vec<u8>> =
            self.partial.split(|byte| *byte == b'\n').map(<[u8]>::to_vec).collect();
        // The last piece has no newline yet: keep it for the next read.
        self.partial = lines.pop().unwrap_or_default();
        // Two hooks that finish together can land on one line: read every object on it.
        // shortcut: a payload too big for one write can still be cut by another hook's and
        // is then skipped; give each hook its own file if that shows up.
        lines
            .iter()
            .flat_map(|line| {
                serde_json::Deserializer::from_slice(line).into_iter().map_while(Result::ok)
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn event(json: &str) -> serde_json::Value {
        serde_json::from_str(json).unwrap()
    }

    #[test]
    fn events_move_the_tab_through_its_states() {
        let state = |json: &str, current: TabState| next_state(&event(json), &current);
        let asked = || TabState::NeedsYou("Wants to use Bash".into());
        assert_eq!(state(r#"{"hook_event_name":"SessionStart","source":"resume"}"#, TabState::Shell), Some(TabState::Ready));
        assert_eq!(state(r#"{"hook_event_name":"SessionStart","source":"startup"}"#, TabState::Ready), None);
        assert_eq!(state(r#"{"hook_event_name":"SessionStart","source":"compact"}"#, TabState::Working), None);
        assert_eq!(state(r#"{"hook_event_name":"UserPromptSubmit","prompt":"hi"}"#, TabState::Ready), Some(TabState::Working));
        assert_eq!(state(r#"{"hook_event_name":"PermissionRequest","tool_name":"Bash"}"#, TabState::Working), Some(asked()));
        assert_eq!(state(r#"{"hook_event_name":"Stop","stop_hook_active":false}"#, TabState::Working), Some(TabState::Done));
        assert_eq!(state(r#"{"hook_event_name":"SessionEnd","reason":"other"}"#, TabState::Done), Some(TabState::Shell));
        assert_eq!(state(r#"{"hook_event_name":"ClaudeExit"}"#, TabState::Ready), Some(TabState::Shell));
        assert_eq!(state(r#"{"hook_event_name":"Notification","notification_type":"idle_prompt"}"#, TabState::Working), Some(TabState::Ready));
        assert_eq!(state(r#"{"hook_event_name":"Notification","notification_type":"idle_prompt"}"#, TabState::Done), None);
        assert_eq!(state(r#"{"hook_event_name":"Something new"}"#, TabState::Ready), None);
    }

    #[test]
    fn an_open_ask_stays_until_it_is_answered() {
        let state = |json: &str| next_state(&event(json), &TabState::NeedsYou("Wants to use Bash".into()));
        // The reminder, and other tools still running, leave the ask as it is.
        assert_eq!(state(r#"{"hook_event_name":"Notification","notification_type":"permission_prompt","message":"Claude needs your permission"}"#), None);
        assert_eq!(state(r#"{"hook_event_name":"PostToolUse","tool_name":"Read"}"#), None);
        assert_eq!(state(r#"{"hook_event_name":"PreToolUse","tool_name":"Bash"}"#), None);
        assert_eq!(state(r#"{"hook_event_name":"PostToolUse","tool_name":"Bash"}"#), Some(TabState::Working));
        assert_eq!(state(r#"{"hook_event_name":"Stop"}"#), Some(TabState::Done));
    }

    #[test]
    fn settings_hook_every_event_and_quote_the_path() {
        let json = settings_json(Path::new("/tmp/it's here/tab 1.events"));
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        for event in EVENTS {
            let command = parsed["hooks"][event][0]["hooks"][0]["command"].as_str().unwrap();
            assert_eq!(command, r"(cat; echo) >> '/tmp/it'\''s here/tab 1.events'");
        }
    }

    #[test]
    fn the_tail_returns_only_complete_new_lines() {
        let path = std::env::temp_dir().join(format!("terminal-beta-tail-{}.events", std::process::id()));
        let mut file = File::create(&path).unwrap();
        let mut tail = EventTail::new(path.clone());
        assert!(tail.read_new().is_empty());

        write!(file, "{{\"a\":1}}\n{{\"b\"").unwrap();
        assert_eq!(tail.read_new(), vec![event(r#"{"a":1}"#)]);
        writeln!(file, ":2}}").unwrap();
        assert_eq!(tail.read_new(), vec![event(r#"{"b":2}"#)]);
        assert!(tail.read_new().is_empty());
        // Two events on one line, a blank line, and a line that is not JSON.
        write!(file, "{{\"c\":3}}{{\"d\":4}}\n\nnot json\n").unwrap();
        assert_eq!(tail.read_new(), vec![event(r#"{"c":3}"#), event(r#"{"d":4}"#)]);
        // A line cut inside a character is skipped and the next one is still read.
        file.write_all(b"{\"e\":\"\xE2\x94\n{\"f\":6}\n").unwrap();
        assert_eq!(tail.read_new(), vec![event(r#"{"f":6}"#)]);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn a_question_is_over_only_at_the_end_of_the_turn() {
        let event = |name: &str| serde_json::json!({ "hook_event_name": name });
        let ask = TabState::NeedsYou("Wants to use Bash".into());
        assert!(still_asking(&event("PermissionRequest"), &ask, false));
        // One of two questions was answered and its tool ran: the other is still up.
        assert!(still_asking(&event("PostToolUse"), &TabState::Working, true));
        assert!(still_asking(&serde_json::json!({ "hook_event_name": "SessionStart", "source": "compact" }), &TabState::Working, true));
        assert!(!still_asking(&event("Stop"), &TabState::Done, true));
        // Refused: no Stop comes, only the notice that Claude is back at its prompt.
        let idle = serde_json::json!({ "hook_event_name": "Notification", "notification_type": "idle_prompt" });
        assert!(!still_asking(&idle, &TabState::Ready, true));
        // A new tab counts as asking (the folder trust question) until its session starts.
        assert!(!still_asking(&serde_json::json!({ "hook_event_name": "SessionStart", "source": "startup" }), &TabState::Ready, true));
    }
}
