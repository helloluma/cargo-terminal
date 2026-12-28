//! The session library: every Claude Code session saved on this Mac, newest first.
//! Source: `~/.claude/projects/<folder>/<session id>.jsonl`, one JSON record per line.

use std::fs::File;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

#[derive(Clone, Debug, PartialEq)]
pub struct SessionMeta {
    pub id: String,
    /// The session's file.
    pub path: PathBuf,
    /// The name the person gave it, or else the one Claude wrote.
    pub title: String,
    /// True when the title is a name the person gave.
    pub named: bool,
    /// The folder the session started in. Claude Code files the session under it, so a
    /// resume has to run there.
    pub cwd: PathBuf,
    /// The folder it last worked in, which tells sessions apart better than where they began.
    pub last_cwd: PathBuf,
    pub modified: SystemTime,
}

const TAIL_BYTES: u64 = 512 * 1024;
const TITLE_MARK: &str = "\"type\":\"ai-title\"";
const NAME_MARK: &str = "\"type\":\"custom-title\"";
/// A session written to this recently may still be closing. One that is open is found by its
/// process (`open_sessions`), so this stays short: a session just closed can go right away.
const IN_USE: Duration = Duration::from_secs(10);
const CWD_MARK: &str = "\"cwd\":\"";

/// Scans every project folder. Session files are large (median 5 MB here), so run this off
/// the UI thread.
pub fn scan(projects_dir: &Path) -> Vec<SessionMeta> {
    let mut sessions = Vec::new();
    let Ok(folders) = std::fs::read_dir(projects_dir) else {
        return sessions;
    };
    for folder in folders.flatten() {
        let Ok(files) = std::fs::read_dir(folder.path()) else {
            continue;
        };
        for file in files.flatten() {
            let path = file.path();
            if path.extension().is_some_and(|ext| ext == "jsonl")
                && let Some(meta) = read_meta(&path)
            {
                sessions.push(meta);
            }
        }
    }
    sessions.sort_by(|a, b| b.modified.cmp(&a.modified));
    sessions
}

/// One session by id, for `terminal-beta --resume <id>`.
pub fn find(projects_dir: &Path, id: &str) -> Option<SessionMeta> {
    // The id becomes a file name: letters, digits and dashes only.
    if id.is_empty() || !id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
        return None;
    }
    std::fs::read_dir(projects_dir)
        .ok()?
        .flatten()
        .find_map(|folder| read_meta(&folder.path().join(format!("{id}.jsonl"))))
}

fn read_meta(path: &Path) -> Option<SessionMeta> {
    let id = path.file_stem()?.to_str()?.to_owned();
    let modified = path.metadata().ok()?.modified().ok()?;
    let mut file = BufReader::new(File::open(path).ok()?);
    let len = file.get_ref().metadata().ok()?.len();

    // A session with no folder on record cannot be resumed in the right place.
    let cwd = (&mut file)
        .lines()
        .map_while(Result::ok)
        .find_map(|line| json_string_after(&line, CWD_MARK))
        .map(PathBuf::from)?;

    // The newest title and the last folder are nearly always in the last half megabyte.
    let start = len.saturating_sub(TAIL_BYTES);
    file.seek(SeekFrom::Start(start)).ok()?;
    let mut tail = Vec::new();
    file.read_to_end(&mut tail).ok()?;
    let tail = String::from_utf8_lossy(&tail);
    // After a seek the first line is a fragment: skip it.
    let lines = tail.lines().skip(usize::from(start > 0));
    let (mut title, mut named, last_cwd) = last_title_and_cwd(lines);

    // shortcut: a name pushed out of that half megabyte by work in another terminal gives
    // way to Claude's title; a tab open here writes its name again, so read further back
    // only if that shows up.
    if start > 0 && title.is_none() {
        file.seek(SeekFrom::Start(0)).ok()?;
        (title, named, _) = last_title_and_cwd(file.lines().map_while(Result::ok));
    }

    Some(SessionMeta {
        id,
        path: path.to_owned(),
        title: title.unwrap_or_else(|| "Untitled session".to_owned()),
        named,
        last_cwd: last_cwd.unwrap_or_else(|| cwd.clone()),
        cwd,
        modified,
    })
}

fn last_title_and_cwd<S: AsRef<str>>(
    lines: impl Iterator<Item = S>,
) -> (Option<String>, bool, Option<PathBuf>) {
    let (mut name, mut title, mut cwd) = (None, None, None);
    for line in lines {
        let line = line.as_ref();
        if line.contains(NAME_MARK) {
            name = json_string_after(line, "\"customTitle\":\"").filter(|n| !n.is_empty()).or(name);
        } else if line.contains(TITLE_MARK) {
            title = json_string_after(line, "\"aiTitle\":\"").or(title);
        } else {
            cwd = json_string_after(line, CWD_MARK).map(PathBuf::from).or(cwd);
        }
    }
    let named = name.is_some();
    (name.or(title), named, cwd)
}

/// Gives a session a name, the way Claude Code records one itself (checked on 2.1.346), so
/// the name also shows there.
pub fn rename(session_file: &Path, title: &str) -> std::io::Result<()> {
    let id = session_file.file_stem().and_then(|stem| stem.to_str()).unwrap_or_default();
    let modified = session_file.metadata()?.modified()?;
    let mut file = File::options().read(true).append(true).open(session_file)?;
    // The record needs a line of its own, even after one that was cut short.
    let mut last = [b'\n'];
    if file.seek(SeekFrom::End(-1)).is_ok() {
        file.read_exact(&mut last)?;
    }
    let record = format!(
        "{}{{\"type\":\"custom-title\",\"customTitle\":{},\"sessionId\":{}}}\n",
        if last[0] == b'\n' { "" } else { "\n" },
        serde_json::Value::from(title),
        serde_json::Value::from(id),
    );
    file.write_all(record.as_bytes())?;
    // A new name is not new work: the session keeps its place in the list.
    file.set_modified(modified)
}

/// Moves a session's file, and the folder of side files next to it, to the Trash. The
/// error is a line for the person.
// shortcut: what Claude Code keeps outside the projects folder (file history, to-dos) stays;
// handle it if deleting ever becomes more than tidying up.
pub fn trash(projects_dir: &Path, session_file: &Path) -> Result<(), String> {
    trash_all(projects_dir, &[session_file]).pop().map_or(Ok(()), Err)
}

/// The same for several sessions in one go. Returns a line for each one that stayed.
pub fn trash_all(projects_dir: &Path, session_files: &[&Path]) -> Vec<String> {
    let mut stayed = Vec::new();
    let mut going = Vec::new();
    let open = open_sessions(projects_dir);
    for file in session_files {
        match may_go(projects_dir, file, &open) {
            Ok(()) => {
                going.push(file.to_path_buf());
                going.extend(Some(file.with_extension("")).filter(|side_files| side_files.is_dir()));
            }
            Err(why) => stayed.push(why),
        }
    }
    if !going.is_empty() {
        let moved = std::process::Command::new("/usr/bin/trash").arg("-s").args(&going).status();
        if !moved.is_ok_and(|status| status.success()) {
            // It stops at the first one it cannot move: count the files still here.
            let left = going.iter().filter(|path| path.extension().is_some() && path.exists());
            stayed.extend(left.map(|_| "Could not move that session to the Trash.".to_owned()));
        }
    }
    stayed
}

/// Ids of the sessions a running Claude Code has open, in any terminal.
fn open_sessions(projects_dir: &Path) -> Vec<String> {
    running(projects_dir).into_iter().map(|(_, id)| id).collect()
}

/// The process id of the Claude Code a tab started: the one whose command names the tab's settings
/// file. Not found by session id, since the same session can be open in another terminal too.
pub fn process_of(projects_dir: &Path, settings: &Path) -> Option<u64> {
    running(projects_dir).into_iter().map(|(pid, _)| pid).find(|pid| {
        let ps = std::process::Command::new("/bin/ps").args(["-ww", "-o", "command=", "-p", &pid.to_string()]).output();
        ps.is_ok_and(|ps| String::from_utf8_lossy(&ps.stdout).contains(&*settings.to_string_lossy()))
    })
}

/// Each running Claude Code's process id and session id. It keeps one small file per process in
/// `sessions`, beside the projects folder, with its `pid` and `sessionId`.
fn running(projects_dir: &Path) -> Vec<(u64, String)> {
    let files = projects_dir.parent().and_then(|claude| std::fs::read_dir(claude.join("sessions")).ok());
    let open = |file: std::fs::DirEntry| {
        let read = || serde_json::from_slice::<serde_json::Value>(&std::fs::read(file.path()).ok()?).ok();
        // Read again a moment later: Claude Code may be in the middle of writing it.
        let record = read().or_else(|| {
            std::thread::sleep(Duration::from_millis(50));
            read()
        })?;
        let pid = record.get("pid")?.as_u64().filter(|pid| *pid > 0)?;
        // A file left behind by a process that has gone holds nothing.
        let running = std::process::Command::new("/bin/kill")
            .args(["-0", &pid.to_string()])
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|status| status.success());
        record.get("sessionId")?.as_str().filter(|_| running).map(|id| (pid, id.to_owned()))
    };
    files.into_iter().flatten().flatten().filter_map(open).collect()
}

fn may_go(projects_dir: &Path, session_file: &Path, open: &[String]) -> Result<(), String> {
    let saved = session_file.parent().and_then(Path::parent) == Some(projects_dir)
        && session_file.extension().is_some_and(|ext| ext == "jsonl");
    let age = session_file.metadata().and_then(|meta| meta.modified()).ok().filter(|_| saved);
    let Some(age) = age.map(|modified| modified.elapsed().unwrap_or_default()) else {
        return Err("That session is no longer on disk.".to_owned());
    };
    if age < IN_USE {
        // Claude Code keeps writing to a session it has open; moving it would split it.
        return Err("That session was in use a moment ago, so it stays.".to_owned());
    }
    // One sitting quiet at its prompt in another terminal is open all the same.
    if session_file.file_stem().and_then(|id| id.to_str()).is_some_and(|id| open.iter().any(|open| open == id)) {
        return Err("That session is open in another window, so it stays.".to_owned());
    }
    Ok(())
}

/// Reads the JSON string that starts right after `mark`, without parsing the whole line
/// (one line can be megabytes of tool output).
fn json_string_after(line: &str, mark: &str) -> Option<String> {
    let rest = &line[line.find(mark)? + mark.len()..];
    let mut end = None;
    let mut escaped = false;
    for (index, byte) in rest.bytes().enumerate() {
        match byte {
            _ if escaped => escaped = false,
            b'\\' => escaped = true,
            b'"' => {
                end = Some(index);
                break;
            }
            _ => {}
        }
    }
    serde_json::from_str(&format!("\"{}\"", &rest[..end?])).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    
    fn project_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir()
            .join(format!("terminal-beta-test-{}-{name}", std::process::id()))
            .join("-Users-someone");
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn takes_the_newest_title_and_the_folder() {
        let dir = project_dir("newest");
        let mut file = File::create(dir.join("abc-123.jsonl")).unwrap();
        writeln!(file, r#"{{"type":"user","cwd":"/Users/someone/My \"Site\"","message":{{}}}}"#).unwrap();
        writeln!(file, r#"{{"type":"ai-title","aiTitle":"First title","sessionId":"abc-123"}}"#).unwrap();
        writeln!(file, r#"{{"type":"ai-title","aiTitle":"Fix the café menu","sessionId":"abc-123"}}"#).unwrap();
        writeln!(file, r#"{{"type":"assistant","message":{{"text":"mentions \"aiTitle\":\"not a title\""}}}}"#).unwrap();
        writeln!(file, r#"{{"type":"user","cwd":"/Users/someone/elsewhere","message":{{}}}}"#).unwrap();

        let sessions = scan(dir.parent().unwrap());
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].id, "abc-123");
        assert_eq!(sessions[0].title, "Fix the café menu");
        assert_eq!(sessions[0].cwd, PathBuf::from("/Users/someone/My \"Site\""));
        assert_eq!(sessions[0].last_cwd, PathBuf::from("/Users/someone/elsewhere"));

        assert_eq!(find(dir.parent().unwrap(), "abc-123"), Some(sessions[0].clone()));
        assert_eq!(find(dir.parent().unwrap(), "../abc-123"), None);
        assert_eq!(find(dir.parent().unwrap(), "missing"), None);
    }

    #[test]
    fn a_given_name_wins_and_keeps_the_session_in_its_place() {
        let dir = project_dir("named");
        let path = dir.join("abc-123.jsonl");
        // No newline at the end: the name still gets a line of its own.
        std::fs::write(&path, "{\"type\":\"user\",\"cwd\":\"/work\"}\n{\"type\":\"ai-title\",\"aiTitle\":\"Claude's title\"}").unwrap();
        let before = path.metadata().unwrap().modified().unwrap() - Duration::from_secs(3_600);
        File::options().append(true).open(&path).unwrap().set_modified(before).unwrap();

        rename(&path, "My \"own\" name").unwrap();
        let session = find(dir.parent().unwrap(), "abc-123").unwrap();
        assert_eq!(session.title, "My \"own\" name");
        assert_eq!(session.modified, before);
        assert!(session.named);
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.ends_with("\n{\"type\":\"custom-title\",\"customTitle\":\"My \\\"own\\\" name\",\"sessionId\":\"abc-123\"}\n"), "{text}");

        // A later title from Claude does not replace the person's name.
        File::options().append(true).open(&path).unwrap().write_all(b"{\"type\":\"ai-title\",\"aiTitle\":\"Newer\"}\n").unwrap();
        assert_eq!(find(dir.parent().unwrap(), "abc-123").unwrap().title, "My \"own\" name");
    }

    #[test]
    fn only_a_saved_session_that_is_not_in_use_goes_to_the_trash() {
        let dir = project_dir("trash");
        let fresh = dir.join("fresh.jsonl");
        std::fs::write(&fresh, "{}\n").unwrap();
        let projects = dir.parent().unwrap();
        assert!(trash(projects, &fresh).unwrap_err().contains("in use"));
        assert!(fresh.exists());
        // Closed half a minute ago and open nowhere: it may go.
        let closed = dir.join("closed.jsonl");
        std::fs::write(&closed, "{}\n").unwrap();
        let earlier = SystemTime::now() - Duration::from_secs(30);
        File::options().append(true).open(&closed).unwrap().set_modified(earlier).unwrap();
        assert_eq!(may_go(projects, &closed, &[]), Ok(()));
        // Not a session file, and not inside the projects folder.
        std::fs::write(dir.join("notes.txt"), "keep").unwrap();
        assert!(trash(projects, &dir.join("notes.txt")).is_err());
        assert!(trash(&dir, &fresh).is_err());
        assert!(dir.join("notes.txt").exists() && fresh.exists());
        // Several at once: each one that may not go is named, and nothing is moved.
        assert_eq!(trash_all(projects, &[&fresh, &dir.join("notes.txt")]).len(), 2);
        assert!(fresh.exists());
    }

    #[test]
    fn a_session_a_running_claude_has_open_stays_however_quiet() {
        // Its own folder a level down, so the `sessions` folder beside it is this test's too.
        let dir = project_dir("open").join("projects").join("-Users-someone");
        std::fs::create_dir_all(&dir).unwrap();
        let projects = dir.parent().unwrap();
        let quiet = dir.join("quiet-1.jsonl");
        std::fs::write(&quiet, "{}\n").unwrap();
        let hour_ago = SystemTime::now() - Duration::from_secs(3_600);
        File::options().append(true).open(&quiet).unwrap().set_modified(hour_ago).unwrap();
        assert_eq!(may_go(projects, &quiet, &open_sessions(projects)), Ok(()));

        // This test's own process stands in for a running Claude Code.
        let records = projects.parent().unwrap().join("sessions");
        std::fs::create_dir_all(&records).unwrap();
        let record = |pid: u32| format!(r#"{{"pid":{pid},"sessionId":"quiet-1","status":"idle"}}"#);
        std::fs::write(records.join("here.json"), record(std::process::id())).unwrap();
        assert_eq!(open_sessions(projects), ["quiet-1"]);
        // Caught half-written, the record is read again.
        std::fs::write(records.join("here.json"), "{\"pid\":").unwrap();
        let (path, whole) = (records.join("here.json"), record(std::process::id()));
        let writer = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(15));
            std::fs::write(path, whole).unwrap();
        });
        assert_eq!(open_sessions(projects), ["quiet-1"]);
        writer.join().unwrap();
        // The same session open twice: the one whose command names this tab's settings file.
        let mut other = std::process::Command::new("/bin/sleep").arg("61.25").spawn().unwrap();
        std::fs::write(records.join("there.json"), record(other.id())).unwrap();
        assert_eq!(process_of(projects, Path::new("61.25")), Some(other.id().into()));
        let own = std::env::current_exe().unwrap();
        assert_eq!(process_of(projects, Path::new(own.file_name().unwrap())), Some(std::process::id().into()));
        assert_eq!(process_of(projects, Path::new("no-such-settings.json")), None);
        std::fs::remove_file(records.join("there.json")).unwrap();
        other.kill().unwrap();
        other.wait().unwrap();
        assert!(trash(projects, &quiet).unwrap_err().contains("open in another window"));
        assert!(quiet.exists());

        // A record left behind by a process that has gone holds nothing.
        let mut gone = std::process::Command::new("/usr/bin/true").spawn().unwrap();
        gone.wait().unwrap();
        std::fs::write(records.join("here.json"), record(gone.id())).unwrap();
        assert!(open_sessions(projects).is_empty());
    }

    #[test]
    fn finds_a_title_that_sits_before_the_tail() {
        let dir = project_dir("big");
        let mut file = File::create(dir.join("big-1.jsonl")).unwrap();
        writeln!(file, r#"{{"type":"user","cwd":"/work"}}"#).unwrap();
        writeln!(file, r#"{{"type":"ai-title","aiTitle":"Early title"}}"#).unwrap();
        let filler = format!(r#"{{"type":"assistant","text":"{}"}}"#, "x".repeat(4096));
        for _ in 0..200 {
            writeln!(file, "{filler}").unwrap();
        }

        let sessions = scan(dir.parent().unwrap());
        assert_eq!(sessions[0].title, "Early title");
        assert_eq!(sessions[0].cwd, PathBuf::from("/work"));
        assert_eq!(sessions[0].last_cwd, PathBuf::from("/work"));
    }

    #[test]
    fn a_session_with_no_title_is_untitled_and_one_with_no_folder_is_left_out() {
        let dir = project_dir("partial");
        std::fs::write(dir.join("no-title.jsonl"), "{\"type\":\"user\",\"cwd\":\"/work\"}\n").unwrap();
        std::fs::write(dir.join("no-cwd.jsonl"), "{\"type\":\"mode\"}\n").unwrap();
        std::fs::write(dir.join("notes.txt"), "not a session").unwrap();

        let sessions = scan(dir.parent().unwrap());
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].title, "Untitled session");
    }
}
