mod hooks;
mod sessions;
mod theme;

use std::borrow::Cow;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use gpui::{
    Animation, AnimationExt as _, AnyElement, App, AssetSource, Bounds, ClickEvent, Context, Div,
    ElementId, Entity, FocusHandle, FontWeight, KeyBinding, KeyDownEvent, Keystroke, Menu,
    MenuItem, MouseButton, Rgba, SharedString, Stateful, Subscription, TitlebarOptions, Window,
    WindowBounds, WindowKind, WindowOptions, actions, div, linear_color_stop, linear_gradient, point,
    prelude::*, pulsating_between, px, size, svg,
};
use gpui_libghostty::{ClipboardOperation, TerminalConfiguration, TerminalOptions};
use gpui_platform::application;

use hooks::{EventTail, TabState};
use sessions::SessionMeta;
use theme::Tokens;

gpui_libghostty::bind_gpui!(gpui);

actions!(terminal_beta, [NewSession, NewShell, CloseTab, FindSession, ToggleSidebar, Quit]);

const SIDEBAR_WIDTH: f32 = 272.0;
/// Height of the strip that holds the window buttons and the open tab's name.
const TOP_STRIP: f32 = 44.0;

enum Launch {
    Shell,
    Claude { resume: Option<SessionMeta>, args: Vec<String> },
}

struct Tab {
    id: usize,
    terminal: Entity<Terminal>,
    title: SharedString,
    /// The person typed the title, so the one Claude writes no longer replaces it.
    named: bool,
    cwd: PathBuf,
    state: TabState,
    /// Claude finished or started waiting while another tab was in front.
    unread: bool,
    claude: Option<ClaudeTab>,
}

struct ClaudeTab {
    events: EventTail,
    settings: PathBuf,
    session_id: Option<String>,
}

/// What a name being typed belongs to.
#[derive(Clone, PartialEq)]
enum Target {
    Tab(usize),
    Session(String),
}

struct Rename {
    target: Target,
    text: String,
}

struct Root {
    /// Holds the keyboard when no tab is open, so the menu keys still work.
    focus: FocusHandle,
    sidebar_open: bool,
    rename: Option<Rename>,
    rename_focus: FocusHandle,
    /// Id of the past session whose row asks "Move to Trash?".
    trash_ask: Option<String>,
    /// Ids of past sessions picked to go to the Trash together. While any is picked, a
    /// click on a past row picks or drops it.
    picked: Vec<String>,
    /// The row clicked last while picking: a Shift-click takes every row from it to the new one.
    pick_from: Option<String>,
    /// When "Move to Trash" was pressed for the picked rows: the bar asks from then on.
    pick_ask: Option<Instant>,
    /// A newer read of the sessions arrived while rows were being picked and was not shown:
    /// a list that moves under the pointer picks the wrong row. Read again once picking ends.
    held: bool,
    /// One line under the search field when something asked for could not be done.
    notice: Option<String>,
    /// Set by TERMINAL_BETA_POSE=rename|trash|marks|hidden, to capture what otherwise
    /// takes a pointer.
    pose: Option<String>,
    tabs: Vec<Tab>,
    /// Id of the tab in front.
    active: Option<usize>,
    next_id: usize,
    /// `None` until the first read of the saved sessions finishes.
    library: Option<Vec<SessionMeta>>,
    /// Counts renames and moves to the Trash, so a read of the disk begun before one is
    /// not shown after it.
    edits: u64,
    filter: String,
    filter_focus: FocusHandle,
    dark: bool,
    /// Set by TERMINAL_BETA_APPEARANCE=light|dark, to capture both looks on one Mac.
    forced_dark: Option<bool>,
    shell: String,
    home: PathBuf,
    /// Holds this run's per-tab hook settings and event files.
    run_dir: PathBuf,
    _subscriptions: Vec<Subscription>,
}

impl Root {
    fn new(first: Launch, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let home = PathBuf::from(std::env::var_os("HOME").unwrap_or_else(|| "/".into()));
        let run_root = home.join("Library/Caches/terminal-beta");
        remove_dead_runs(&run_root);
        let run_dir = run_root.join(std::process::id().to_string());
        if let Err(error) = std::fs::create_dir_all(&run_dir) {
            eprintln!("terminal-beta: cannot create {}: {error}", run_dir.display());
        }
        let forced_dark = match std::env::var("TERMINAL_BETA_APPEARANCE").as_deref() {
            Ok("dark") => Some(true),
            Ok("light") => Some(false),
            _ => None,
        };

        let pose = std::env::var("TERMINAL_BETA_POSE").ok();
        let rename_focus = cx.focus_handle();
        let focus = cx.focus_handle();

        let subscriptions = vec![
            // A press on anything that is not a field lands on the window: the keyboard goes
            // on to the tab in front.
            cx.on_focus(&focus, window, |this, window, cx| this.focus_front(window, cx)),
            // A name half typed is dropped when the keyboard goes anywhere else.
            cx.on_blur(&rename_focus, window, |this, _, cx| {
                this.rename = None;
                cx.notify();
            }),
            cx.observe_window_appearance(window, |this, window, cx| {
                this.set_dark(theme::is_dark(window.appearance()), cx);
            }),
            cx.on_app_quit(|this, _| {
                let run_dir = this.run_dir.clone();
                async move {
                    let _ = std::fs::remove_dir_all(run_dir);
                }
            }),
        ];
        cx.spawn_in(window, async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_millis(300)).await;
                if this.update_in(cx, |this, window, cx| this.tick(window, cx)).is_err() {
                    break;
                }
            }
        })
        .detach();

        let mut this = Self {
            focus,
            sidebar_open: pose.as_deref() != Some("hidden"),
            rename: None,
            rename_focus,
            trash_ask: None,
            picked: Vec::new(),
            pick_from: None,
            pick_ask: None,
            held: false,
            notice: None,
            pose,
            tabs: Vec::new(),
            active: None,
            next_id: 1,
            library: None,
            edits: 0,
            filter: String::new(),
            filter_focus: cx.focus_handle(),
            dark: forced_dark.unwrap_or_else(|| theme::is_dark(window.appearance())),
            forced_dark,
            shell: std::env::var("SHELL").unwrap_or_else(|_| "/bin/zsh".into()),
            home,
            run_dir,
            _subscriptions: subscriptions,
        };
        this.rescan(cx);
        this.open(first, window, cx);
        this
    }

    /// Hands the keyboard to the tab in front, or to the window when nothing is open.
    fn focus_front(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match self.active.and_then(|id| self.tabs.iter().find(|tab| tab.id == id)) {
            Some(tab) => tab.terminal.update(cx, |terminal, cx| terminal.focus(window, cx)),
            None => self.focus.focus(window, cx),
        }
    }

    fn open(&mut self, launch: Launch, window: &mut Window, cx: &mut Context<Self>) {
        self.notice = None;
        if let Launch::Claude { resume: Some(session), .. } = &launch
            && !session.cwd.is_dir()
        {
            // Claude Code files a session under its folder and can only resume it there.
            self.notice = Some(format!(
                "That session's folder is gone: {}",
                display_path(&session.cwd, &self.home)
            ));
            self.focus_front(window, cx);
            cx.notify();
            return;
        }
        let id = self.next_id;
        self.next_id += 1;
        let quote = hooks::shell_quote;
        // A resumed tab shows the folder the session last worked in and keeps a given name.
        let (shown, named) = match &launch {
            Launch::Claude { resume: Some(session), .. } => {
                (Some(session.last_cwd.clone()), session.named)
            }
            _ => (None, false),
        };

        let (command, cwd, title, state, claude) = match launch {
            Launch::Shell => {
                (self.shell.clone(), self.home.clone(), "Shell".into(), TabState::Shell, None)
            }
            Launch::Claude { resume, args } => {
                let events = self.run_dir.join(format!("tab-{id}.events"));
                let settings = self.run_dir.join(format!("tab-{id}.json"));
                // A file left by an older run with the same process number is not replayed.
                let _ = std::fs::write(&events, "");
                if let Err(error) = std::fs::write(&settings, hooks::settings_json(&events)) {
                    eprintln!("terminal-beta: cannot write {}: {error}", settings.display());
                }
                let mut line = format!("claude --settings {}", quote(&settings.to_string_lossy()));
                if let Some(session) = &resume {
                    line += &format!(" --resume {}", quote(&session.id));
                }
                for arg in &args {
                    line += &format!(" {}", quote(arg));
                }
                // When Claude exits, the tab stays open as a shell in the same folder, and
                // the line in between says so to the app.
                // Control-Z stops Claude and the shell would run on: bring Claude back first.
                // shortcut: zsh and bash wording, another shell needs its own line.
                line += "; while jobs %% >/dev/null 2>&1; do fg >/dev/null 2>&1; done";
                line +=
                    &format!("; {}; exec {} -l", hooks::exit_marker(&events), quote(&self.shell));
                // An interactive login shell, so `claude` is found the way it is in any terminal.
                let command = format!("{} -lic {}", quote(&self.shell), quote(&line));
                let (cwd, title, session_id) = match resume {
                    Some(session) => (session.cwd, session.title.into(), Some(session.id)),
                    None => (self.home.clone(), "New session".into(), None),
                };
                let claude = ClaudeTab { events: EventTail::new(events), settings, session_id };
                (command, cwd, title, TabState::Ready, Some(claude))
            }
        };

        let mut options = TerminalOptions::new(command, cwd.clone());
        options.quiet_login = true;
        // Command-V into a program that takes several lines raw is still the person's paste.
        options.clipboard_approval =
            Some(Arc::new(|ask| matches!(ask.operation, ClipboardOperation::Paste)));
        // The person's Ghostty font and keys carry over; the colors are this app's.
        options.configuration =
            TerminalConfiguration::UserDefaultWithOverride(theme::tokens(self.dark).terminal);
        match Terminal::spawn(options, window, cx) {
            Ok(terminal) => {
                let cwd = shown.unwrap_or(cwd);
                self.tabs.push(Tab { id, terminal, title, named, cwd, state, unread: false, claude });
                self.activate(id, window, cx);
            }
            Err(error) => {
                eprintln!("terminal-beta: could not open a tab: {error}");
                self.notice = Some("That tab could not be opened.".to_owned());
                self.focus_front(window, cx);
                cx.notify();
            }
        }
    }

    fn resume(&mut self, session_id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let session = self.library.iter().flatten().find(|s| s.id == session_id).cloned();
        if let Some(session) = session {
            self.filter.clear();
            self.open(Launch::Claude { resume: Some(session), args: Vec::new() }, window, cx);
        }
    }

    fn activate(&mut self, id: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.show(id, cx);
        self.focus_front(window, cx);
    }

    /// Puts a tab in front without moving the keyboard.
    fn show(&mut self, id: usize, cx: &mut Context<Self>) {
        self.active = Some(id);
        for tab in &mut self.tabs {
            let front = tab.id == id;
            if front {
                tab.unread = false;
            }
            // Each terminal is a native layer over the window: the ones behind must be hidden.
            tab.terminal.update(cx, |terminal, _| terminal.set_visible(front));
        }
        cx.notify();
    }

    fn close(&mut self, id: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(index) = self.tabs.iter().position(|tab| tab.id == id) else {
            return;
        };
        let tab = self.tabs.remove(index);
        tab.terminal.update(cx, |terminal, _| terminal.set_visible(false));
        if let Some(claude) = &tab.claude {
            let _ = std::fs::remove_file(claude.events.path());
            let _ = std::fs::remove_file(&claude.settings);
        }
        if self.rename.as_ref().is_some_and(|rename| rename.target == Target::Tab(id)) {
            self.rename = None;
        }
        if self.active == Some(id) {
            // A tab can end on its own while the person types in the sidebar: the
            // keyboard stays with them.
            let typing =
                self.filter_focus.is_focused(window) || self.rename_focus.is_focused(window);
            match self.tabs.get(index).or(self.tabs.last()).map(|tab| tab.id) {
                Some(next) => self.show(next, cx),
                None => self.active = None,
            }
            if !typing {
                self.focus_front(window, cx);
            }
        }
        cx.notify();
    }

    /// Runs a few times a second: drops tabs whose program ended and reads new hook events.
    fn tick(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let ended: Vec<usize> = self
            .tabs
            .iter()
            .filter(|tab| !tab.terminal.read(cx).is_alive())
            .map(|tab| tab.id)
            .collect();
        for id in ended {
            self.close(id, window, cx);
        }

        let (mut changed, mut reread) = (false, false);
        for tab in &mut self.tabs {
            let Some(claude) = &mut tab.claude else {
                continue;
            };
            for event in claude.events.read_new() {
                if let Some(session_id) = hooks::session_id(&event) {
                    claude.session_id = Some(session_id);
                }
                if let Some(cwd) = event.get("cwd").and_then(|cwd| cwd.as_str())
                    && tab.cwd != Path::new(cwd)
                {
                    tab.cwd = cwd.into();
                    changed = true;
                }
                let Some(state) = hooks::next_state(&event, &tab.state) else {
                    continue;
                };
                match state {
                    // Claude is gone from this tab, so its session goes back to the list.
                    TabState::Shell => {
                        let session = claude.session_id.take();
                        let file = self.library.iter().flatten().find(|s| Some(&s.id) == session.as_ref());
                        // Claude Code can write an older name back while it runs: the
                        // person's name is written once more now that it has stopped.
                        if tab.named && let Some(file) = file {
                            let _ = sessions::rename(&file.path, &tab.title);
                        }
                        tab.named = false;
                        tab.title = "Shell".into();
                    }
                    // A session started in a tab that had ended one: /clear, /resume.
                    TabState::Ready if tab.state == TabState::Shell => {
                        tab.title = "New session".into();
                    }
                    _ => {}
                }
                // A finished turn is when a session gets its title, or a new one.
                reread |= matches!(state, TabState::Done | TabState::Shell | TabState::Ready);
                tab.unread = self.active != Some(tab.id)
                    && matches!(state, TabState::Done | TabState::NeedsYou(_));
                // A covered window is not painted, so the log is how a run is checked then.
                eprintln!("terminal-beta: tab {} is {state:?}", tab.id);
                tab.state = state;
                changed = true;
            }
        }
        if !self.picked.is_empty() {
            changed |= self.prune_picks();
        }
        if self.held && self.picked.is_empty() {
            (self.held, reread) = (false, true);
        }
        if reread {
            self.rescan(cx);
        }
        if changed {
            cx.notify();
        }
    }

    fn rescan(&mut self, cx: &mut Context<Self>) {
        let projects = projects_dir(&self.home);
        let edits = self.edits;
        let scan = cx.background_executor().spawn(async move { sessions::scan(&projects) });
        cx.spawn(async move |this, cx| {
            let mut library = scan.await;
            let _ = this.update(cx, |this, cx| {
                if this.edits != edits {
                    // Read before a rename or a move to the Trash: read again.
                    return this.rescan(cx);
                }
                for tab in &mut this.tabs {
                    let session_id = tab.claude.as_ref().and_then(|c| c.session_id.as_ref());
                    let Some(session) =
                        session_id.and_then(|id| library.iter_mut().find(|s| &s.id == id))
                    else {
                        continue;
                    };
                    if tab.named {
                        // Named before its file was known, or written over since.
                        save_name(session, &tab.title);
                    } else {
                        tab.title = session.title.clone().into();
                    }
                }
                if !this.picked.is_empty() {
                    this.held = true;
                    return;
                }
                eprintln!("terminal-beta: read {} past sessions", library.len());
                this.library = Some(library);
                this.strike_pose();
                cx.notify();
            });
        })
        .detach();
    }

    fn set_dark(&mut self, dark: bool, cx: &mut Context<Self>) {
        let dark = self.forced_dark.unwrap_or(dark);
        if dark == self.dark {
            return;
        }
        self.dark = dark;
        let theme = theme::tokens(dark).terminal;
        for tab in &self.tabs {
            tab.terminal.update(cx, |terminal, _| {
                if let Err(error) = terminal.update_theme(theme) {
                    eprintln!("terminal-beta: {error}");
                }
            });
        }
        cx.notify();
    }

    fn past_sessions(&self) -> Vec<&SessionMeta> {
        let filter = self.filter.to_lowercase();
        let open: Vec<&str> = self
            .tabs
            .iter()
            .filter_map(|tab| tab.claude.as_ref()?.session_id.as_deref())
            .collect();
        self.library
            .iter()
            .flatten()
            .filter(|session| !open.contains(&session.id.as_str()))
            .filter(|session| {
                filter.is_empty()
                    || session.title.to_lowercase().contains(&filter)
                    || session.last_cwd.to_string_lossy().to_lowercase().contains(&filter)
            })
            .collect()
    }

    /// Puts the first past session in the state TERMINAL_BETA_POSE names, once.
    fn strike_pose(&mut self) {
        let past: Vec<_> =
            self.past_sessions().iter().take(3).map(|s| (s.id.clone(), s.title.clone())).collect();
        let Some((id, text)) = past.first().cloned() else {
            return;
        };
        match self.pose.take().as_deref() {
            Some("rename") => self.rename = Some(Rename { target: Target::Session(id), text }),
            Some("trash") => self.trash_ask = Some(id),
            Some(pose @ ("select" | "select-ask")) => {
                self.pick_ask = (pose == "select-ask").then(Instant::now);
                self.picked = past.into_iter().map(|(id, _)| id).collect();
            }
            pose => self.pose = pose.map(str::to_owned),
        }
    }

    /// A click on a past row while picking, or the Shift-click that starts it. Shift takes
    /// every row from the one clicked last to this one.
    fn pick(&mut self, id: &str, shift: bool, cx: &mut Context<Self>) {
        (self.rename, self.trash_ask, self.notice, self.pick_ask) = (None, None, None, None);
        self.prune_picks();
        if shift {
            let more = {
                let past = self.past_sessions();
                let list: Vec<&str> = past.iter().map(|session| session.id.as_str()).collect();
                span(&list, self.pick_from.as_deref(), id)
            };
            for id in more {
                if !self.picked.contains(&id) {
                    self.picked.push(id);
                }
            }
        } else if let Some(at) = self.picked.iter().position(|picked| picked == id) {
            self.picked.remove(at);
        } else {
            self.picked.push(id.to_owned());
        }
        self.pick_from = (!self.picked.is_empty()).then(|| id.to_owned());
        cx.notify();
    }

    fn drop_picks(&mut self) {
        self.picked.clear();
        (self.pick_from, self.pick_ask) = (None, None);
    }

    /// A picked row that left the list (opened in a tab since) is no longer picked. True
    /// when that changed something.
    // shortcut: a tab's Claude ending or resuming another session while rows are being
    // picked still moves the list by one row; freeze the open tabs' sessions too if it bites.
    fn prune_picks(&mut self) -> bool {
        let listed: Vec<String> = self
            .past_sessions()
            .iter()
            .filter(|session| self.picked.contains(&session.id))
            .map(|session| session.id.clone())
            .collect();
        let changed = listed.len() != self.picked.len();
        self.picked = listed;
        if self.picked.is_empty() {
            self.drop_picks();
        }
        changed
    }

    fn move_picked(&mut self, cx: &mut Context<Self>) {
        self.edits += 1;
        let projects = projects_dir(&self.home);
        // Only rows in the list go: never a session that has since been opened in a tab.
        let files: Vec<PathBuf> = self
            .past_sessions()
            .iter()
            .filter(|session| self.picked.contains(&session.id))
            .map(|session| session.path.clone())
            .collect();
        self.drop_picks();
        // shortcut: runs on the window's own thread; move it off if hundreds at once drag.
        let files: Vec<&Path> = files.iter().map(PathBuf::as_path).collect();
        let mut stayed = sessions::trash_all(&projects, &files);
        if let Some(library) = &mut self.library {
            library.retain(|session| !files.contains(&session.path.as_path()) || session.path.exists());
        }
        self.notice = match stayed.len() {
            0 => None,
            1 => stayed.pop(),
            count => Some(format!("{count} sessions could not be moved and stayed.")),
        };
        cx.notify();
    }

    /// Sits under the list while past sessions are picked: how many, then the one question.
    fn pick_bar(&self, count: usize, t: Tokens, cx: &mut Context<Self>) -> impl IntoElement {
        let sessions = if count == 1 { "session" } else { "sessions" };
        let (line, quiet, acts) = if self.pick_ask.is_some() {
            (format!("Move {count} {sessions} to the Trash?"), "Keep", "Move")
        } else {
            (format!("{count} selected"), "Cancel", "Move to Trash")
        };
        div()
            .flex_none()
            .mx(px(8.))
            .mb(px(8.))
            .p(px(10.))
            .rounded(px(10.))
            .bg(t.fill_selected)
            .flex()
            .flex_col()
            .gap(px(8.))
            .child(div().text_size(px(12.)).font_weight(FontWeight::MEDIUM).child(line))
            .child(
                div()
                    .flex()
                    .justify_end()
                    .gap(px(6.))
                    .child(small_button("pick-quiet", quiet, false, t).on_click(cx.listener(
                        |this, _: &ClickEvent, _, cx| {
                            // Keep goes back to the picked rows; Cancel lets them all go.
                            if this.pick_ask.take().is_none() {
                                this.drop_picks();
                            }
                            cx.notify();
                        },
                    )))
                    .child(small_button("pick-acts", acts, true, t).on_click(cx.listener(
                        |this, event: &ClickEvent, _, cx| {
                            // The question lands where the button was: a double-click must
                            // not answer it.
                            if event.click_count() > 1 {
                                return;
                            }
                            match this.pick_ask {
                                None => this.pick_ask = Some(Instant::now()),
                                // A second press on the same spot right after is not an answer.
                                Some(asked) if asked.elapsed() < ASK_SETTLES => {}
                                Some(_) => this.move_picked(cx),
                            }
                            cx.notify();
                        },
                    ))),
            )
    }

    fn filter_key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let keystroke = &event.keystroke;
        if keystroke.modifiers.platform || keystroke.modifiers.control {
            return;
        }
        match keystroke.key.as_str() {
            "escape" => {
                self.filter.clear();
                self.focus_front(window, cx);
            }
            "enter" => {
                let first = self.past_sessions().first().map(|session| session.id.clone());
                if let Some(session_id) = first {
                    self.resume(&session_id, window, cx);
                }
            }
            _ if type_into(&mut self.filter, keystroke) => {}
            _ => return,
        }
        // The list just changed: a row picked before may be out of view now.
        self.drop_picks();
        cx.stop_propagation();
        cx.notify();
    }

    fn start_rename(&mut self, target: Target, window: &mut Window, cx: &mut Context<Self>) {
        let text = match &target {
            Target::Tab(id) => {
                self.tabs.iter().find(|tab| tab.id == *id).map(|tab| tab.title.to_string())
            }
            Target::Session(id) => {
                self.library.iter().flatten().find(|s| &s.id == id).map(|s| s.title.clone())
            }
        };
        let Some(text) = text else {
            return;
        };
        (self.trash_ask, self.notice) = (None, None);
        self.rename = Some(Rename { target, text });
        self.rename_focus.focus(window, cx);
        cx.notify();
    }

    fn rename_key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let keystroke = &event.keystroke;
        if keystroke.modifiers.platform || keystroke.modifiers.control {
            return;
        }
        match keystroke.key.as_str() {
            "escape" => self.rename = None,
            "enter" => self.keep_name(),
            _ => {
                let typed = self.rename.as_mut().is_some_and(|r| type_into(&mut r.text, keystroke));
                if !typed {
                    return;
                }
            }
        }
        if self.rename.is_none() {
            self.focus_front(window, cx);
        }
        cx.stop_propagation();
        cx.notify();
    }

    /// Return in the name field. An empty name keeps the old one.
    fn keep_name(&mut self) {
        let Some(Rename { target, text }) = self.rename.take() else {
            return;
        };
        let title = text.trim();
        if title.is_empty() {
            return;
        }
        self.edits += 1;
        let session_id = match target {
            Target::Session(id) => Some(id),
            Target::Tab(id) => {
                let Some(tab) = self.tabs.iter_mut().find(|tab| tab.id == id) else {
                    return;
                };
                tab.title = title.to_owned().into();
                tab.named = true;
                // A plain shell's name lives in the tab; a session's also goes in its file.
                tab.claude.as_ref().and_then(|claude| claude.session_id.clone())
            }
        };
        let session = self.library.iter_mut().flatten().find(|s| Some(&s.id) == session_id.as_ref());
        if let Some(session) = session
            && !save_name(session, title)
        {
            self.notice = Some("That name could not be saved.".to_owned());
        }
    }

    fn move_to_trash(&mut self, session_id: &str, cx: &mut Context<Self>) {
        self.trash_ask = None;
        self.edits += 1;
        let projects = projects_dir(&self.home);
        if let Some(library) = &mut self.library
            && let Some(index) = library.iter().position(|s| s.id == session_id)
        {
            match sessions::trash(&projects, &library[index].path) {
                Ok(()) => drop(library.remove(index)),
                Err(why) => self.notice = Some(why),
            }
        }
        cx.notify();
    }

    fn toggle_sidebar(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.sidebar_open = !self.sidebar_open;
        if !self.sidebar_open {
            // The fields go away with the sidebar: the keyboard goes back to the tab.
            self.focus_front(window, cx);
        }
        cx.set_menus(menus(self.sidebar_open));
        cx.notify();
    }

    /// Shows or hides the sidebar. With the sidebar away it carries the accent while a
    /// tab waits on the person.
    fn sidebar_toggle(&self, t: Tokens, cx: &mut Context<Self>) -> Stateful<Div> {
        let waiting = !self.sidebar_open
            && self.tabs.iter().any(|tab| matches!(tab.state, TabState::NeedsYou(_)));
        mark("sidebar-toggle", "sidebar.svg", if waiting { t.accent_mark } else { t.text_secondary }, t)
            .on_click(cx.listener(|this, _: &ClickEvent, window, cx| this.toggle_sidebar(window, cx)))
    }

    fn sidebar(&self, t: Tokens, window: &Window, cx: &mut Context<Self>) -> impl IntoElement {
        let past = self.past_sessions();
        let total = self.library.as_ref().map_or(0, Vec::len);
        let note = match &self.library {
            None => Some("Reading your sessions".to_owned()),
            Some(_) if !past.is_empty() => None,
            Some(_) if self.filter.is_empty() => Some("No past sessions yet".to_owned()),
            Some(_) => Some(format!("No session matches \"{}\"", self.filter)),
        };
        let now = SystemTime::now();
        let picked = past.iter().filter(|session| self.picked.contains(&session.id)).count();

        div()
            .w(px(SIDEBAR_WIDTH))
            .h_full()
            .flex_none()
            .flex()
            .flex_col()
            .bg(t.bg_sidebar)
            .child(
                // The window buttons sit on the left; the open part of the strip moves the window.
                div()
                    .h(px(TOP_STRIP))
                    .flex_none()
                    .flex()
                    .items_center()
                    .pr(px(8.))
                    .child(drag_area().flex_1().h_full())
                    .child(self.sidebar_toggle(t, cx)),
            )
            .child(
                div()
                    .flex()
                    .gap(px(8.))
                    .px(px(12.))
                    .pb(px(12.))
                    .child(
                        div()
                            .id("new-session")
                            .flex_1()
                            .h(px(36.))
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded(px(8.))
                            .bg(t.text_primary)
                            .text_color(t.bg_sidebar)
                            .text_size(px(13.))
                            .font_weight(FontWeight::MEDIUM)
                            .cursor_pointer()
                            .hover(|style| style.opacity(0.9))
                            .active(|style| style.opacity(0.75))
                            .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                                this.open(Launch::Claude { resume: None, args: Vec::new() }, window, cx);
                            }))
                            .child("New session"),
                    )
                    .child(
                        div()
                            .id("new-shell")
                            .flex_1()
                            .h(px(36.))
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded(px(8.))
                            .bg(t.fill_hover)
                            .text_size(px(13.))
                            .font_weight(FontWeight::MEDIUM)
                            .cursor_pointer()
                            .hover(move |style| style.bg(t.fill_selected))
                            .active(move |style| style.bg(t.fill_pressed))
                            .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                                this.open(Launch::Shell, window, cx);
                            }))
                            .child("New shell"),
                    ),
            )
            .when(!self.tabs.is_empty(), |sidebar| {
                sidebar.child(section_label("Open", t)).child(
                    // Many open tabs scroll here, so the past sessions keep their room.
                    div()
                        .id("open-tabs")
                        .min_h(px(58.))
                        .max_h(px(280.))
                        .overflow_y_scroll()
                        .flex()
                        .flex_col()
                        .gap(px(2.))
                        .px(px(8.))
                        .pb(px(12.))
                        .children(self.tabs.iter().map(|tab| self.tab_row(tab, t, cx))),
                )
            })
            .child(section_label("Past sessions", t))
            .child(self.filter_field(t, window, cx))
            .when(!self.filter.is_empty(), |sidebar| {
                sidebar.child(
                    div()
                        .px(px(20.))
                        .pt(px(6.))
                        .text_size(px(11.))
                        .text_color(t.text_secondary)
                        .child(format!("{} of {total}", past.len())),
                )
            })
            .when_some(self.notice.clone(), |sidebar, notice| {
                sidebar.child(
                    div()
                        .px(px(20.))
                        .pt(px(8.))
                        .text_size(px(12.))
                        .font_weight(FontWeight::MEDIUM)
                        .child(notice),
                )
            })
            .child(
                // shortcut: every row is laid out each frame; move to a virtual list when
                // the library passes a few thousand sessions.
                div()
                    .id("past-sessions")
                    .flex_1()
                    .min_h(px(96.))
                    .overflow_y_scroll()
                    .flex()
                    .flex_col()
                    .gap(px(2.))
                    .px(px(8.))
                    .pt(px(8.))
                    .pb(px(12.))
                    .when_some(note, |list, note| {
                        list.child(
                            div()
                                .px(px(12.))
                                .py(px(8.))
                                .text_size(px(13.))
                                .text_color(t.text_secondary)
                                .child(note),
                        )
                    })
                    .children(
                        past.into_iter()
                            .enumerate()
                            .map(|(index, session)| self.past_row(index, session, now, picked > 0, t, cx)),
                    ),
            )
            .when(picked > 0, |sidebar| sidebar.child(self.pick_bar(picked, t, cx)))
    }

    fn past_row(
        &self,
        index: usize,
        session: &SessionMeta,
        now: SystemTime,
        picking: bool,
        t: Tokens,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        if self.rename.as_ref().is_some_and(|r| r.target == Target::Session(session.id.clone())) {
            return self.rename_row(("past", index), t, cx);
        }
        let (resume_id, rename_id, trash_id) = (session.id.clone(), session.id.clone(), session.id.clone());
        if self.trash_ask.as_ref() == Some(&session.id) {
            // The Trash can be emptied back, so one plain question is enough. The row
            // grows a line so the whole name of what would go is in view.
            return row(("past", index), t)
                .cursor_default()
                .bg(t.fill_selected)
                .flex_col()
                .items_start()
                .gap(px(6.))
                .py(px(10.))
                .child(div().w_full().truncate().text_size(px(13.)).child(session.title.clone()))
                .child(
                    div()
                        .w_full()
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .child(div().flex_1().text_size(px(12.)).child("Move to Trash?"))
                        .child(small_button(("keep", index), "Keep", false, t).on_click(cx.listener(
                            |this, _: &ClickEvent, _, cx| {
                                this.trash_ask = None;
                                cx.notify();
                            },
                        )))
                        .child(small_button(("move", index), "Move", true, t).on_click(cx.listener(
                            move |this, _: &ClickEvent, _, cx| this.move_to_trash(&trash_id, cx),
                        ))),
                )
                .into_any_element();
        }
        let place = format!(
            "{} · {}",
            display_path(&session.last_cwd, &self.home),
            when(session.modified, now)
        );
        if picking {
            // Picking several: a click picks or drops the row, and the marks stay away.
            let picked = self.picked.contains(&session.id);
            return row(("past", index), t)
                .when(picked, |row| row.bg(t.fill_selected))
                .when(!picked, |row| row.hover(move |style| style.bg(t.fill_hover)))
                .active(move |style| style.bg(t.fill_pressed))
                .on_click(cx.listener(move |this, event: &ClickEvent, _, cx| {
                    this.pick(&resume_id, event.modifiers().shift, cx);
                }))
                .child(row_text(session.title.clone(), FontWeight::NORMAL, place, t.text_secondary))
                .when(picked, |row| {
                    row.child(svg().path("check.svg").size(px(16.)).flex_none().text_color(t.text_primary))
                })
                .into_any_element();
        }
        let group = SharedString::from(format!("past-{index}"));
        let posed = index == 0 && self.pose.as_deref() == Some("marks");
        row(("past", index), t)
            .group(group.clone())
            .relative()
            .when(posed, |row| row.bg(t.fill_hover))
            .hover(move |style| style.bg(t.fill_hover))
            .active(move |style| style.bg(t.fill_pressed))
            .on_click(cx.listener(move |this, event: &ClickEvent, window, cx| {
                if event.modifiers().shift {
                    // A Shift-click starts picking several to move to the Trash.
                    this.pick(&resume_id, true, cx);
                } else if event.click_count() < 2 {
                    // The list moves under the pointer: a second click would open another one.
                    this.resume(&resume_id, window, cx);
                }
            }))
            .child(row_text(session.title.clone(), FontWeight::NORMAL, place, t.text_secondary))
            .child(row_marks(group, t.fill_hover, posed, t, [
                mark(("rename-past", index), "rename.svg", t.text_secondary, t).on_click(cx.listener(
                    move |this, _: &ClickEvent, window, cx| {
                        cx.stop_propagation();
                        this.start_rename(Target::Session(rename_id.clone()), window, cx);
                    },
                )),
                mark(("trash-past", index), "trash.svg", t.text_secondary, t).on_click(cx.listener(
                    move |this, _: &ClickEvent, window, cx| {
                        cx.stop_propagation();
                        (this.rename, this.notice) = (None, None);
                        this.trash_ask = Some(trash_id.clone());
                        this.focus_front(window, cx);
                        cx.notify();
                    },
                )),
            ]))
            .into_any_element()
    }

    /// A row while its name is typed: Return keeps the name, Escape drops it.
    fn rename_row(&self, id: impl Into<ElementId>, t: Tokens, cx: &mut Context<Self>) -> AnyElement {
        let text = self.rename.as_ref().map(|rename| rename.text.clone()).unwrap_or_default();
        row(id, t)
            .cursor_default()
            .px(px(4.))
            .child(
                text_field(true, t)
                    .flex_1()
                    .min_w_0()
                    .track_focus(&self.rename_focus)
                    .on_key_down(cx.listener(Self::rename_key))
                    .child(div().truncate().child(text))
                    .child(caret(t)),
            )
            .into_any_element()
    }

    fn tab_row(&self, tab: &Tab, t: Tokens, cx: &mut Context<Self>) -> AnyElement {
        let id = tab.id;
        if self.rename.as_ref().is_some_and(|rename| rename.target == Target::Tab(id)) {
            return self.rename_row(("tab", id), t, cx);
        }
        let front = self.active == Some(id);
        let place = display_path(&tab.cwd, &self.home);
        let (line, line_color) = match &tab.state {
            TabState::Shell => (place, t.text_secondary),
            TabState::Ready => (format!("Ready · {place}"), t.text_secondary),
            TabState::Working => (format!("Working · {place}"), t.text_secondary),
            TabState::NeedsYou(ask) => (ask.clone(), t.accent_text),
            TabState::Done => (format!("Done · {place}"), t.text_secondary),
        };
        // The quiet states stay quiet. Motion and color step in when Claude acts or waits.
        let dot = |size: f32| div().size(px(size)).rounded_full();
        let mark: AnyElement = match &tab.state {
            TabState::NeedsYou(_) => dot(8.).bg(t.accent_mark).into_any_element(),
            TabState::Working => dot(8.)
                .bg(t.text_primary)
                .with_animation(
                    ("working", id),
                    Animation::new(Duration::from_millis(1600))
                        .repeat()
                        .with_easing(pulsating_between(0.3, 1.0)),
                    |dot, delta| dot.opacity(delta),
                )
                .into_any_element(),
            TabState::Done if tab.unread => dot(8.).bg(t.text_primary).into_any_element(),
            _ => dot(6.).bg(t.text_secondary).opacity(0.5).into_any_element(),
        };
        // A waiting row and the front row keep their own fill under the pointer.
        let (rest, held) = match (&tab.state, front) {
            (TabState::NeedsYou(_), _) => (t.accent_fill, true),
            (_, true) => (t.fill_selected, true),
            _ => (gpui::transparent_black().into(), false),
        };
        let posed = self.pose.as_deref() == Some("marks");
        let weight = if tab.unread { FontWeight::SEMIBOLD } else { FontWeight::MEDIUM };
        let group = SharedString::from(format!("tab-{id}"));

        row(("tab", id), t)
            .group(group.clone())
            .relative()
            .bg(rest)
            .when(!held, |row| row.hover(move |style| style.bg(t.fill_hover)))
            .active(move |style| style.bg(t.fill_pressed))
            .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                this.activate(id, window, cx);
            }))
            .child(div().w(px(8.)).flex_none().flex().justify_center().child(mark))
            .child(row_text(tab.title.clone(), weight, line, line_color))
            .child(row_marks(group, if held { rest } else { t.fill_hover }, posed, t, [
                self::mark(("rename", id), "rename.svg", t.text_secondary, t).on_click(cx.listener(
                    move |this, _: &ClickEvent, window, cx| {
                        cx.stop_propagation();
                        this.start_rename(Target::Tab(id), window, cx);
                    },
                )),
                self::mark(("close", id), "close.svg", t.text_secondary, t).on_click(cx.listener(
                    move |this, event: &ClickEvent, window, cx| {
                        cx.stop_propagation();
                        if event.click_count() < 2 {
                            this.close(id, window, cx);
                        }
                    },
                )),
            ]))
            .into_any_element()
    }

    fn filter_field(&self, t: Tokens, window: &Window, cx: &mut Context<Self>) -> impl IntoElement {
        let focused = self.filter_focus.is_focused(window);
        text_field(focused, t)
            .id("filter")
            .track_focus(&self.filter_focus)
            .mx(px(12.))
            .on_key_down(cx.listener(Self::filter_key))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, window, cx| {
                    this.filter_focus.focus(window, cx);
                    cx.notify();
                }),
            )
            .when(focused && self.filter.is_empty(), |field| field.child(caret(t)))
            .child(if self.filter.is_empty() {
                div().text_color(t.text_secondary).child("Search past sessions")
            } else {
                div().truncate().child(self.filter.clone())
            })
            .when(focused && !self.filter.is_empty(), |field| field.child(caret(t)))
    }

    fn main_column(&self, t: Tokens, cx: &mut Context<Self>) -> impl IntoElement {
        let front = self.active.and_then(|id| self.tabs.iter().find(|tab| tab.id == id));
        let toggle = if self.sidebar_open { None } else { Some(self.sidebar_toggle(t, cx)) };
        div()
            .flex_1()
            .min_w_0()
            .h_full()
            .flex()
            .flex_col()
            .child(
                div()
                    .h(px(TOP_STRIP))
                    .flex_none()
                    .flex()
                    .items_center()
                    // With the sidebar away: room for the window buttons, then the way back.
                    .when_some(toggle, |strip, toggle| {
                        strip.child(drag_area().w(px(78.)).h_full().flex_none()).child(toggle)
                    })
                    .child(
                        drag_area()
                            .flex_1()
                            .min_w_0()
                            .h_full()
                            .px(px(if self.sidebar_open { 16. } else { 10. }))
                            .flex()
                            .items_center()
                            .gap(px(10.))
                            .when_some(front, |strip, tab| {
                                strip
                                    .child(
                                        div()
                                            .truncate()
                                            .text_size(px(13.))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .child(tab.title.clone()),
                                    )
                                    .child(
                                        div()
                                            .flex_none()
                                            .text_size(px(12.))
                                            .text_color(t.text_secondary)
                                            .child(display_path(&tab.cwd, &self.home)),
                                    )
                            }),
                    ),
            )
            .child(match front {
                Some(tab) => div()
                    .flex_1()
                    .min_h_0()
                    .px(px(12.))
                    .pb(px(12.))
                    // No hook fires when a permission is answered or a reply is stopped with
                    // Escape (checked on Claude Code 2.1.346), so those keys are read here.
                    .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                        let front = this.active;
                        let Some(tab) = this.tabs.iter_mut().find(|tab| Some(tab.id) == front)
                        else {
                            return;
                        };
                        tab.state = match (&tab.state, event.keystroke.key.as_str()) {
                            (TabState::Working | TabState::NeedsYou(_), "escape") => TabState::Ready,
                            // Return or an option's number answers; arrows and Tab do not.
                            (TabState::NeedsYou(_), key) if key == "enter" || key.parse::<u8>().is_ok() => {
                                TabState::Working
                            }
                            _ => return,
                        };
                        cx.notify();
                    }))
                    .child(tab.terminal.clone()),
                None => div()
                    .flex_1()
                    .flex()
                    .flex_col()
                    .items_center()
                    .justify_center()
                    .gap(px(6.))
                    .child(
                        div().text_size(px(15.)).font_weight(FontWeight::SEMIBOLD).child("Nothing open"),
                    )
                    .child(
                        div()
                            .text_size(px(13.))
                            .text_color(t.text_secondary)
                            .child("Pick a past session on the left, or start a new one."),
                    ),
            })
    }
}

impl Render for Root {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = theme::tokens(self.dark);
        let sidebar = self.sidebar_open.then(|| self.sidebar(t, window, cx).into_any_element());
        div()
            .size_full()
            .flex()
            .bg(t.bg_page)
            .text_color(t.text_primary)
            .font_family(".SystemUIFont")
            .track_focus(&self.focus)
            .on_action(cx.listener(|this, _: &NewSession, window, cx| {
                this.open(Launch::Claude { resume: None, args: Vec::new() }, window, cx);
            }))
            .on_action(cx.listener(|this, _: &NewShell, window, cx| {
                this.open(Launch::Shell, window, cx);
            }))
            .on_action(cx.listener(|this, _: &CloseTab, window, cx| {
                if let Some(id) = this.active {
                    this.close(id, window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &FindSession, window, cx| {
                if !this.sidebar_open {
                    this.toggle_sidebar(window, cx);
                }
                this.filter_focus.focus(window, cx);
                cx.notify();
            }))
            .on_action(cx.listener(|this, _: &ToggleSidebar, window, cx| {
                this.toggle_sidebar(window, cx);
            }))
            .children(sidebar)
            .child(self.main_column(t, cx))
    }
}

fn section_label(text: &'static str, t: Tokens) -> impl IntoElement {
    div()
        .px(px(20.))
        .pb(px(6.))
        .text_size(px(11.))
        .font_weight(FontWeight::MEDIUM)
        .text_color(t.text_secondary)
        .child(text)
}

/// The few icons the window uses, drawn for this app and built into it.
struct Icons;

impl AssetSource for Icons {
    fn load(&self, path: &str) -> gpui::Result<Option<Cow<'static, [u8]>>> {
        let icon: &[u8] = match path {
            "sidebar.svg" => include_bytes!("icons/sidebar.svg"),
            "rename.svg" => include_bytes!("icons/rename.svg"),
            "trash.svg" => include_bytes!("icons/trash.svg"),
            "close.svg" => include_bytes!("icons/close.svg"),
            "check.svg" => include_bytes!("icons/check.svg"),
            _ => return Ok(None),
        };
        Ok(Some(Cow::Borrowed(icon)))
    }

    fn list(&self, _path: &str) -> gpui::Result<Vec<SharedString>> {
        Ok(Vec::new())
    }
}

fn menus(sidebar_open: bool) -> Vec<Menu> {
    let sidebar = if sidebar_open { "Hide Sidebar" } else { "Show Sidebar" };
    vec![
        Menu::new("Cargo").items([MenuItem::action("Quit Cargo", Quit)]),
        Menu::new("File").items([
            MenuItem::action("New Session", NewSession),
            MenuItem::action("New Shell", NewShell),
            MenuItem::action("Find Session", FindSession),
            MenuItem::separator(),
            MenuItem::action("Close Tab", CloseTab),
        ]),
        Menu::new("View").items([MenuItem::action(sidebar, ToggleSidebar)]),
    ]
}

/// Typing shared by the two text fields. True when the key changed the text.
// shortcut: typing and Backspace only (no caret movement, selection or paste); swap in a
// full text input when a field needs them.
fn type_into(text: &mut String, keystroke: &Keystroke) -> bool {
    match (keystroke.key.as_str(), &keystroke.key_char) {
        ("backspace", _) => drop(text.pop()),
        (_, Some(typed)) if !typed.chars().any(char::is_control) => text.push_str(typed),
        _ => return false,
    }
    true
}

/// How long the question "Move n sessions to the Trash?" must be up before Move answers it.
const ASK_SETTLES: Duration = Duration::from_millis(800);

/// The ids from `from` to `to` in list order, both ends included, whichever comes first.
/// Only `to` when `from` is not in the list.
fn span(list: &[&str], from: Option<&str>, to: &str) -> Vec<String> {
    let at = |id: &str| list.iter().position(|listed| *listed == id);
    match (from.and_then(at), at(to)) {
        (Some(a), Some(b)) => list[a.min(b)..=a.max(b)].iter().map(|id| (*id).to_owned()).collect(),
        _ => vec![to.to_owned()],
    }
}

/// Where Claude Code keeps its sessions. TERMINAL_BETA_PROJECTS names another folder, for
/// a picture that must not show the person's own sessions.
fn projects_dir(home: &Path) -> PathBuf {
    std::env::var_os("TERMINAL_BETA_PROJECTS")
        .map_or_else(|| home.join(".claude/projects"), PathBuf::from)
}

/// Writes a name into the session's file, unless it is the name already there. False when
/// the file could not be written.
fn save_name(session: &mut SessionMeta, title: &str) -> bool {
    if session.title == title {
        return true;
    }
    if let Err(error) = sessions::rename(&session.path, title) {
        eprintln!("terminal-beta: could not name {}: {error}", session.path.display());
        return false;
    }
    session.title = title.to_owned();
    session.named = true;
    true
}

/// A part of a top strip that moves the window when dragged.
fn drag_area() -> Div {
    div().on_mouse_down(MouseButton::Left, |_, window, _| window.start_window_move())
}

/// A filled text field. The ring is the focus mark; it holds its 2px at rest so nothing shifts.
fn text_field(focused: bool, t: Tokens) -> Div {
    div()
        .h(px(32.))
        .px(px(10.))
        .flex()
        .items_center()
        .rounded(px(8.))
        .bg(t.fill_hover)
        .border_2()
        .border_color(if focused { t.text_secondary } else { gpui::transparent_black().into() })
        .text_size(px(13.))
}

fn caret(t: Tokens) -> Div {
    div().w(px(1.5)).h(px(15.)).flex_none().bg(t.text_primary)
}

/// A small icon button.
fn mark(id: impl Into<ElementId>, icon: &'static str, color: Rgba, t: Tokens) -> Stateful<Div> {
    div()
        .id(id)
        .size(px(28.))
        .flex_none()
        .flex()
        .items_center()
        .justify_center()
        .rounded(px(6.))
        .cursor_pointer()
        .hover(move |style| style.bg(t.fill_selected))
        .active(move |style| style.bg(t.fill_pressed))
        .child(svg().path(icon).size(px(16.)).text_color(color))
}

/// Marks that sit over the end of a row while the pointer is on it. `fill` is the row's
/// own fill then: the text under the marks fades into that color.
fn row_marks(
    group: SharedString,
    fill: Rgba,
    shown: bool,
    t: Tokens,
    marks: impl IntoIterator<Item = Stateful<Div>>,
) -> impl IntoElement {
    // The fill is a tint: laid over the sidebar it is the solid color the row shows.
    let mix = |tint: f32, base: f32| tint * fill.a + base * (1. - fill.a);
    let solid = Rgba {
        r: mix(fill.r, t.bg_sidebar.r),
        g: mix(fill.g, t.bg_sidebar.g),
        b: mix(fill.b, t.bg_sidebar.b),
        a: 1.,
    };
    let clear = Rgba { a: 0., ..solid };
    div()
        .absolute()
        .top_0()
        .bottom_0()
        .right(px(6.))
        .flex()
        .when(!shown, |marks| marks.invisible().group_hover(group, |style| style.visible()))
        .child(div().w(px(24.)).h_full().bg(linear_gradient(
            90.,
            linear_color_stop(clear, 0.),
            linear_color_stop(solid, 1.),
        )))
        .child(div().h_full().flex().items_center().bg(solid).children(marks))
}

/// One of the two answers on a row that asks a question. `acts` is the one that does it.
fn small_button(id: impl Into<ElementId>, label: &'static str, acts: bool, t: Tokens) -> Stateful<Div> {
    let button = div()
        .id(id)
        .h(px(26.))
        .px(px(10.))
        .flex()
        .items_center()
        .rounded(px(6.))
        .text_size(px(12.))
        .font_weight(FontWeight::MEDIUM)
        .cursor_pointer()
        .child(label);
    if acts {
        button
            .bg(t.text_primary)
            .text_color(t.bg_sidebar)
            .hover(|style| style.opacity(0.9))
            .active(|style| style.opacity(0.75))
    } else {
        button
            .bg(t.fill_hover)
            .hover(move |style| style.bg(t.fill_selected))
            .active(move |style| style.bg(t.fill_pressed))
    }
}

/// A pressable sidebar row: 44px tall, the whole row is the target.
fn row(id: impl Into<ElementId>, _t: Tokens) -> Stateful<Div> {
    div()
        .id(id)
        .min_h(px(44.))
        .flex_none()
        .px(px(12.))
        .flex()
        .items_center()
        .gap(px(10.))
        .rounded(px(8.))
        .cursor_pointer()
}

fn row_text(
    title: impl Into<SharedString>,
    weight: FontWeight,
    line: String,
    line_color: gpui::Rgba,
) -> impl IntoElement {
    div()
        .flex_1()
        .min_w_0()
        .flex()
        .flex_col()
        .child(div().truncate().text_size(px(13.)).font_weight(weight).child(title.into()))
        .child(div().truncate().text_size(px(11.)).text_color(line_color).child(line))
}

/// The folder as a person reads it: `~/Desktop/site`, not `/Users/name/Desktop/site`.
fn display_path(path: &Path, home: &Path) -> String {
    match path.strip_prefix(home) {
        Ok(rest) if rest.as_os_str().is_empty() => "~".to_owned(),
        Ok(rest) => format!("~/{}", rest.display()),
        Err(_) => path.display().to_string(),
    }
}

/// How long ago, then a month/day/year date once it is over a week.
fn when(then: SystemTime, now: SystemTime) -> String {
    let seconds = now.duration_since(then).map_or(0, |age| age.as_secs());
    match seconds {
        0..60 => "now".to_owned(),
        60..3_600 => format!("{}m ago", seconds / 60),
        3_600..86_400 => format!("{}h ago", seconds / 3_600),
        86_400..604_800 => format!("{}d ago", seconds / 86_400),
        _ => jiff::Timestamp::try_from(then).map_or_else(
            |_| String::new(),
            |stamp| {
                stamp.to_zoned(jiff::tz::TimeZone::system()).strftime("%m/%d/%Y").to_string()
            },
        ),
    }
}

/// Removes the hook files left by runs that are no longer alive (a crash skips the cleanup).
fn remove_dead_runs(run_root: &Path) {
    let Ok(runs) = std::fs::read_dir(run_root) else {
        return;
    };
    for run in runs.flatten() {
        let pid = run.file_name().to_string_lossy().into_owned();
        let alive = std::process::Command::new("/bin/kill")
            .args(["-0", &pid])
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|status| status.success());
        if !alive {
            let _ = std::fs::remove_dir_all(run.path());
        }
    }
}

fn main() {
    // `terminal-beta --claude <args>` opens on a Claude session started with those
    // arguments, such as a first prompt. `terminal-beta --resume <id>` opens a past one.
    let mut args = std::env::args().skip(1);
    let first = match args.next().as_deref() {
        Some("--claude") => Launch::Claude { resume: None, args: args.collect() },
        Some("--resume") => {
            let home = PathBuf::from(std::env::var_os("HOME").unwrap_or_default());
            let id = args.next().unwrap_or_default();
            match sessions::find(&projects_dir(&home), &id) {
                Some(session) => Launch::Claude { resume: Some(session), args: args.collect() },
                None => {
                    eprintln!("terminal-beta: no saved session with the id \"{id}\"");
                    std::process::exit(2);
                }
            }
        }
        _ => Launch::Shell,
    };

    application().with_assets(Icons).run(move |cx: &mut App| {
        cx.bind_keys([
            KeyBinding::new("cmd-n", NewSession, None),
            KeyBinding::new("cmd-t", NewShell, None),
            KeyBinding::new("cmd-w", CloseTab, None),
            KeyBinding::new("cmd-p", FindSession, None),
            KeyBinding::new("cmd-b", ToggleSidebar, None),
            KeyBinding::new("cmd-q", Quit, None),
        ]);
        cx.on_action(|_: &Quit, cx| cx.quit());
        cx.set_menus(menus(std::env::var("TERMINAL_BETA_POSE").as_deref() != Ok("hidden")));
        cx.on_window_closed(|cx, _| cx.quit()).detach();

        // The checks run while the person works. Their window never takes the keyboard and
        // shows only a corner at the edge of the screen; it still paints, and is captured, whole.
        let check = std::env::var_os("TERMINAL_BETA_NO_ACTIVATE").is_some();
        let mut bounds = Bounds::centered(None, size(px(1180.), px(760.)), cx);
        if check && let Some(display) = cx.primary_display() {
            bounds.origin = display.bounds().bottom_right() - point(px(16.), px(16.));
        }
        cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                window_min_size: Some(size(px(760.), px(420.))),
                focus: !check,
                kind: if check { WindowKind::PopUp } else { WindowKind::Normal },
                titlebar: Some(TitlebarOptions {
                    title: Some("Cargo".into()),
                    appears_transparent: true,
                    traffic_light_position: Some(point(px(16.), px(15.))),
                }),
                ..Default::default()
            },
            move |window, cx| cx.new(|cx| Root::new(first, window, cx)),
        )
        .detach_and_log_err(cx);
        if !check {
            cx.activate(true);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_shift_click_takes_every_row_between_the_two_clicks() {
        let list = ["a", "b", "c", "d"];
        assert_eq!(span(&list, Some("b"), "d"), ["b", "c", "d"]);
        assert_eq!(span(&list, Some("d"), "b"), ["b", "c", "d"]);
        assert_eq!(span(&list, Some("c"), "c"), ["c"]);
        // No earlier click, or one that search has since hidden: only the row clicked.
        assert_eq!(span(&list, None, "c"), ["c"]);
        assert_eq!(span(&list, Some("gone"), "a"), ["a"]);
    }

    #[test]
    fn a_field_takes_text_and_backspace_and_nothing_else() {
        let mut text = String::new();
        assert!(type_into(&mut text, &Keystroke::parse("a").unwrap().with_simulated_ime()));
        assert!(type_into(&mut text, &Keystroke::parse("shift-b").unwrap().with_simulated_ime()));
        assert!(!type_into(&mut text, &Keystroke::parse("left").unwrap().with_simulated_ime()));
        assert!(!type_into(&mut text, &Keystroke::parse("tab").unwrap().with_simulated_ime()));
        assert_eq!(text, "aB");
        assert!(type_into(&mut text, &Keystroke::parse("backspace").unwrap()));
        assert_eq!(text, "a");
    }

    #[test]
    fn paths_read_from_home() {
        let home = Path::new("/Users/someone");
        assert_eq!(display_path(home, home), "~");
        assert_eq!(display_path(Path::new("/Users/someone/Desktop/site"), home), "~/Desktop/site");
        assert_eq!(display_path(Path::new("/private/tmp/x"), home), "/private/tmp/x");
    }

    #[test]
    fn recent_times_are_relative_and_old_ones_are_month_day_year() {
        let now = SystemTime::now();
        let ago = |seconds: u64| when(now - Duration::from_secs(seconds), now);
        assert_eq!(ago(5), "now");
        assert_eq!(ago(59 * 60), "59m ago");
        assert_eq!(ago(5 * 3_600), "5h ago");
        assert_eq!(ago(6 * 86_400), "6d ago");
        let date = ago(30 * 86_400);
        let parts: Vec<&str> = date.split('/').collect();
        assert_eq!(parts.len(), 3, "{date}");
        assert_eq!(parts[2].len(), 4, "{date}");
    }
}
