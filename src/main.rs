mod hooks;
#[cfg(target_os = "macos")]
mod promise;
mod sessions;
mod theme;

use std::borrow::Cow;
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use gpui::{
    Animation, AnimationExt as _, AnyElement, App, AssetSource, Bounds, ClickEvent, Context, Div,
    DragMoveEvent, ElementId, Entity, ExternalPaths, FileDropEvent, FocusHandle, FontWeight,
    KeyBinding, KeyDownEvent, Keystroke, Menu, MenuItem, MouseButton, MouseDownEvent, MouseUpEvent, PlatformInput,
    Rgba, ScrollHandle, SharedString, Stateful, Subscription, Svg, TitlebarOptions, Transformation, Window, WindowBounds, WindowKind,
    WindowHandle, WindowOptions, actions, div, linear_color_stop, linear_gradient, percentage, point, prelude::*,
    pulsating_between, px, size, svg,
};
use gpui_libghostty::{ClipboardOperation, TerminalConfiguration, TerminalOptions};
use gpui_platform::application;

use hooks::{EventTail, TabState};
use sessions::SessionMeta;
use theme::Tokens;

gpui_libghostty::bind_gpui!(gpui);

actions!(terminal_beta, [NewSession, NewShell, Record, CloseTab, FindSession, ToggleSidebar, Quit]);

const SIDEBAR_WIDTH: f32 = 272.0;
/// The narrowest the terminal goes when the transcript panel is open (about 32 columns).
const TERMINAL_MIN: f32 = 260.0;
/// Height of the strip that holds the window buttons and the open tab's name.
const TOP_STRIP: f32 = 44.0;

enum Launch {
    Shell,
    Claude { resume: Option<SessionMeta>, args: Vec<String> },
}

/// `listen` (Apple's speech engine on this Mac, `listen/main.swift`) recording the microphone.
struct Recorder {
    child: std::process::Child,
    /// Everything it prints: one line per phrase heard, then where it saved.
    log: PathBuf,
    /// Asked to stop and saving; the button is already back to rest.
    stopping: bool,
    /// The tab in front when it started: the transcript's path is typed there once it saves.
    tab: Option<usize>,
    /// For the time shown in the session's header, and the second it last showed.
    started: std::time::Instant,
    shown: u64,
    /// Apple's guess at the words still being said (`<log>.draft`), shown dim under the lines.
    draft: String,
}

/// One input the Mac can record from (`listen --inputs`): a device and one of its inputs.
#[derive(Clone, Debug, PartialEq)]
struct Input {
    /// The device's own id, the same after a restart or a replug.
    uid: String,
    /// From 1.
    channel: u32,
    device: String,
    name: String,
    /// The first input of the Mac's default device: what records while nothing is picked.
    default: bool,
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
    /// A question may be on screen, where a typed Return would answer it. True until the session
    /// starts: Claude Code asks about the folder first and no hook says so.
    asking: bool,
    /// The person put a draft away with Control-S, and a second one would bring it back.
    stashed: bool,
    /// The voice call Talk started here, until Hang up or until it ends by itself. Read it through
    /// `on_call`: one that never connected stays here in case it still does.
    call: Option<Call>,
}

impl ClaudeTab {
    fn on_call(&self) -> Option<&Call> {
        self.call.as_ref().filter(|call| !call.given_up())
    }
}

/// How many levels a call keeps, one bar each: about five seconds.
const CALL_BARS: usize = 48;

/// A voice call: how loud each side is, for the bar under the terminal.
struct Call {
    /// `listen --call`, which follows the call's sound and leaves with 0 when the call is over.
    /// None once it could not go on: the bars go, and only the press ends the call here.
    meter: Option<std::process::Child>,
    level_file: PathBuf,
    you: VecDeque<f32>,
    claude: VecDeque<f32>,
    /// The call is connected, not only asked for.
    live: bool,
    started: Instant,
    /// Seconds the clock shows.
    shown: u64,
}

impl Call {
    /// `claude` is the process id of the Claude Code session the call is in.
    fn start(claude: Option<u64>, level_file: PathBuf, input: Option<(String, u32, String)>) -> Self {
        let _ = std::fs::remove_file(&level_file);
        let meter = claude.and_then(|claude| {
            std::process::Command::new(listen_path())
                .args(["--call", &claude.to_string()])
                .env("LISTEN_LEVEL", &level_file)
                .envs(input.iter().flat_map(|(uid, channel, _)| {
                    [("LISTEN_DEVICE", uid.clone()), ("LISTEN_CHANNEL", channel.to_string())]
                }))
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .ok()
        });
        let quiet = VecDeque::from([0.; CALL_BARS]);
        Self { meter, level_file, you: quiet.clone(), claude: quiet, live: false, started: Instant::now(), shown: 0 }
    }

    /// Takes the latest levels, "<you> <claude> <1 once connected>"; true when something moved.
    fn read_level(&mut self) -> bool {
        let text = std::fs::read_to_string(&self.level_file).unwrap_or_default();
        let mut levels = text.split_whitespace().map(|level| level.parse().unwrap_or(0.));
        let you = push_level(&mut self.you, levels.next().unwrap_or(0.));
        let claude = push_level(&mut self.claude, levels.next().unwrap_or(0.));
        let connected = !self.live && levels.next() == Some(1.);
        if connected {
            (self.live, self.started) = (true, Instant::now());
        }
        you || claude || connected
    }

    /// Asked for a while ago and never connected: refused, or a permission question is still waiting.
    /// Talk is back then; if the call connects after all, so does its bar.
    fn given_up(&self) -> bool {
        self.meter.is_some() && !self.live && self.started.elapsed() > Duration::from_secs(30)
    }

    /// What is going on, in words. Claude first: its voice from the speakers reaches the microphone too.
    fn says(&self, state: &TabState) -> &'static str {
        match state {
            TabState::NeedsYou(_) => "Answer on screen",
            _ if self.meter.is_none() => "On a call",
            _ if !self.live => "Connecting",
            _ if lately(&self.claude) > 0.15 => "Claude is talking",
            _ if lately(&self.you) > 0.15 => "Hearing you",
            TabState::Working => "Claude is working",
            _ => "Listening",
        }
    }
}

impl Drop for Call {
    fn drop(&mut self) {
        if let Some(meter) = &mut self.meter {
            let _ = meter.kill();
            let _ = meter.wait();
        }
        let _ = std::fs::remove_file(&self.level_file);
    }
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
    /// Picking several past sessions to go to the Trash together: from Select, or a Shift- or
    /// Command-click on a past row, until Cancel or the move. A click on a past row picks or
    /// drops it then, and never opens it.
    picking: bool,
    /// Ids of the past sessions picked.
    picked: Vec<String>,
    /// The row clicked last while picking: a Shift-click takes every row from it to the new one.
    pick_from: Option<String>,
    /// When "Move to Trash" was pressed for the picked rows: the bar asks from then on.
    pick_ask: Option<Instant>,
    /// Every past session is listed, by day, not only the newest few.
    show_all: bool,
    /// When a press last put another button under the pointer (Select became Select all, the
    /// bar began or stopped asking): see `stray`.
    swapped: Instant,
    /// A newer read of the sessions arrived while rows were being picked and was not shown:
    /// a list that moves under the pointer picks the wrong row. Read again once picking ends.
    held: bool,
    /// One line under the search field when something asked for could not be done.
    notice: Option<String>,
    /// The microphone recording, running beside whatever tab is in front.
    recorder: Option<Recorder>,
    /// Earlier recordings still saving after a new one started: each one's path still goes to its session.
    saving: Vec<Recorder>,
    /// What the mic heard lately, 0 to 1, oldest first: the bars at the foot of the transcript.
    levels: VecDeque<f32>,
    /// Every line the recording wrote (which mic, each phrase, then where it saved), shown in a
    /// panel right of the terminal. Open from the press until it is closed.
    transcript: Option<Vec<String>>,
    transcript_scroll: ScrollHandle,
    /// The input menu under the cog beside Record, while it is open.
    input_menu: Option<WindowHandle<InputMenu>>,
    /// When it last closed on its own: the press on the cog that closed it must not open it again.
    menu_closed: Option<Instant>,
    /// Stopped recordings' saved text, each to be typed into the session it began in once that
    /// session is in front and no field holds the keyboard.
    pending_transcripts: Vec<(usize, PathBuf)>,
    /// Set by TERMINAL_BETA_POSE=rename|trash|marks|hidden|menu, to capture what otherwise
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

        let root = cx.weak_entity();
        // Deferred: this runs inside whatever closed the window, which can be the main view itself.
        let menu_gone = cx.on_window_closed(move |cx, id| {
            let root = root.clone();
            cx.defer(move |cx| {
                let _ = root.update(cx, |this, cx| {
                    if this.input_menu.is_some_and(|menu| menu.window_id() == id) {
                        (this.input_menu, this.menu_closed) = (None, Some(Instant::now()));
                        cx.notify();
                    }
                });
            });
        });
        let subscriptions = vec![
            menu_gone,
            // A press on anything that is not a field lands on the window: the keyboard goes
            // on to the tab in front.
            cx.on_focus(&focus, window, |this, window, cx| this.focus_front(window, cx)),
            // A name half typed is dropped when the keyboard goes anywhere else.
            cx.on_blur(&rename_focus, window, |this, _, cx| {
                this.rename = None;
                cx.notify();
            }),
            cx.observe_window_activation(window, |this, window, cx| {
                if window.is_window_active() {
                    this.close_input_menu(cx);
                }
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
        // The bars move ten times a second while it records; the rest of the app keeps its pace.
        cx.spawn_in(window, async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_millis(100)).await;
                if this.update(cx, |this, cx| this.read_level(cx)).is_err() {
                    break;
                }
            }
        })
        .detach();

        if pose.as_deref() == Some("menu") {
            // Opens the input menu, then closes it from inside the main view, the path a press
            // elsewhere in Cargo takes.
            cx.spawn_in(window, async move |this, cx| {
                cx.background_executor().timer(Duration::from_millis(1500)).await;
                this.update_in(cx, |this, window, cx| this.toggle_input_menu(window, cx)).ok();
                cx.background_executor().timer(Duration::from_millis(2500)).await;
                let closed = this.update(cx, |this, cx| {
                    let open = this.input_menu.is_some();
                    this.close_input_menu(cx);
                    open
                });
                eprintln!(
                    "terminal-beta: {}",
                    if closed.unwrap_or(false) { "the input menu opened and closed" } else { "the input menu did not open" }
                );
            })
            .detach();
        }

        let mut this = Self {
            focus,
            sidebar_open: pose.as_deref() != Some("hidden"),
            rename: None,
            rename_focus,
            trash_ask: None,
            picking: false,
            picked: Vec::new(),
            pick_from: None,
            pick_ask: None,
            show_all: false,
            swapped: Instant::now(),
            held: false,
            notice: None,
            recorder: None,
            saving: Vec::new(),
            levels: VecDeque::from([0.; 7]),
            transcript: None,
            transcript_scroll: ScrollHandle::new(),
            pending_transcripts: Vec::new(),
            input_menu: None,
            menu_closed: None,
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
                let claude = ClaudeTab { events: EventTail::new(events), settings, session_id, asking: true, stashed: false, call: None };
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
        #[cfg(target_os = "macos")]
        {
            promise::install();
            promise::FRONT.store(self.active.map_or(0, |id| id + 1), std::sync::atomic::Ordering::Relaxed);
        }
        let ended: Vec<usize> = self
            .tabs
            .iter()
            .filter(|tab| !tab.terminal.read(cx).is_alive())
            .map(|tab| tab.id)
            .collect();
        for id in ended {
            self.close(id, window, cx);
        }

        // "cd " typed, then made-up paths let go over the terminal, by the events a real drag
        // sends. A plain mouse-up ends it: the file-drop one brings the app to the front.
        if self.pose.as_deref() == Some("drop") && self.library.is_some() {
            self.pose = None;
            let position = point(px(SIDEBAR_WIDTH + 200.), px(300.));
            let made_up = ["/tmp/Made up folder (1)", "/tmp/notes.txt"].map(PathBuf::from);
            let paths = ExternalPaths(made_up.into_iter().collect());
            window.defer(cx, move |window, cx| {
                for key in ["c", "d", "space"] {
                    window.dispatch_keystroke(Keystroke::parse(key).unwrap(), cx);
                }
                let entered = FileDropEvent::Entered { position, paths };
                window.dispatch_event(PlatformInput::FileDrop(entered), cx);
                // Its own turn, as from the system: after what the drag entering queued.
                window.defer(cx, move |window, cx| {
                    let (button, modifiers) = (MouseButton::Left, Default::default());
                    let up = MouseUpEvent { button, position, modifiers, click_count: 1 };
                    window.dispatch_event(PlatformInput::MouseUp(up), cx);
                });
            });
        }

        // A check of the call's bars with a stand-in `listen`: no call and no microphone.
        if self.pose.as_deref() == Some("call")
            && self.swapped.elapsed() > Duration::from_secs(15)
            && let Some(tab) = self.tabs.first_mut()
            && let Some(claude) = &mut tab.claude
        {
            self.pose = None;
            tab.state = TabState::Working;
            claude.call = Some(Call::start(Some(0), self.run_dir.join("pose.level"), None));
            cx.notify();
        }

        // A check of Talk's keys with no microphone: hangs up where there is no call.
        if self.pose.as_deref() == Some("hangup")
            && self.swapped.elapsed() > Duration::from_secs(15)
            && let Some(tab) = self.tabs.first_mut()
        {
            self.pose = None;
            let id = tab.id;
            if let Some(claude) = &mut tab.claude {
                claude.call = Some(Call::start(None, self.run_dir.join("pose.level"), None));
            }
            self.talk(id, window, cx);
        }

        let (mut changed, mut reread) = (false, false);
        for tab in &mut self.tabs {
            let Some(claude) = &mut tab.claude else {
                continue;
            };
            if let Some(call) = &mut claude.call
                && let Some(meter) = &mut call.meter
                && let Ok(Some(status)) = meter.try_wait()
            {
                if status.success() {
                    eprintln!("terminal-beta: the call in tab {} ended", tab.id);
                    claude.call = None;
                } else {
                    call.meter = None;
                }
                changed = true;
            }
            // The call's clock moves once a second.
            if let Some(call) = &mut claude.call {
                let seconds = call.started.elapsed().as_secs();
                changed |= seconds != call.shown;
                call.shown = seconds;
            }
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
                let next = hooks::next_state(&event, &tab.state);
                let asking = hooks::still_asking(&event, next.as_ref().unwrap_or(&tab.state), claude.asking);
                changed |= asking != claude.asking;
                claude.asking = asking;
                let Some(state) = next else {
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
                        claude.call = None;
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
        if let Some(recorder) = &mut self.recorder {
            let ended = !matches!(recorder.child.try_wait(), Ok(None));
            let lines = log_lines(&recorder.log);
            let draft = std::fs::read_to_string(recorder.log.with_extension("draft")).unwrap_or_default();
            let draft_moved = draft != recorder.draft;
            if draft_moved || !lines.is_empty() && Some(&lines) != self.transcript.as_ref() {
                // Follows the newest line, unless the person has scrolled up to read.
                let scroll = &self.transcript_scroll;
                if -scroll.offset().y >= scroll.max_offset().y - px(8.) {
                    scroll.scroll_to_bottom();
                }
                if !lines.is_empty() {
                    self.transcript = Some(lines);
                }
                (recorder.draft, changed) = (draft, true);
            }
            // The header's clock moves once a second, not every tick.
            let seconds = recorder.started.elapsed().as_secs();
            if seconds != recorder.shown {
                (recorder.shown, changed) = (seconds, true);
            }
            if ended {
                let saved = self.transcript.as_deref().and_then(|lines| saved_transcript(lines, &self.home));
                // The saved file names the speakers, which the live lines could not know yet.
                if let (Some(path), Some(lines)) = (&saved, &mut self.transcript)
                    && let Ok(text) = std::fs::read_to_string(path)
                {
                    swap_saved(lines, &text);
                }
                // Stopped by his press: the session it began in gets the transcript. Ended on its
                // own (no mic, or it went away): nothing is typed; the panel says where it saved.
                if recorder.stopping
                    && let Some(tab) = recorder.tab
                    && let Some(path) = saved
                {
                    self.pending_transcripts.push((tab, path));
                }
                self.recorder = None;
                cx.set_menus(menus(self.sidebar_open, false));
                changed = true;
            }
        }
        let (home, pending) = (&self.home, &mut self.pending_transcripts);
        self.saving.retain_mut(|recorder| {
            if matches!(recorder.child.try_wait(), Ok(None)) {
                return true;
            }
            if let Some(tab) = recorder.tab
                && let Some(path) = saved_transcript(&log_lines(&recorder.log), home)
            {
                pending.push((tab, path));
            }
            false
        });
        let field = self.filter_focus.is_focused(window) || self.rename_focus.is_focused(window);
        for (id, path) in std::mem::take(&mut self.pending_transcripts) {
            match self.tabs.iter().find(|tab| tab.id == id) {
                // That session's tab is gone: the file is still in ~/Desktop/Recordings.
                None => {}
                // As if the file were dropped on that session: its path waits at the prompt, no Return.
                Some(tab) if self.active == Some(id) && !field => drop_paths(tab.terminal.clone(), &[path], window, cx),
                // Waits until he is back in that session, so a tab never jumps under his typing.
                Some(_) => self.pending_transcripts.push((id, path)),
            }
        }
        // Emails dragged in from Mail arrive as files written after the drop: the same rule, by
        // drop, so the paths of several emails are typed as one line with spaces.
        #[cfg(target_os = "macos")]
        {
            let mut dropped = promise::DROPPED.lock().unwrap_or_else(|e| e.into_inner());
            for (id, paths) in std::mem::take(&mut *dropped) {
                match self.tabs.iter().find(|tab| tab.id == id) {
                    None => {}
                    Some(tab) if self.active == Some(id) && !field => drop_paths(tab.terminal.clone(), &paths, window, cx),
                    Some(_) => dropped.push((id, paths)),
                }
            }
        }
        if self.picking {
            changed |= self.prune_picks();
        }
        if self.held && !self.picking {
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
                if this.picking {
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
            Some("all") => self.show_all = true,
            Some(pose @ ("select" | "select-ask" | "select-start")) => {
                self.picking = true;
                self.pick_ask = (pose == "select-ask").then(Instant::now);
                if pose != "select-start" {
                    self.picked = past.into_iter().map(|(id, _)| id).collect();
                }
            }
            pose => self.pose = pose.map(str::to_owned),
        }
    }

    /// Select: past rows take a check mark from here on, and a click picks instead of opening.
    fn start_picking(&mut self, cx: &mut Context<Self>) {
        (self.rename, self.trash_ask, self.notice) = (None, None, None);
        self.picking = true;
        self.swapped = Instant::now();
        cx.notify();
    }

    /// The rest of a double-click that began on the button this one took the place of: not a
    /// press on this one. Count and time together, since clicks in a row keep counting up and
    /// the count alone would leave a button dead to someone pressing it again and again.
    fn stray(&self, event: &ClickEvent) -> bool {
        event.click_count() > 1 && self.swapped.elapsed() < ASK_SETTLES
    }

    /// The button beside "Past sessions" while picking: takes every session listed, or drops
    /// them when all are picked.
    fn pick_every(&mut self, cx: &mut Context<Self>) {
        let ids: Vec<String> = self.past_sessions().iter().map(|session| session.id.clone()).collect();
        pick_all(&mut self.picked, &ids);
        (self.pick_from, self.pick_ask) = (None, None);
        // Select all is Select none now: the rest of a double-click must not undo it.
        self.swapped = Instant::now();
        cx.notify();
    }

    /// A click on a past row while picking, or the Shift- or Command-click that starts it.
    /// Shift takes every row from the one clicked last to this one.
    fn pick(&mut self, id: &str, shift: bool, cx: &mut Context<Self>) {
        (self.rename, self.trash_ask, self.notice, self.pick_ask) = (None, None, None, None);
        if !self.picking {
            // The whole list opens, so another row may now be under the pointer.
            self.swapped = Instant::now();
        }
        self.picking = true;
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

    /// Ends picking.
    fn drop_picks(&mut self) {
        self.picking = false;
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
            // Nothing left to ask about; picking itself goes on until Cancel.
            self.pick_ask = None;
        }
        if changed {
            // The row a Shift-click would start from may be one of those that left.
            self.pick_from = None;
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
            count => Some(format!("{count} sessions stayed. The first: {}", stayed.swap_remove(0))),
        };
        cx.notify();
    }

    /// Sits under the list while picking: how to pick, then how many, then the one question.
    fn pick_bar(&self, count: usize, t: Tokens, cx: &mut Context<Self>) -> impl IntoElement {
        let sessions = if count == 1 { "session" } else { "sessions" };
        let (line, quiet, acts) = if self.pick_ask.is_some() {
            (format!("Move {count} {sessions} to the Trash?"), "Keep", "Move")
        } else if count == 0 {
            ("Click the sessions to move.".to_owned(), "Cancel", "Move to Trash")
        } else {
            (format!("{count} selected"), "Cancel", "Move to Trash")
        };
        let waits = self.pick_ask.is_some_and(|asked| asked.elapsed() < ASK_SETTLES);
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
                        |this, event: &ClickEvent, _, cx| {
                            if this.stray(event) {
                                return;
                            }
                            // Keep goes back to the picked rows; Cancel lets them all go.
                            if this.pick_ask.take().is_none() {
                                this.drop_picks();
                            }
                            this.swapped = Instant::now();
                            cx.notify();
                        },
                    )))
                    // Dim while it would not answer: with nothing picked, and until the question
                    // has been up long enough to be read. It stays in place.
                    .child(div().when(count == 0 || waits, |dim| dim.opacity(0.4)).child(
                        small_button("pick-acts", acts, true, t)
                            .when(count == 0, |button| button.cursor_default())
                            .on_click(cx.listener(move |this, event: &ClickEvent, _, cx| {
                                match this.pick_ask {
                                    _ if count == 0 || this.stray(event) => {}
                                    None => {
                                        this.pick_ask = Some(Instant::now());
                                        this.swapped = Instant::now();
                                        // Draw Move at full strength once it answers.
                                        cx.spawn(async move |this, cx| {
                                            cx.background_executor().timer(ASK_SETTLES).await;
                                            let _ = this.update(cx, |_, cx| cx.notify());
                                        })
                                        .detach();
                                    }
                                    // The question lands where the button was. On time alone: a
                                    // click count starts over when the pointer drifts.
                                    Some(asked) if asked.elapsed() >= ASK_SETTLES => this.move_picked(cx),
                                    Some(_) => {}
                                }
                                cx.notify();
                            })),
                    )),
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
            // Picking never opens a session.
            "enter" if self.picking => {}
            "enter" => {
                let first = self.past_sessions().first().map(|session| session.id.clone());
                if let Some(session_id) = first {
                    self.resume(&session_id, window, cx);
                }
            }
            _ if type_into(&mut self.filter, keystroke) => {}
            _ => return,
        }
        // The list just changed: a row picked before that is no longer listed is not picked.
        self.prune_picks();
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

    fn recording(&self) -> bool {
        self.recorder.as_ref().is_some_and(|recorder| !recorder.stopping)
    }

    /// The mic button: starts a recording, or stops the one running (it saves on Control-C).
    fn toggle_record(&mut self, cx: &mut Context<Self>) {
        match &mut self.recorder {
            Some(recorder) if !recorder.stopping => {
                let pid = recorder.child.id().to_string();
                let _ = std::process::Command::new("/bin/kill").args(["-INT", &pid]).status();
                recorder.stopping = true;
            }
            // Saving can take a minute after a long meeting (naming the speakers), and the next call
            // may already be starting: that one saves on its own while a new one begins.
            Some(_) | None => {
                self.saving.extend(self.recorder.take());
                // One log each, so the one still saving keeps its own.
                let stamp = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).unwrap_or_default().as_millis();
                let log = self.run_dir.join(format!("record-{stamp}.log"));
                let listen = listen_path();
                let started = std::fs::File::create(&log).and_then(|out| {
                    std::process::Command::new(listen)
                        .env("LISTEN_LEVEL", log.with_extension("level"))
                        .env("LISTEN_DRAFT", log.with_extension("draft"))
                        .envs(read_input(&self.home).iter().flat_map(|(uid, channel, _)| {
                            [("LISTEN_DEVICE", uid.clone()), ("LISTEN_CHANNEL", channel.to_string())]
                        }))
                        // The cog menu's switch: while this file is there at Stop, the finished audio also
                        // goes to AssemblyAI. Always set, so a value Cargo was started with never decides.
                        .env("LISTEN_ASSEMBLY", assembly_file(&self.home))
                        .stdin(std::process::Stdio::null())
                        .stdout(out.try_clone()?)
                        .stderr(out)
                        .spawn()
                });
                match started {
                    Ok(child) => {
                        self.recorder = Some(Recorder {
                            child,
                            log,
                            stopping: false,
                            tab: self.active,
                            started: std::time::Instant::now(),
                            shown: 0,
                            draft: String::new(),
                        });
                        self.transcript = Some(vec!["Starting the microphone".into()]);
                    }
                    Err(error) => {
                        self.transcript = Some(vec![format!("Recording could not start: {error}")]);
                    }
                }
            }
        }
        cx.set_menus(menus(self.sidebar_open, self.recording()));
        cx.notify();
    }

    /// Takes the recorder's latest level (it rewrites `<log>.level` ten times a second), and the
    /// levels of each call.
    fn read_level(&mut self, cx: &mut Context<Self>) {
        for tab in &mut self.tabs {
            // Read behind other tabs too: the clock starts when the call connects.
            if let Some(call) = tab.claude.as_mut().and_then(|claude| claude.call.as_mut())
                && call.read_level()
                && self.active == Some(tab.id)
            {
                cx.notify();
            }
        }
        let Some(recorder) = self.recorder.as_ref().filter(|r| !r.stopping) else { return };
        let level = std::fs::read_to_string(recorder.log.with_extension("level"))
            .ok()
            .and_then(|text| text.trim().parse::<f32>().ok())
            .unwrap_or(0.);
        if push_level(&mut self.levels, level) {
            cx.notify();
        }
    }

    fn toggle_sidebar(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.sidebar_open = !self.sidebar_open;
        if !self.sidebar_open {
            // The fields go away with the sidebar: the keyboard goes back to the tab.
            self.focus_front(window, cx);
        }
        cx.set_menus(menus(self.sidebar_open, self.recording()));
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

    /// The mic: tinted at rest, red while recording; the same press starts and stops.
    /// A mic: tinted at rest, red while recording; any mic's press stops a recording. At rest the
    /// one beside the session records into it, the sidebar's opens a new session recording.
    /// Opens a new session and records into it, or stops the recording running. Its shortcut is
    /// not shown: Shift-Command-R records in the session in front.
    fn record_row(&self, t: Tokens, cx: &mut Context<Self>) -> Stateful<Div> {
        let on = self.recording();
        // Red is a mark here, never text: as small text it would not clear 4.5:1.
        let mic = svg().path("mic.svg").size(px(16.)).text_color(if on { t.record_fill } else { t.text_secondary });
        nav_row("record-new", mic, if on { "Stop recording" } else { "Record in a new session" }, None, t).on_click(
            cx.listener(|this, event: &ClickEvent, window, cx| {
                // The second click of a double-click would stop what the first began.
                if event.click_count() > 1 {
                    return;
                }
                if !this.recording() {
                    this.open(Launch::Claude { resume: None, args: Vec::new() }, window, cx);
                }
                this.toggle_record(cx);
            }),
        )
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
        let picking = self.picking;
        let all = picked > 0 && picked == past.len();
        // At rest only the newest few. Search looks through all of them, and picking lists all, so
        // Select all never takes a row that is not in view.
        let resting = self.filter.is_empty() && !picking;
        let whole = !resting || self.show_all;
        let hidden = past.len().saturating_sub(PAST_RECENT);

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
            // Three quiet rows with their shortcuts, the way Codex and Conductor start everything.
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(1.))
                    .px(px(8.))
                    .pb(px(8.))
                    .child(
                        nav_row("new-session", svg().path("claude.svg").size(px(16.)).text_color(t.claude_mark), "New session", Some("⌘N"), t)
                            .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                                this.open(Launch::Claude { resume: None, args: Vec::new() }, window, cx);
                            })),
                    )
                    .child(
                        nav_row("new-shell", svg().path("terminal.svg").size(px(16.)).text_color(t.text_secondary), "New shell", Some("⌘T"), t)
                            .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                                this.open(Launch::Shell, window, cx);
                            })),
                    )
                    .child(self.record_row(t, cx)),
            )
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
            .child(
                // The way into picking several sits beside the list's name; once picking, the
                // same button takes or drops every session listed.
                div()
                    .flex_none()
                    .flex()
                    .items_center()
                    .pl(px(20.))
                    .pr(px(8.))
                    .child(
                        div()
                            .flex_1()
                            .text_size(px(11.))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(t.text_secondary)
                            .child("Past sessions"),
                    )
                    .child(div().when(past.is_empty(), |dim| dim.opacity(0.4)).child(
                        small_button(
                            "pick-start",
                            match (picking, all) {
                                (false, _) => "Select",
                                (true, false) => "Select all",
                                (true, true) => "Select none",
                            },
                            false,
                            t,
                        )
                        .on_click(cx.listener(move |this, event: &ClickEvent, _, cx| {
                            if this.stray(event) {
                                // A double-click on Select only starts picking.
                            } else if this.picking {
                                this.pick_every(cx);
                            } else if !this.past_sessions().is_empty() {
                                this.start_picking(cx);
                            }
                        })),
                    )),
            )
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
                    .children({
                        let today = local_date(now);
                        let labels = folder_labels(&past, &self.home);
                        let mut heading = "";
                        let mut rows = Vec::new();
                        for (index, session) in past.into_iter().enumerate() {
                            // A row being named or asked about stays in view past the newest few.
                            let held = self.trash_ask.as_ref() == Some(&session.id)
                                || self.rename.as_ref().is_some_and(|r| r.target == Target::Session(session.id.clone()));
                            if !whole && index >= PAST_RECENT && !held {
                                continue;
                            }
                            let day = day_name(local_date(session.modified), today);
                            if whole && self.filter.is_empty() && day != heading {
                                heading = day;
                                rows.push(day_header(day, t).into_any_element());
                            }
                            rows.push(self.past_row(index, session, labels[session.last_cwd.as_path()].clone(), now, picking, t, cx));
                        }
                        if resting && hidden > 0 {
                            let label = if self.show_all { "Show fewer".to_owned() } else { format!("Show {hidden} more") };
                            rows.push(
                                row("past-more", t)
                                    .text_size(px(13.))
                                    .text_color(t.text_secondary)
                                    .hover(move |style| style.bg(t.fill_hover))
                                    .active(move |style| style.bg(t.fill_pressed))
                                    .on_click(cx.listener(|this, event: &ClickEvent, _, cx| {
                                        // The second click of a double-click would undo the first.
                                        if event.click_count() < 2 {
                                            this.show_all = !this.show_all;
                                            cx.notify();
                                        }
                                    }))
                                    .child(label)
                                    .into_any_element(),
                            );
                        }
                        rows
                    }),
            )
            .when(picking, |sidebar| sidebar.child(self.pick_bar(picked, t, cx)))
    }

    fn past_row(
        &self,
        index: usize,
        session: &SessionMeta,
        project: String,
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
        // A session that stayed in the home folder belongs to no project, so only its age shows.
        let age = when(session.modified, now);
        let (project, age) = if session.last_cwd == self.home {
            (String::new(), age)
        } else {
            (project, format!(" · {age}"))
        };
        if picking {
            // Picking several: a click picks or drops the row, and the marks stay away. The
            // name makes room for the check mark in front of it.
            let picked = self.picked.contains(&session.id);
            return row(("past", index), t)
                .pl(px(PAST_INDENT))
                .relative()
                .child(
                    div().absolute().left(px(11.)).top_0().bottom_0().flex().items_center().child(pick_disc(
                        usize::from(picked),
                        1,
                        t,
                    )),
                )
                .when(picked, |row| row.bg(t.fill_selected))
                .when(!picked, |row| row.hover(move |style| style.bg(t.fill_hover)))
                .active(move |style| style.bg(t.fill_pressed))
                .on_click(cx.listener(move |this, event: &ClickEvent, _, cx| {
                    if !this.stray(event) {
                        this.pick(&resume_id, event.modifiers().shift, cx);
                    }
                }))
                .child(row_line(session.title.clone(), FontWeight::NORMAL, project, age, t))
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
                if event.modifiers().shift || event.modifiers().platform {
                    // A Shift- or Command-click starts picking several, the way Finder does.
                    this.pick(&resume_id, event.modifiers().shift, cx);
                } else if event.click_count() < 2 {
                    // The list moves under the pointer: a second click would open another one.
                    this.resume(&resume_id, window, cx);
                }
            }))
            .child(row_line(session.title.clone(), FontWeight::NORMAL, project, age, t))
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
        // The folder's own name, which is what tells two tabs apart (the whole path is in the
        // header of the tab in front).
        let folder = folder_name(&tab.cwd, &self.home);
        let (state, ask) = match &tab.state {
            TabState::Shell => (folder, None),
            TabState::Ready => (format!("Ready · {folder}"), None),
            TabState::Working => (format!("Working · {folder}"), None),
            TabState::NeedsYou(ask) => (format!("Waiting · {folder}"), Some(ask.clone())),
            TabState::Done => (format!("Done · {folder}"), None),
        };
        // The quiet states stay quiet. Motion and color step in when Claude acts or waits.
        let dot = |size: f32| div().size(px(size)).rounded_full();
        let mark: AnyElement = match &tab.state {
            TabState::NeedsYou(_) => dot(8.).bg(t.accent_mark).into_any_element(),
            // With Reduce Motion on nothing pulses: a ring, so it is not taken for the Done dot.
            TabState::Working if cx.reduce_motion() => {
                dot(8.).border_2().border_color(t.text_primary).into_any_element()
            }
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
            .child(
                div().flex_1().min_w_0().flex().flex_col().child(row_line(tab.title.clone(), weight, state, String::new(), t)).when_some(
                    ask,
                    |text, ask| {
                        text.child(
                            div()
                                .truncate()
                                .text_size(px(11.))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(t.accent_text)
                                .child(ask),
                        )
                    },
                ),
            )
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
                    )
                    // While it records, Stop and the clock are at the foot of the transcript.
                    .when((front.is_some() || self.recorder.is_some()) && !self.recording(), |strip| {
                        strip.child(self.record_pill(t, cx))
                    })
                    // Right of Record, so it does not slide under the pointer when Record leaves.
                    .when_some(front.filter(|tab| tab.claude.is_some() && tab.state != TabState::Shell), |strip, tab| {
                        strip.child(self.talk_pill(tab, t, cx))
                    })
                    .when(front.is_some() || self.recorder.is_some(), |strip| strip.child(self.input_cog(t, cx))),
            )
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(TERMINAL_MIN))
                            .min_h_0()
                            .flex()
                            .flex_col()
                            .child(self.terminal_area(front, t, cx))
                            .children(front.and_then(|tab| self.call_bar(tab, t, cx))),
                    )
                    .when_some(self.transcript_panel(t, cx), |row, panel| row.child(panel))
            )
    }

    /// Record, in the session's header: records into the session in front. While the last recording
    /// saves (the panel says so), a press starts the next.
    /// Right of Record: which input recordings use. A press opens the input menu under it, with a
    /// meter to test it. It sits beside the control it changes, since it is chosen so often.
    fn input_cog(&self, t: Tokens, cx: &mut Context<Self>) -> impl IntoElement {
        mark("input-menu", "settings.svg", t.text_secondary, t)
            .mr(px(10.))
            .when(self.input_menu.is_some(), |cog| cog.bg(t.fill_selected))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _: &MouseDownEvent, window, cx| {
                    cx.stop_propagation();
                    this.toggle_input_menu(window, cx);
                }),
            )
    }

    fn close_input_menu(&mut self, cx: &mut Context<Self>) {
        if let Some(menu) = self.input_menu.take() {
            let _ = menu.update(cx, |_, window, _| window.remove_window());
            self.menu_closed = Some(Instant::now());
            cx.notify();
        }
    }

    fn toggle_input_menu(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.input_menu.is_some() {
            return self.close_input_menu(cx);
        }
        if self.menu_closed.is_some_and(|closed| closed.elapsed() < Duration::from_millis(400)) {
            return; // this press is what closed it
        }
        // Its own small window, since nothing can be drawn over the terminal: right-aligned with the
        // cog at the end of the top strip, just under it.
        let size = size(px(340.), px(500.));
        let frame = window.bounds();
        let origin = point(frame.origin.x + frame.size.width - px(10.) - size.width, frame.origin.y + px(TOP_STRIP));
        let (home, run_dir, forced_dark) = (self.home.clone(), self.run_dir.clone(), self.forced_dark);
        let display_id = window.display(cx).map(|display| display.id());
        let opened = cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(Bounds { origin, size })),
                // The bounds are on the main window's own screen.
                display_id,
                titlebar: None,
                focus: true,
                kind: WindowKind::PopUp,
                is_movable: false,
                is_resizable: false,
                is_minimizable: false,
                ..Default::default()
            },
            move |window, cx| cx.new(|cx| InputMenu::new(home, run_dir, forced_dark, window, cx)),
        );
        cx.spawn(async move |this, cx| {
            let opened = opened.await;
            let _ = this.update(cx, |this, cx| {
                match opened {
                    // Escape or a switch to another app can close it before this lands.
                    Ok(menu) if menu.update(cx, |_, _, _| ()).is_ok() => this.input_menu = Some(menu),
                    Ok(_) => this.menu_closed = Some(Instant::now()),
                    Err(error) => this.notice = Some(format!("The input menu did not open: {error}")),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn record_pill(&self, t: Tokens, cx: &mut Context<Self>) -> impl IntoElement {
        pill("record-pill", "mic.svg", "Record", t).on_click(cx.listener(|this, event: &ClickEvent, _, cx| {
            // The second click of a double-click would stop what the first began.
            if event.click_count() == 1 {
                this.toggle_record(cx);
            }
        }))
    }

    /// Talk: Claude Code's own voice call in the session in front, where Claude answers out loud.
    // shortcut: a call that ends by itself is known only from `listen --call`. Without it the button can
    // still say Hang up then; that press gets "Not on a call" and the button is Talk again.
    fn talk_pill(&self, tab: &Tab, t: Tokens, cx: &mut Context<Self>) -> impl IntoElement {
        let id = tab.id;
        // Hang up is in the bar under the terminal. This keeps its place, so that a press here out of
        // habit does not land on Record.
        let called = tab.claude.as_ref().is_some_and(|claude| claude.on_call().is_some());
        let off = called || !can_talk(tab);
        let label = if called { "On a call" } else { "Talk" };
        pill("talk-pill", "talk.svg", label, t).when(off, |pill| pill.opacity(0.4).cursor_default()).on_click(
            cx.listener(move |this, event: &ClickEvent, window, cx| {
                // The second click of a double-click would hang up on the call the first began.
                if event.click_count() == 1 && !off {
                    this.talk(id, window, cx);
                }
            }),
        )
    }

    /// While a call is on, a bar under the terminal: Claude's spark, what is going on, the sound of
    /// both sides, and Hang up. The glow and the spark follow the sound.
    fn call_bar(&self, tab: &Tab, t: Tokens, cx: &mut Context<Self>) -> Option<Div> {
        let call = tab.claude.as_ref()?.on_call()?;
        let (id, off) = (tab.id, !can_talk(tab));
        let (you, claude) = (lately(&call.you), lately(&call.claude));
        let glow = |alpha: f32| Rgba { a: alpha, ..t.call_glow };
        let wave = call.you.iter().zip(&call.claude).map(|(you, claude)| {
            // Whoever is louder: Claude's in Claude's color.
            let color = if claude > you { t.claude_mark } else { t.text_secondary };
            div().w(px(3.)).h(px(3. + 29. * you.max(*claude))).rounded(px(2.)).bg(color)
        });
        let spark = svg().path("claude.svg").size(px(22. + 10. * claude)).text_color(t.claude_mark);
        // While Claude works the spark turns once in six seconds and breathes four times: a call is
        // quiet then, and the words alone look stuck.
        let spark = if tab.state == TabState::Working {
            let turn = Animation::new(Duration::from_secs(6)).repeat().with_max_fps(30.);
            spark
                .with_animation("call-spark", turn, |spark, at| {
                    let breath = 1. + 0.14 * (at * 4. * std::f32::consts::TAU).sin();
                    spark.with_transformation(Transformation::rotate(percentage(at)).with_scaling(size(breath, breath)))
                })
                .into_any_element()
        } else {
            spark.into_any_element()
        };
        Some(
            div()
                .h(px(72.))
                .flex_none()
                .pl(px(16.))
                .pr(px(12.))
                .flex()
                .items_center()
                .gap(px(12.))
                .bg(linear_gradient(
                    0.,
                    linear_color_stop(glow(0.12 + 0.18 * you.max(claude)), 0.),
                    linear_color_stop(glow(0.), 1.),
                ))
                .child(
                    div().size(px(32.)).flex_none().flex().items_center().justify_center().child(spark),
                )
                .child(
                    // Wide enough for the longest words, so the wave holds still. In the narrowest
                    // window the words are cut before Hang up is.
                    div()
                        .w(px(116.))
                        .min_w_0()
                        .overflow_hidden()
                        .child(div().text_size(px(13.)).font_weight(FontWeight::MEDIUM).truncate().child(call.says(&tab.state)))
                        .child(
                            div()
                                .text_size(px(11.))
                                .text_color(t.text_secondary)
                                .child(if call.live { elapsed(call.shown) } else { String::new() }),
                        ),
                )
                .child(
                    // A narrow window cuts the oldest bars.
                    div()
                        .flex_1()
                        .min_w_0()
                        .h_full()
                        .overflow_hidden()
                        .flex()
                        .items_center()
                        .justify_end()
                        .gap(px(3.))
                        .when(call.meter.is_some(), |space| space.children(wave)),
                )
                .child(
                    filled("hang-up", "Hang up", t)
                        .when(off, |button| button.opacity(0.4).cursor_default())
                        .on_click(cx.listener(move |this, event: &ClickEvent, window, cx| {
                            if event.click_count() == 1 {
                                this.talk(id, window, cx);
                            }
                        })),
                ),
        )
    }

    fn talk(&mut self, id: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(tab) = self.tabs.iter().find(|tab| tab.id == id && can_talk(tab)) else {
            return;
        };
        let Some(claude) = &tab.claude else {
            return;
        };
        // Kept from here on: the call can end by itself before Return is sent.
        let hanging_up = claude.on_call().is_some();
        let command = if hanging_up { "/voice hangup" } else { "/voice call" };
        let terminal = tab.terminal.clone();
        // Control-S puts away words already at the prompt; Claude Code brings them back after.
        if !claude.stashed {
            press_key(terminal.clone(), Keystroke::parse("ctrl-s").unwrap(), window, cx);
        }
        press_key(terminal, Keystroke { key_char: Some(command.into()), ..Default::default() }, window, cx);
        // Return in the same breath as a paste can be read as part of it.
        cx.spawn_in(window, async move |this, cx| {
            cx.background_executor().timer(Duration::from_millis(200)).await;
            let _ = this.update_in(cx, |this, window, cx| {
                // A question can have come up since, and another tab can be in front.
                this.tick(window, cx);
                let front = this.active == Some(id);
                let may = |tab: &Tab| {
                    let asking = tab.claude.as_ref().is_none_or(|claude| claude.asking);
                    can_talk(tab) || hanging_up && !asking && tab.state != TabState::Shell
                };
                let Some(tab) = this.tabs.iter_mut().find(|tab| tab.id == id && front && may(tab)) else {
                    return;
                };
                let terminal = tab.terminal.clone();
                if let Some(claude) = &mut tab.claude {
                    claude.stashed = false;
                    claude.call = (!hanging_up).then(|| {
                        let process = sessions::process_of(&projects_dir(&this.home), &claude.settings);
                        Call::start(process, this.run_dir.join(format!("call-{id}.level")), read_input(&this.home))
                    });
                }
                press_key(terminal, Keystroke::parse("enter").unwrap(), window, cx);
                cx.notify();
            });
        })
        .detach();
    }

    fn terminal_area(&self, front: Option<&Tab>, t: Tokens, cx: &mut Context<Self>) -> AnyElement {
        match front {
                Some(tab) => div()
                    .flex_1()
                    .min_w(px(TERMINAL_MIN))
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
                        if event.keystroke.modifiers.control
                            && event.keystroke.key == "s"
                            && let Some(claude) = &mut tab.claude
                        {
                            claude.stashed = !claude.stashed;
                        }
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
                    // A file drag sends no pointer event, and after a key press nothing counts
                    // as under the pointer until one comes: "cd ", then a folder dragged in,
                    // would land nowhere. The drag's own move is sent on as that event.
                    .on_drag_move(|drag: &DragMoveEvent<ExternalPaths>, window, cx| {
                        if window.last_input_was_keyboard() {
                            let moved = PlatformInput::MouseMove(drag.event.clone());
                            window.defer(cx, move |window, cx| {
                                window.dispatch_event(moved, cx);
                            });
                        }
                    })
                    .on_drop({
                        let terminal = tab.terminal.clone();
                        move |dropped: &ExternalPaths, window, cx| {
                            drop_paths(terminal.clone(), dropped.paths(), window, cx);
                        }
                    })
                    .child(tab.terminal.clone())
                    .into_any_element(),
                None => div()
                    .flex_1()
                    .min_w(px(TERMINAL_MIN))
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
                    )
                    .into_any_element(),
        }
    }

    /// The recording's text, right of the terminal, whatever tab is in front.
    fn transcript_panel(&self, t: Tokens, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        let lines = self.transcript.as_ref()?;
        let (recording, saving) = (self.recording(), self.recorder.is_some());
        // The words not yet final, Voice Memos style; gone once it stops (the last ones turn final).
        let draft = self.recorder.as_ref().filter(|r| !r.stopping && !r.draft.is_empty()).map(|r| &r.draft);
        // shortcut: every line is laid out each frame (about 600 for an hour); move to a
        // virtual list if long recordings make typing lag.
        let mut last_speaker = None;
        let rows = lines.iter().map(|line| match line.split_once("] ") {
            Some((time, text)) if is_phrase(line) => div()
                .flex()
                .gap(px(8.))
                .child(div().flex_none().text_size(px(11.)).pt(px(2.)).text_color(t.text_secondary).child(format!("{time}]")))
                .child(match speaker(text) {
                    // Named once per turn, the way meeting notes read.
                    Some((who, said)) => div()
                        .min_w_0()
                        .text_size(px(13.))
                        .when(last_speaker.replace(who) != Some(who), |row| {
                            row.child(div().text_size(px(11.)).font_weight(FontWeight::SEMIBOLD).child(who.to_owned()))
                        })
                        .child(said.to_owned()),
                    None => div().min_w_0().text_size(px(13.)).child(text.to_owned()),
                }),
            _ => div().text_size(px(12.)).text_color(t.text_secondary).child(line.clone()),
        });
        Some(
            div()
                .w(px(320.))
                .min_w(px(160.))
                .flex_shrink(1.)
                .mr(px(12.))
                .mb(px(12.))
                .rounded(px(8.))
                .bg(t.bg_sidebar)
                .flex()
                .flex_col()
                .child(
                    div()
                        .h(px(40.))
                        .flex_none()
                        .flex()
                        .items_center()
                        .gap(px(8.))
                        .pl(px(14.))
                        .pr(px(6.))
                        .child(div().flex_1().text_size(px(13.)).font_weight(FontWeight::SEMIBOLD).child("Transcript"))
                        .when(!recording, |header| {
                            header.child(
                                div()
                                    .text_size(px(11.))
                                    .text_color(t.text_secondary)
                                    .child(if saving { "Saving" } else { "Stopped" }),
                            )
                        })
                        // Closed only once it has saved: a running recording stays in sight.
                        .when(!saving, |header| {
                            header.child(mark("close-transcript", "close.svg", t.text_secondary, t).on_click(
                                cx.listener(|this, _: &ClickEvent, _, cx| {
                                    this.transcript = None;
                                    cx.notify();
                                }),
                            ))
                        }),
                )
                .child(
                    div()
                        .id("transcript")
                        .flex_1()
                        .min_h_0()
                        .overflow_y_scroll()
                        .track_scroll(&self.transcript_scroll)
                        .px(px(14.))
                        .pb(px(14.))
                        .flex()
                        .flex_col()
                        .gap(px(8.))
                        .children(rows)
                        .when_some(draft, |list, draft| {
                            list.child(div().text_size(px(13.)).text_color(t.text_secondary).child(draft.to_owned()))
                        }),
                )
                .when(recording, |panel| panel.child(self.recording_foot(t, cx))),
        )
    }

    /// The foot of the transcript while it records: a red dot, the time so far, what the mic hears
    /// and Stop (Evernote and Notion keep these with the recording itself).
    fn recording_foot(&self, t: Tokens, cx: &mut Context<Self>) -> impl IntoElement {
        let clock = self.recorder.as_ref().map(|r| elapsed(r.started.elapsed().as_secs()));
        div()
            .flex_none()
            .flex()
            .items_center()
            .gap(px(8.))
            .pl(px(14.))
            .pr(px(8.))
            .py(px(8.))
            .bg(t.fill_hover)
            // Red is a mark here, never text: as small text it would not clear 4.5:1.
            .child(div().size(px(8.)).rounded(px(4.)).bg(t.record_fill))
            .child(div().text_size(px(12.)).children(clock))
            .child(bars(&self.levels, t))
            .child(div().flex_1())
            .child(
                filled("stop-recording", "Stop", t)
                    .on_click(cx.listener(|this, event: &ClickEvent, _, cx| {
                        if event.click_count() == 1 {
                            this.toggle_record(cx);
                        }
                    })),
            )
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
            // Any press in the main window closes the input menu, as a menu does (the cog's own
            // press then sees it just closed and leaves it shut).
            .capture_any_mouse_down(cx.listener(|this, _: &MouseDownEvent, _, cx| this.close_input_menu(cx)))
            .on_action(cx.listener(|this, _: &NewSession, window, cx| {
                this.open(Launch::Claude { resume: None, args: Vec::new() }, window, cx);
            }))
            .on_action(cx.listener(|this, _: &NewShell, window, cx| {
                this.open(Launch::Shell, window, cx);
            }))
            .on_action(cx.listener(|this, _: &Record, _, cx| this.toggle_record(cx)))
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

/// A row at the top of the sidebar: an icon, what it does, and its shortcut at the end.
fn nav_row(id: &'static str, icon: Svg, label: impl Into<SharedString>, key: Option<&'static str>, t: Tokens) -> Stateful<Div> {
    div()
        .id(id)
        .h(px(32.))
        .px(px(10.))
        .flex()
        .items_center()
        .gap(px(10.))
        .rounded(px(8.))
        .text_size(px(13.))
        .font_weight(FontWeight::MEDIUM)
        .cursor_pointer()
        .hover(move |style| style.bg(t.fill_hover))
        .active(move |style| style.bg(t.fill_pressed))
        .child(icon.flex_none())
        .child(div().flex_1().truncate().child(label.into()))
        .when_some(key, |row, key| {
            row.child(div().flex_none().text_size(px(11.)).font_weight(FontWeight::NORMAL).text_color(t.text_secondary).child(key))
        })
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

/// A tinted button in the session's header.
fn pill(id: &'static str, icon: &'static str, label: &'static str, t: Tokens) -> Stateful<Div> {
    div()
        .id(id)
        .flex_none()
        .mr(px(4.))
        .h(px(28.))
        .px(px(10.))
        .flex()
        .items_center()
        .gap(px(6.))
        .rounded(px(8.))
        .bg(t.fill_hover)
        .text_size(px(12.))
        .font_weight(FontWeight::MEDIUM)
        .cursor_pointer()
        .hover(move |style| style.bg(t.fill_selected))
        .active(move |style| style.bg(t.fill_pressed))
        .child(svg().path(icon).size(px(14.)).text_color(t.text_secondary))
        .child(label)
}

/// The Mac's Reduce Motion setting, which the toolkit does not look up itself.
// shortcut: read once when Cargo opens; watch the setting if anyone turns it over while Cargo runs.
#[cfg(target_os = "macos")]
fn reduce_motion() -> bool {
    use objc2::{class, msg_send, runtime::{AnyObject, Bool}};
    // SAFETY: both are plain NSWorkspace getters, called on the main thread.
    unsafe {
        let workspace: *mut AnyObject = msg_send![class!(NSWorkspace), sharedWorkspace];
        let reduce: Bool = msg_send![workspace, accessibilityDisplayShouldReduceMotion];
        reduce.as_bool()
    }
}

/// Adds a level to its bars, in twentieths. False when every bar would stay put, so silence draws nothing.
fn push_level(levels: &mut VecDeque<f32>, level: f32) -> bool {
    let level = (level.clamp(0., 1.) * 20.).round() / 20.;
    if levels.iter().all(|bar| *bar == level) {
        return false;
    }
    levels.pop_front();
    levels.push_back(level);
    true
}

fn bars(levels: &VecDeque<f32>, t: Tokens) -> Div {
    div().h(px(14.)).flex().items_center().gap(px(2.)).children(
        levels.iter().map(|level| div().w(px(3.)).h(px(3. + 11. * level)).rounded(px(2.)).bg(t.text_secondary)),
    )
}

/// The mean of the last half second: steady enough for the glow, the spark and the words.
fn lately(levels: &VecDeque<f32>) -> f32 {
    levels.iter().rev().take(5).sum::<f32>() / 5.
}

/// The one strong button of a bar: Stop, Hang up.
fn filled(id: &'static str, label: &'static str, t: Tokens) -> Stateful<Div> {
    div()
        .id(id)
        .flex_none()
        .h(px(28.))
        .px(px(12.))
        .flex()
        .items_center()
        .rounded(px(8.))
        .bg(t.text_primary)
        .text_color(t.bg_page)
        .text_size(px(12.))
        .font_weight(FontWeight::MEDIUM)
        .cursor_pointer()
        .hover(|style| style.opacity(0.9))
        .active(|style| style.opacity(0.75))
        .child(label)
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
            "mic.svg" => include_bytes!("icons/mic.svg"),
            "claude.svg" => include_bytes!("icons/claude.svg"),
            "terminal.svg" => include_bytes!("icons/terminal.svg"),
            "talk.svg" => include_bytes!("icons/talk.svg"),
            "settings.svg" => include_bytes!("icons/settings.svg"),
            _ => return Ok(None),
        };
        Ok(Some(Cow::Borrowed(icon)))
    }

    fn list(&self, _path: &str) -> gpui::Result<Vec<SharedString>> {
        Ok(Vec::new())
    }
}

fn menus(sidebar_open: bool, recording: bool) -> Vec<Menu> {
    let sidebar = if sidebar_open { "Hide Sidebar" } else { "Show Sidebar" };
    let record = if recording { "Stop Recording" } else { "Record Audio" };
    vec![
        Menu::new("Cargo").items([MenuItem::action("Quit Cargo", Quit)]),
        Menu::new("File").items([
            MenuItem::action("New Session", NewSession),
            MenuItem::action("New Shell", NewShell),
            MenuItem::action(record, Record),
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

/// Files or folders let go over a terminal are typed in as their paths, as in Ghostty.
fn drop_paths(terminal: Entity<Terminal>, paths: &[PathBuf], window: &mut Window, cx: &mut App) {
    let text = drop_text(paths);
    if text.is_empty() {
        return;
    }
    // The terminal takes text only through a key press; one with no key name reaches the
    // program as a paste, so nothing runs until the person presses Return.
    press_key(terminal, Keystroke { key_char: Some(text), ..Default::default() }, window, cx);
}

/// A call starts at Claude's own prompt only; hanging up also works while Claude is busy.
fn can_talk(tab: &Tab) -> bool {
    tab.claude.as_ref().is_some_and(|claude| {
        !claude.asking && (claude.on_call().is_some() || matches!(tab.state, TabState::Ready | TabState::Done))
    })
}

/// Puts the keyboard in this terminal and presses a key there.
fn press_key(terminal: Entity<Terminal>, key: Keystroke, window: &mut Window, cx: &mut App) {
    // The window's key listeners belong to views that may be mid-update here: send after.
    window.defer(cx, move |window, cx| {
        terminal.update(cx, |terminal, cx| terminal.focus(window, cx));
        window.dispatch_keystroke(key, cx);
    });
}

/// The paths as one line a shell reads back as the same paths: Ghostty's set of escaped
/// characters, a space between paths.
// shortcut: a path with a line break or another control character is left out, since typed
// raw it would press Return; write it as $'...' if such a name ever needs dropping.
fn drop_text(paths: &[PathBuf]) -> String {
    let escape = |path: &PathBuf| {
        let path = path.to_string_lossy();
        let mut text = String::new();
        for c in path.chars() {
            if c.is_control() {
                return None;
            }
            if "\\ ()[]{}<>\"'`!#$&;|*?".contains(c) {
                text.push('\\');
            }
            text.push(c);
        }
        Some(text)
    };
    paths.iter().filter_map(escape).collect::<Vec<_>>().join(" ")
}

/// How long the question "Move n sessions to the Trash?" must be up before Move answers it,
/// and how long after a button changes under the pointer the rest of a double-click is let go.
const ASK_SETTLES: Duration = Duration::from_millis(800);

/// Picks every id given; when all of them already are, drops them instead.
fn pick_all(picked: &mut Vec<String>, ids: &[String]) {
    if ids.iter().all(|id| picked.contains(id)) {
        picked.retain(|id| !ids.contains(id));
    } else {
        for id in ids {
            if !picked.contains(id) {
                picked.push(id.clone());
            }
        }
    }
}

/// The check mark in front of a row or a folder while picking: a quiet disc, solid with a
/// check when `picked` is all of `of`, solid with a dash when it is only some.
fn pick_disc(picked: usize, of: usize, t: Tokens) -> Div {
    let disc = div().size(px(14.)).flex_none().rounded_full().flex().items_center().justify_center();
    match picked {
        0 => disc.bg(t.fill_pressed),
        some if some < of => disc.bg(t.text_primary).child(div().w(px(6.)).h(px(1.5)).rounded_full().bg(t.bg_sidebar)),
        _ => disc.bg(t.text_primary).child(svg().path("check.svg").size(px(12.)).text_color(t.bg_sidebar)),
    }
}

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

/// A pressable sidebar row: 32 px for one line, taller when it has more to say; the whole row is
/// the target.
/// The menu under the cog beside Record: the input recordings use, a meter to test it, and every
/// device and input, virtual audio paths included. A small window of its own, since nothing can be
/// drawn over the terminal; it closes when it stops being the active window, or on Escape.
struct InputMenu {
    home: PathBuf,
    /// The pick (device id, input number, its words), kept in `input_file`; None = the Mac's default.
    input: Option<(String, u32, String)>,
    /// Every input there is, read when the window opens; None until the read is back.
    inputs: Option<Vec<Input>>,
    /// The device open to its inputs.
    open_device: Option<String>,
    /// The switch under the inputs: the finished audio also goes to AssemblyAI. On while `assembly_file` exists.
    assembly: bool,
    /// `listen --key` found no AssemblyAI key on this Mac, so the switch has nothing to work with.
    no_key: bool,
    /// `listen --meter` on the input in use, while the window is open; its level lands in `level_file`.
    meter: Option<std::process::Child>,
    level_file: PathBuf,
    levels: VecDeque<f32>,
    /// Why the test hears nothing or the pick was not kept, in words; shown under the input's name.
    problem: Option<String>,
    dark: bool,
    focus: FocusHandle,
    _subscriptions: Vec<Subscription>,
}

impl InputMenu {
    fn new(home: PathBuf, run_dir: PathBuf, forced_dark: Option<bool>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        window.set_native_titlebar_visibility(false);
        let focus = cx.focus_handle();
        focus.focus(window, cx);
        let mut this = Self {
            input: read_input(&home),
            assembly: assembly_file(&home).exists(),
            no_key: false,
            home,
            inputs: None,
            open_device: None,
            meter: None,
            level_file: run_dir.join("input-menu.level"),
            levels: VecDeque::from([0.; 16]),
            problem: None,
            dark: forced_dark.unwrap_or_else(|| theme::is_dark(window.appearance())),
            focus,
            _subscriptions: vec![
                cx.observe_window_appearance(window, move |this, window, cx| {
                    this.dark = forced_dark.unwrap_or_else(|| theme::is_dark(window.appearance()));
                    cx.notify();
                }),
                // A click anywhere else, in Cargo or another app, closes it, like a menu. Not before the
                // meter first hears: the Mac's one-time microphone question takes the focus then.
                cx.observe_window_activation(window, |this, window, _| {
                    if !window.is_window_active() && this.level_file.exists() {
                        window.remove_window();
                    }
                }),
            ],
        };
        this.read_inputs(cx);
        this.start_meter();
        cx.spawn_in(window, async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_millis(100)).await;
                if this.update(cx, |this, cx| this.read_level(cx)).is_err() {
                    break;
                }
            }
        })
        .detach();
        this
    }

    /// Reads every input off the window's thread: the Mac's audio service can stall (restarting, a
    /// Bluetooth device waking), and the window must not wait on it.
    fn read_inputs(&mut self, cx: &mut Context<Self>) {
        let read = cx.background_executor().spawn(async { (list_inputs(), has_assembly_key()) });
        cx.spawn(async move |this, cx| {
            let (inputs, key) = read.await;
            let _ = this.update(cx, |this, cx| {
                this.open_device = in_use(&inputs, this.input.as_ref()).map(|i| i.uid.clone());
                this.inputs = Some(inputs);
                this.no_key = !key;
                cx.notify();
            });
        })
        .detach();
    }

    /// (Re)starts the meter on the input in use. It records and keeps nothing.
    fn start_meter(&mut self) {
        self.stop_meter();
        let _ = std::fs::remove_file(&self.level_file);
        self.levels = VecDeque::from([0.; 16]);
        self.meter = std::process::Command::new(listen_path())
            .arg("--meter")
            .env("LISTEN_LEVEL", &self.level_file)
            .envs(self.input.iter().flat_map(|(uid, channel, _)| {
                [("LISTEN_DEVICE", uid.clone()), ("LISTEN_CHANNEL", channel.to_string())]
            }))
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .ok();
        self.problem = self.meter.is_none().then(|| "The test could not start.".to_owned());
    }

    fn stop_meter(&mut self) {
        if let Some(mut meter) = self.meter.take() {
            let _ = meter.kill();
            let _ = meter.wait();
        }
    }

    fn read_level(&mut self, cx: &mut Context<Self>) {
        // The meter leaves only when it cannot hear the input (no microphone permission, no device).
        if let Some(meter) = &mut self.meter
            && !matches!(meter.try_wait(), Ok(None))
        {
            self.meter = None;
            self.levels = VecDeque::from([0.; 16]);
            self.problem = Some(
                "Can't hear this input. Allow Cargo in System Settings > Privacy & Security > Microphone, or pick another."
                    .to_owned(),
            );
            cx.notify();
            return;
        }
        let level = std::fs::read_to_string(&self.level_file)
            .ok()
            .and_then(|text| text.trim().parse::<f32>().ok())
            .unwrap_or(0.);
        let level = (level.clamp(0., 1.) * 20.).round() / 20.;
        if self.levels.iter().all(|bar| *bar == level) {
            return;
        }
        self.levels.pop_front();
        self.levels.push_back(level);
        cx.notify();
    }

    /// Keeps the input for every recording from now on, and moves the meter to it.
    fn choose_input(&mut self, index: usize, cx: &mut Context<Self>) {
        let inputs = self.inputs.as_deref().unwrap_or_default();
        let Some(input) = inputs.get(index) else { return };
        let words = input_label(inputs, Some(&(input.uid.clone(), input.channel, String::new())));
        let file = input_file(&self.home);
        let saved = file.parent().map_or(Ok(()), std::fs::create_dir_all).and_then(|()| {
            std::fs::write(&file, format!("{}\t{}\t{words}\n", input.uid, input.channel))
        });
        // Recording reads the pick from the file, so a pick that was not written was not made.
        if let Err(error) = saved {
            self.problem = Some(format!("That input was not kept: {error}"));
            cx.notify();
            return;
        }
        self.input = Some((input.uid.clone(), input.channel, words));
        self.start_meter();
        cx.notify();
    }

    /// Turns the AssemblyAI switch over. A recording looks at it when it stops.
    fn toggle_assembly(&mut self, cx: &mut Context<Self>) {
        let file = assembly_file(&self.home);
        let saved = if self.assembly {
            std::fs::remove_file(&file)
        } else {
            file.parent().map_or(Ok(()), std::fs::create_dir_all).and_then(|()| std::fs::write(&file, "on\n"))
        };
        // The recorder reads the switch from the file, so a change that was not written was not made.
        match saved {
            Ok(()) => self.assembly = !self.assembly,
            Err(error) => self.problem = Some(format!("That choice was not kept: {error}")),
        }
        cx.notify();
    }
}

impl Drop for InputMenu {
    fn drop(&mut self) {
        self.stop_meter();
    }
}

impl Render for InputMenu {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = theme::tokens(self.dark);
        let inputs = self.inputs.as_deref().unwrap_or_default();
        let using = in_use(inputs, self.input.as_ref());
        let heard = self.levels.iter().rev().take(5).any(|level| *level > 0.15);
        let (assembly, no_key) = (self.assembly, self.no_key);
        let mut rows = Vec::new();
        for (index, input) in inputs.iter().enumerate() {
            let count = inputs.iter().filter(|other| other.uid == input.uid).count();
            let open = count > 1 && self.open_device.as_deref() == Some(input.uid.as_str());
            if input.channel == 1 {
                let here = using.filter(|using| using.uid == input.uid);
                // A device with one input is picked whole; a closed one with several says which is in use.
                let picked = count == 1 && here.is_some();
                let end = match here {
                    Some(using) if count > 1 && !open => using.name.clone(),
                    _ if count > 1 => format!("{count} inputs"),
                    _ => String::new(),
                };
                let uid = input.uid.clone();
                rows.push(
                    row(("device", index), t)
                        .when(picked, |row| row.bg(t.fill_selected))
                        .when(!picked, |row| row.hover(move |style| style.bg(t.fill_hover)))
                        .active(move |style| style.bg(t.fill_pressed))
                        .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                            if count == 1 {
                                this.choose_input(index, cx);
                            } else {
                                let shut = this.open_device.as_deref() == Some(uid.as_str());
                                this.open_device = (!shut).then(|| uid.clone());
                                cx.notify();
                            }
                        }))
                        .child(row_line(input.device.clone(), FontWeight::MEDIUM, end, String::new(), t))
                        .when(picked, |row| row.child(svg().path("check.svg").size(px(16.)).flex_none().text_color(t.text_primary)))
                        .into_any_element(),
                );
            }
            if open {
                let picked = using == Some(input);
                rows.push(
                    row(("input", index), t)
                        .pl(px(PAST_INDENT))
                        .when(picked, |row| row.bg(t.fill_selected))
                        .when(!picked, |row| row.hover(move |style| style.bg(t.fill_hover)))
                        .active(move |style| style.bg(t.fill_pressed))
                        .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| this.choose_input(index, cx)))
                        .child(row_line(input.name.clone(), FontWeight::NORMAL, String::new(), String::new(), t))
                        .when(picked, |row| row.child(svg().path("check.svg").size(px(16.)).flex_none().text_color(t.text_primary)))
                        .into_any_element(),
                );
            }
        }
        div()
            .track_focus(&self.focus)
            .on_action(cx.listener(|_, _: &CloseTab, window, _| window.remove_window()))
            .on_key_down(|event: &KeyDownEvent, window, _| {
                if event.keystroke.key == "escape" {
                    window.remove_window();
                }
            })
            .size_full()
            .flex()
            .flex_col()
            .bg(t.bg_page)
            .text_color(t.text_primary)
            .font_family(".SystemUIFont")
            .child(
                div()
                    .px(px(16.))
                    .pt(px(14.))
                    .pb(px(8.))
                    .text_size(px(12.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(t.text_secondary)
                    .child("Recording input"),
            )
            .child(
                // The test: what the input in use hears right now. Nothing is recorded.
                div()
                    .mx(px(8.))
                    .px(px(14.))
                    .py(px(12.))
                    .rounded(px(8.))
                    .bg(t.bg_sidebar)
                    .flex()
                    .items_center()
                    .gap(px(12.))
                    .child(svg().path("mic.svg").size(px(16.)).flex_none().text_color(t.text_secondary))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .child(div().truncate().text_size(px(13.)).font_weight(FontWeight::MEDIUM).child(input_label(inputs, self.input.as_ref())))
                            .child(match &self.problem {
                                Some(problem) => div().text_size(px(11.)).font_weight(FontWeight::MEDIUM).child(problem.clone()),
                                None => div()
                                    .text_size(px(11.))
                                    .text_color(t.text_secondary)
                                    .child(if heard { "Hearing you" } else { "Speak to test it" }),
                            }),
                    )
                    .child(
                        div().h(px(20.)).flex_none().flex().items_center().gap(px(2.)).children(self.levels.iter().map(|level| {
                            div().w(px(3.)).h(px(3. + 17. * level)).rounded(px(2.)).bg(t.text_secondary)
                        })),
                    ),
            )
            .child(
                div()
                    .id("inputs")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .flex()
                    .flex_col()
                    .gap(px(2.))
                    .px(px(8.))
                    .pt(px(8.))
                    .pb(px(8.))
                    .when(inputs.is_empty(), |list| {
                        let note = if self.inputs.is_none() { "Looking for inputs" } else { "No inputs found" };
                        list.child(div().px(px(12.)).py(px(6.)).text_size(px(13.)).text_color(t.text_secondary).child(note))
                    })
                    .children(rows),
            )
            .child(
                div()
                    .flex_none()
                    .px(px(16.))
                    .pt(px(6.))
                    .pb(px(6.))
                    .text_size(px(12.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(t.text_secondary)
                    .child("Transcript"),
            )
            .child(
                // What writes the saved text. With no key it dims and says so; on, it can still be turned off.
                div().flex_none().px(px(8.)).pb(px(8.)).child(
                    row("assembly", t)
                        .when(no_key, |row| row.opacity(0.5))
                        .when(assembly, |row| row.bg(t.fill_selected))
                        .when(!assembly && !no_key, |row| row.hover(move |style| style.bg(t.fill_hover)))
                        .when(assembly || !no_key, |row| {
                            row.active(move |style| style.bg(t.fill_pressed))
                                .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.toggle_assembly(cx)))
                        })
                        .when(!assembly && no_key, |row| row.cursor_default())
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .flex()
                                .flex_col()
                                .child(div().text_size(px(13.)).font_weight(FontWeight::MEDIUM).child("Send to AssemblyAI on Stop"))
                                .child(div().text_size(px(11.)).text_color(t.text_secondary).child(if no_key {
                                    "No AssemblyAI key on this Mac."
                                } else {
                                    "Its text replaces Apple's. Off, nothing leaves this Mac."
                                })),
                        )
                        .when(assembly, |row| row.child(svg().path("check.svg").size(px(16.)).flex_none().text_color(t.text_primary))),
                ),
            )
    }
}

/// `listen`, Cargo's recorder, built into the app beside it.
fn listen_path() -> PathBuf {
    std::env::current_exe().unwrap_or_default().with_file_name("listen")
}

/// Every input the Mac can record from now, by `listen --inputs` (none when it cannot run).
fn list_inputs() -> Vec<Input> {
    let out = std::process::Command::new(listen_path()).arg("--inputs").stderr(std::process::Stdio::null()).output();
    out.map(|out| parse_inputs(&String::from_utf8_lossy(&out.stdout))).unwrap_or_default()
}

/// `listen --inputs`'s lines: device id, input number, device name, input name, `default` or nothing.
fn parse_inputs(text: &str) -> Vec<Input> {
    text.lines()
        .filter_map(|line| {
            let mut field = line.split('\t');
            Some(Input {
                uid: field.next()?.to_owned(),
                channel: field.next()?.parse().ok()?,
                device: field.next()?.to_owned(),
                name: field.next()?.to_owned(),
                default: field.next() == Some("default"),
            })
        })
        .collect()
}

/// Where the picked input is kept: device id, input number and its words, a tab between.
fn input_file(home: &Path) -> PathBuf {
    home.join("Library/Application Support/terminal-beta/input")
}

/// The AssemblyAI switch: on while this file is there. The recorder looks when a recording stops.
fn assembly_file(home: &Path) -> PathBuf {
    home.join("Library/Application Support/terminal-beta/assemblyai")
}

/// Whether `listen` finds an AssemblyAI key on this Mac (`listen --key`).
fn has_assembly_key() -> bool {
    std::process::Command::new(listen_path()).arg("--key").status().is_ok_and(|status| status.success())
}

fn read_input(home: &Path) -> Option<(String, u32, String)> {
    let text = std::fs::read_to_string(input_file(home)).ok()?;
    let mut field = text.trim_end_matches('\n').splitn(3, '\t');
    Some((field.next()?.to_owned(), field.next()?.parse().ok()?, field.next().unwrap_or_default().to_owned()))
}

/// The input a recording would use now: the picked one when it is plugged in, else the Mac's default.
fn in_use<'a>(inputs: &'a [Input], picked: Option<&(String, u32, String)>) -> Option<&'a Input> {
    match picked {
        Some((uid, channel, _)) => inputs.iter().find(|input| &input.uid == uid && input.channel == *channel),
        None => inputs.iter().find(|input| input.default),
    }
}

/// The input in words: "A MIC/LINE/HIZ 1 · Universal Audio Thunderbolt", or a one-input device's name.
/// A picked input that is unplugged says so (`listen` records from the Mac's default then).
fn input_label(inputs: &[Input], picked: Option<&(String, u32, String)>) -> String {
    match (in_use(inputs, picked), picked) {
        (Some(input), _) if inputs.iter().filter(|other| other.uid == input.uid).count() > 1 => {
            format!("{} · {}", input.name, input.device)
        }
        (Some(input), _) => input.device.clone(),
        (None, Some((_, _, words))) => format!("{words}, not connected"),
        (None, None) => "Microphone".into(),
    }
}

fn row(id: impl Into<ElementId>, _t: Tokens) -> Stateful<Div> {
    div()
        .id(id)
        .min_h(px(32.))
        .flex_none()
        .px(px(12.))
        .py(px(6.))
        .flex()
        .items_center()
        .gap(px(10.))
        .rounded(px(8.))
        .cursor_pointer()
}

/// One line: the name, and at its end the state or project in the secondary color, cut short
/// when it is long, then `tail` (an age), which never is.
fn row_line(title: impl Into<SharedString>, weight: FontWeight, end: String, tail: String, t: Tokens) -> Div {
    div()
        .flex_1()
        .min_w_0()
        .flex()
        .items_center()
        .gap(px(8.))
        .child(div().flex_1().min_w_0().truncate().text_size(px(13.)).font_weight(weight).child(title.into()))
        .child(
            div()
                .flex_none()
                .max_w(px(150.))
                .flex()
                .text_size(px(11.))
                .text_color(t.text_secondary)
                .child(div().min_w_0().truncate().child(end))
                .child(div().flex_none().child(tail)),
        )
}

/// Room in front of a name for its check mark.
const PAST_INDENT: f32 = 30.0;

/// How many past sessions show at rest; the rest open on a press.
const PAST_RECENT: usize = 5;

/// The day over the past sessions last used on it.
fn day_header(day: &'static str, t: Tokens) -> Div {
    div()
        .flex_none()
        .px(px(12.))
        .pt(px(10.))
        .pb(px(2.))
        .text_size(px(11.))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(t.text_secondary)
        .child(day)
}

fn local_date(at: SystemTime) -> jiff::civil::Date {
    jiff::Timestamp::try_from(at).unwrap_or_default().to_zoned(jiff::tz::TimeZone::system()).date()
}

fn day_name(then: jiff::civil::Date, today: jiff::civil::Date) -> &'static str {
    match (today - then).get_days() {
        ..=0 => "Today",
        1 => "Yesterday",
        2..=6 => "Last 7 days",
        _ => "Older",
    }
}

/// A folder by its own name; home is `~`.
fn folder_name(folder: &Path, home: &Path) -> String {
    match folder.file_name() {
        Some(name) if folder != home => name.to_string_lossy().into_owned(),
        _ => display_path(folder, home),
    }
}

/// Each folder's name, or its whole path when another folder in the list has the same name.
fn folder_labels<'a>(sessions: &[&'a SessionMeta], home: &Path) -> HashMap<&'a Path, String> {
    let folders: HashSet<&Path> = sessions.iter().map(|session| session.last_cwd.as_path()).collect();
    let mut names: HashMap<String, usize> = HashMap::new();
    for folder in &folders {
        *names.entry(folder_name(folder, home)).or_default() += 1;
    }
    folders
        .into_iter()
        .map(|folder| {
            let name = folder_name(folder, home);
            let label = if names[&name] > 1 { display_path(folder, home) } else { name };
            (folder, label)
        })
        .collect()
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
        60..3_600 => format!("{}m", seconds / 60),
        3_600..86_400 => format!("{}h", seconds / 3_600),
        86_400..604_800 => format!("{}d", seconds / 86_400),
        _ => jiff::Timestamp::try_from(then).map_or_else(
            |_| String::new(),
            |stamp| {
                stamp.to_zoned(jiff::tz::TimeZone::system()).strftime("%m/%d/%Y").to_string()
            },
        ),
    }
}

/// Where the recording saved its text, from `listen`'s last line:
/// "Saved to ~/Desktop/Recordings/<name>.txt, audio beside it."
fn saved_transcript(lines: &[String], home: &Path) -> Option<PathBuf> {
    let path = lines.last()?.strip_prefix("Saved to ")?.strip_suffix(", audio beside it.")?;
    Some(match path.strip_prefix("~/") {
        Some(rest) => home.join(rest),
        None => PathBuf::from(path),
    })
}

/// Puts the saved file's phrases in the panel in place of the ones heard live: the file names the
/// speakers, or holds AssemblyAI's text. Same count: phrase for phrase, so the recorder's own lines
/// (which mic, a warning) stay put. Another count (AssemblyAI's sentences are its own): the saved
/// phrases go where the first live one was, and the recorder's later lines follow them.
fn swap_saved(lines: &mut Vec<String>, saved: &str) {
    let named: Vec<&str> = saved.lines().filter(|line| is_phrase(line)).collect();
    if named.len() == lines.iter().filter(|line| is_phrase(line)).count() {
        let heard = lines.iter_mut().filter(|line| is_phrase(line));
        heard.zip(named).for_each(|(line, name)| *line = name.to_owned());
    } else if !named.is_empty() {
        // Nothing heard live: after the recorder's first line (which mic).
        let first = lines.iter().position(|line| is_phrase(line)).unwrap_or(lines.len().min(1));
        let after: Vec<String> = lines.drain(first..).filter(|line| !is_phrase(line)).collect();
        lines.extend(named.into_iter().map(str::to_owned));
        lines.extend(after);
    }
}

/// The lines a recording wrote, blank ones left out. Read whole each tick: an hour of talk is
/// about 50 KB.
/// A line of what was said, `[m:ss] ...`, as opposed to the recorder's own notes.
fn is_phrase(line: &str) -> bool {
    line.strip_prefix('[').is_some_and(|rest| rest.starts_with(|c: char| c.is_ascii_digit()))
}

/// `Speaker 2: what was said` split into the name and the words.
fn speaker(text: &str) -> Option<(&str, &str)> {
    let (who, said) = text.split_once(": ")?;
    who.strip_prefix("Speaker ")?.parse::<u32>().ok()?;
    Some((who, said))
}

/// Seconds as the header shows them: 0:07, 12:40, 1:02:09.
fn elapsed(seconds: u64) -> String {
    let (h, m, s) = (seconds / 3600, seconds / 60 % 60, seconds % 60);
    if h > 0 { format!("{h}:{m:02}:{s:02}") } else { format!("{m}:{s:02}") }
}

fn log_lines(log: &Path) -> Vec<String> {
    let text = std::fs::read(log).unwrap_or_default();
    String::from_utf8_lossy(&text).lines().map(str::trim).filter(|l| !l.is_empty()).map(str::to_owned).collect()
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
            KeyBinding::new("cmd-shift-r", Record, None),
            KeyBinding::new("cmd-w", CloseTab, None),
            KeyBinding::new("cmd-p", FindSession, None),
            KeyBinding::new("cmd-b", ToggleSidebar, None),
            KeyBinding::new("cmd-q", Quit, None),
        ]);
        cx.on_action(|_: &Quit, cx| cx.quit());
        #[cfg(target_os = "macos")]
        cx.set_reduce_motion(reduce_motion());
        cx.set_menus(menus(std::env::var("TERMINAL_BETA_POSE").as_deref() != Ok("hidden"), false));
        // Closing the input menu leaves Cargo open; closing the main window quits.
        cx.on_window_closed(|cx, _| {
            if !cx.windows().iter().any(|window| window.downcast::<Root>().is_some()) {
                cx.quit();
            }
        })
        .detach();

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
    fn a_call_shows_both_sides_and_silence_draws_nothing() {
        let file = std::env::temp_dir().join(format!("terminal-beta-call-{}.level", std::process::id()));
        let mut call = Call::start(None, file.clone(), None);
        assert!(!call.read_level()); // nothing written yet
        assert_eq!(call.says(&TabState::Ready), "On a call"); // no meter: nothing to go by
        call.meter = std::process::Command::new("/usr/bin/true").spawn().ok();
        assert_eq!(call.says(&TabState::Ready), "Connecting");
        assert!(!call.given_up());
        call.started -= Duration::from_secs(31);
        assert!(call.given_up());
        std::fs::write(&file, "0.500 0.913 1\n").unwrap();
        assert!(call.read_level());
        assert!(!call.given_up()); // connected late: the bar is back, its clock at zero
        assert_eq!(call.started.elapsed().as_secs(), 0);
        assert_eq!((call.you.back(), call.claude.back()), (Some(&0.5), Some(&0.9)));
        assert_eq!(call.says(&TabState::Ready), "Claude is talking");
        std::fs::write(&file, "0.900 0.000 1\n").unwrap();
        (0..5).for_each(|_| assert!(call.read_level()));
        assert_eq!(call.says(&TabState::Working), "Hearing you");
        std::fs::write(&file, "0.000 0.000 1\n").unwrap();
        assert_eq!((0..60).filter(|_| call.read_level()).count(), CALL_BARS); // the bars run out, then stay still
        assert_eq!(call.says(&TabState::Working), "Claude is working");
        assert_eq!(call.says(&TabState::Ready), "Listening");
        drop(call);
        assert!(!file.exists());
    }

    #[test]
    fn the_input_row_names_the_input_in_use() {
        let inputs = parse_inputs(
            "ua\t1\tUniversal Audio Thunderbolt\tA MIC/LINE/HIZ 1\tdefault\nua\t19\tUniversal Audio Thunderbolt\tB MIC/LINE 3\t\n\
             teams\t1\tMicrosoft Teams Audio\tInput 1\t\nnot a line\n",
        );
        assert_eq!(inputs.len(), 3);
        assert_eq!(input_label(&inputs, None), "A MIC/LINE/HIZ 1 · Universal Audio Thunderbolt");
        let sphere = ("ua".to_owned(), 19, String::new());
        assert_eq!(input_label(&inputs, Some(&sphere)), "B MIC/LINE 3 · Universal Audio Thunderbolt");
        assert_eq!(input_label(&inputs, Some(&("teams".to_owned(), 1, String::new()))), "Microsoft Teams Audio");
        let gone = ("opal".to_owned(), 1, "Opal C1 Audio Mic".to_owned());
        assert_eq!(input_label(&inputs, Some(&gone)), "Opal C1 Audio Mic, not connected");
        assert_eq!(in_use(&inputs, Some(&gone)), None);
        assert_eq!(input_label(&[], None), "Microphone");
    }

    #[test]
    fn the_transcript_panel_shows_every_line_written_and_no_blank_ones() {
        let log = std::env::temp_dir().join(format!("terminal-beta-record-{}.log", std::process::id()));
        assert!(log_lines(&log).is_empty());
        std::fs::write(&log, "Recording from the mic.\n[0:02] Hello there.\n\nStopped. Finishing the text...\n").unwrap();
        assert_eq!(log_lines(&log), ["Recording from the mic.", "[0:02] Hello there.", "Stopped. Finishing the text..."]);
        let _ = std::fs::remove_file(&log);
    }

    #[test]
    fn speaker_names_and_the_header_clock_read_right() {
        assert_eq!(speaker("Speaker 2: Okay, let's wrap up."), Some(("Speaker 2", "Okay, let's wrap up.")));
        assert_eq!(speaker("Note: not a speaker"), None);
        assert!(is_phrase("[1:02:09] Speaker 1: Works for me.") && !is_phrase("[Profiling] Embedding timings"));
        assert_eq!(speaker("Speaker one: not a number"), None);
        assert_eq!((elapsed(7), elapsed(760), elapsed(3729)), ("0:07".into(), "12:40".into(), "1:02:09".into()));
    }

    #[test]
    fn the_panel_takes_the_saved_lines_whatever_their_count() {
        let live = || {
            ["Recording from the mic.", "[0:01] Okay lets wrap", "[0:04] up", "Stopped. Finishing the text...", "Saved."]
                .map(String::from)
                .to_vec()
        };
        // The same count (speakers named on this Mac): phrase for phrase.
        let mut lines = live();
        swap_saved(&mut lines, "[0:01] Speaker 1: Okay lets wrap\n[0:04] Speaker 1: up\n");
        assert_eq!(lines[1..3], ["[0:01] Speaker 1: Okay lets wrap", "[0:04] Speaker 1: up"]);
        assert_eq!((lines[0].as_str(), lines.len()), ("Recording from the mic.", 5));
        // AssemblyAI's sentences, another count: they take the live phrases' place.
        let mut lines = live();
        swap_saved(&mut lines, "[0:01] Okay, let's wrap up.\n");
        assert_eq!(lines, ["Recording from the mic.", "[0:01] Okay, let's wrap up.", "Stopped. Finishing the text...", "Saved."]);
        // Nothing was heard live: the saved phrases go under the first line.
        let mut lines = vec!["Recording from the mic.".to_owned(), "Stopped. Finishing the text...".to_owned()];
        swap_saved(&mut lines, "[0:01] Hello.\n[0:03] Anyone?\n");
        assert_eq!(lines, ["Recording from the mic.", "[0:01] Hello.", "[0:03] Anyone?", "Stopped. Finishing the text..."]);
        // A saved file with no phrases leaves the live ones.
        let mut lines = live();
        swap_saved(&mut lines, "");
        assert_eq!(lines, live());
    }

    #[test]
    fn the_saved_transcript_is_found_from_the_recorders_last_line() {
        let home = Path::new("/Users/me");
        let lines = ["[0:02] Hello.", "Saved to ~/Desktop/Recordings/2026-12-15 7.52.10 AM.txt, audio beside it."]
            .map(String::from);
        assert_eq!(
            saved_transcript(&lines, home),
            Some(PathBuf::from("/Users/me/Desktop/Recordings/2026-12-15 7.52.10 AM.txt"))
        );
        // Not saved (no mic, or an error): nothing to type.
        assert_eq!(saved_transcript(&lines[..1], home), None);
        // The two sides agree on the wording.
        assert!(include_str!("../listen/main.swift").contains(r#"print("Saved to \(textURL.path.replacingOccurrences(of: home, with: "~")), audio beside it.")"#));
    }

    #[test]
    fn dropped_paths_are_typed_so_a_shell_reads_them_back() {
        let plain = PathBuf::from("/Users/me/Desktop/terminal-beta");
        assert_eq!(drop_text(&[plain.clone()]), "/Users/me/Desktop/terminal-beta");
        let odd = PathBuf::from("/tmp/It's a (new) folder & more");
        assert_eq!(drop_text(&[odd.clone()]), r"/tmp/It\'s\ a\ \(new\)\ folder\ \&\ more");
        // The shell itself gives the same paths back.
        let line = format!("printf '%s\\n' {}", drop_text(&[plain, odd]));
        let read = std::process::Command::new("/bin/zsh").args(["-fc", &line]).output().unwrap();
        assert_eq!(
            String::from_utf8_lossy(&read.stdout),
            "/Users/me/Desktop/terminal-beta\n/tmp/It's a (new) folder & more\n"
        );
        // A name with a line break would press Return: it is not typed.
        let breaks = [PathBuf::from("/tmp/a\n~/run.sh"), PathBuf::from("/tmp/b")];
        assert_eq!(drop_text(&breaks), "/tmp/b");
    }

    #[test]
    fn select_all_takes_every_row_and_a_second_press_drops_them() {
        let ids = |list: &[&str]| list.iter().map(|id| (*id).to_owned()).collect::<Vec<_>>();
        let mut picked = ids(&["b", "x"]);
        pick_all(&mut picked, &ids(&["a", "b", "c"]));
        assert_eq!(picked, ["b", "x", "a", "c"]);
        // All of them picked already: they go, and a pick outside the list stays.
        pick_all(&mut picked, &ids(&["a", "b", "c"]));
        assert_eq!(picked, ["x"]);
        // An empty list picks nothing and drops nothing.
        pick_all(&mut picked, &[]);
        assert_eq!(picked, ["x"]);
    }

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
    fn a_folder_goes_by_its_own_name() {
        let home = Path::new("/Users/someone");
        assert_eq!(folder_name(Path::new("/Users/someone/Desktop/terminal-beta"), home), "terminal-beta");
        assert_eq!(folder_name(home, home), "~");
    }

    #[test]
    fn two_folders_with_one_name_show_their_paths() {
        let home = Path::new("/Users/someone");
        let at = |dir: &str| SessionMeta {
            id: dir.into(),
            path: PathBuf::new(),
            title: String::new(),
            named: false,
            cwd: PathBuf::from(dir),
            last_cwd: PathBuf::from(dir),
            modified: SystemTime::UNIX_EPOCH,
        };
        let (a, b, c) = (at("/Users/someone/code/site"), at("/Users/someone/old/site"), at("/Users/someone/recipes"));
        let labels = folder_labels(&[&a, &b, &c], home);
        assert_eq!(labels[Path::new("/Users/someone/code/site")], "~/code/site");
        assert_eq!(labels[Path::new("/Users/someone/old/site")], "~/old/site");
        assert_eq!(labels[Path::new("/Users/someone/recipes")], "recipes");
    }

    #[test]
    fn past_sessions_fall_under_the_day_they_were_last_used() {
        let today = jiff::civil::date(2027, 1, 1);
        let name = |year, month, day| day_name(jiff::civil::date(year, month, day), today);
        assert_eq!(name(2027, 1, 1), "Today");
        assert_eq!(name(2026, 12, 31), "Yesterday");
        assert_eq!(name(2026, 12, 30), "Last 7 days");
        assert_eq!(name(2026, 12, 26), "Last 7 days");
        assert_eq!(name(2026, 12, 25), "Older");
        assert_eq!(name(2025, 12, 31), "Older");
        // A clock set back: still today, never a day that has not come.
        assert_eq!(name(2027, 1, 2), "Today");
    }

    #[test]
    fn recent_times_are_relative_and_old_ones_are_month_day_year() {
        let now = SystemTime::now();
        let ago = |seconds: u64| when(now - Duration::from_secs(seconds), now);
        assert_eq!(ago(5), "now");
        assert_eq!(ago(59 * 60), "59m");
        assert_eq!(ago(5 * 3_600), "5h");
        assert_eq!(ago(6 * 86_400), "6d");
        let date = ago(30 * 86_400);
        let parts: Vec<&str> = date.split('/').collect();
        assert_eq!(parts.len(), 3, "{date}");
        assert_eq!(parts[2].len(), 4, "{date}");
    }
}
