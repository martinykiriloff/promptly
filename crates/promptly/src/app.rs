//! The main window: sessions + attention queue on the left, terminal panes
//! (with docked composer) in the middle, review pane on the right.

#[path = "flow_view.rs"]
mod flow_view;
#[path = "flows.rs"]
mod flows;

use egui::{Color32, FontId, Key, KeyboardShortcut, Modifiers, RichText};
use parking_lot::Mutex;
use promptly_core::config::{self, Config};
use promptly_core::git;
use promptly_core::hooks::{self, InjectedSettings};
use promptly_core::index::{SessionIndex, SessionRecord};
use promptly_core::ipc::{self, ControlRequest, Incoming, Server};
use promptly_core::sanitize;
use promptly_core::state::SessionState;
use promptly_core::transcript::StepKind;
use promptly_core::util;
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, Instant};

use crate::composer::{Composer, ComposerAction};
use crate::events::AppEvent;
use crate::pty::{Pane, PaneId, ShellMark, SpawnSpec};
use crate::review::{ReviewAction, ReviewState};
use crate::session::{
    ClaudeLink, Core, LinkCtx, PaneKind, SavedLayout, SavedPane, SessionMeta, SharedCore,
};
use crate::term_view::{self, SearchState, ViewOptions, ViewState};
use crate::ui_kit::{self as kit, Icon};
use crate::{charts, shell_integration, theme};

struct PaneEntry {
    pane: Pane,
    view: ViewState,
    _link: Option<ClaudeLink>,
}

struct Tab {
    panes: Vec<PaneId>,
    vertical: bool,
}

#[derive(Default)]
pub struct NewSession {
    pub cwd: Option<PathBuf>,
    pub claude: bool,
    pub resume: Option<String>,
    pub worktree: Option<String>,
    pub prompt: Option<String>,
    pub split: Option<bool>,
    /// Claude account id; `None` uses the active account.
    pub account: Option<String>,
    /// Run in this existing worktree of `cwd`'s repository.
    pub in_worktree: Option<git::Worktree>,
    /// Extra `claude` arguments, after the profile's.
    pub args: Vec<String>,
    /// The step it does in a flow; opens behind what's on screen.
    pub flow: Option<&'static str>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Action {
    Palette,
    NewClaude,
    NewClaudeWorktree,
    NewShell,
    SplitRight,
    SplitDown,
    ClosePane,
    NextAttention,
    ToggleReview,
    ToggleComposer,
    ToggleGrid,
    History,
    FanOut,
    NewFlow,
    Search,
    Settings,
    EventLog,
    CopyDiagnostics,
    NextPane,
    PrevPane,
    FontUp,
    FontDown,
    ReloadConfig,
    RemoveWorktree,
    TranscriptView,
    Usage,
    CheckUpdates,
    InstallUpdate,
    ReviewFull,
    ToggleThinking,
    SwitchAccount,
    AddAccount,
    AskCommand,
    Export,
}

const ACTIONS: &[(Action, &str, &str, &str)] = &[
    (
        Action::Palette,
        "palette",
        "Command palette",
        "primary+shift+p",
    ),
    (
        Action::NewClaude,
        "new_claude",
        "New Claude session",
        "primary+n",
    ),
    (
        Action::NewClaudeWorktree,
        "new_claude_worktree",
        "New Claude session in a git worktree",
        "primary+shift+n",
    ),
    (Action::NewShell, "new_shell", "New shell tab", "primary+t"),
    (
        Action::SplitRight,
        "split_right",
        "Split right",
        "primary+d",
    ),
    (
        Action::SplitDown,
        "split_down",
        "Split down",
        "primary+shift+d",
    ),
    (Action::ClosePane, "close_pane", "Close pane", "primary+w"),
    (
        Action::NextAttention,
        "next_attention",
        "Jump to next session that needs you",
        "primary+j",
    ),
    (
        Action::ToggleReview,
        "toggle_review",
        "Toggle review pane",
        "primary+e",
    ),
    (
        Action::ToggleComposer,
        "toggle_composer",
        "Toggle composer",
        "primary+l",
    ),
    (
        Action::ToggleGrid,
        "toggle_grid",
        "Show all sessions (board)",
        "primary+g",
    ),
    (
        Action::History,
        "history",
        "Search and resume past sessions",
        "primary+r",
    ),
    (
        Action::NewFlow,
        "new_flow",
        "New flow: plan, build, test, review, approve",
        "primary+shift+l",
    ),
    (
        Action::FanOut,
        "fan_out",
        "Fan out: one session per task",
        "primary+shift+f",
    ),
    (Action::Search, "search", "Search scrollback", "primary+f"),
    (Action::Settings, "settings", "Settings", "primary+comma"),
    (
        Action::EventLog,
        "event_log",
        "Hook event log",
        "primary+shift+e",
    ),
    (
        Action::CopyDiagnostics,
        "copy_diagnostics",
        "Copy diagnostics",
        "",
    ),
    (
        Action::NextPane,
        "next_pane",
        "Next session",
        "primary+closebracket",
    ),
    (
        Action::PrevPane,
        "prev_pane",
        "Previous session",
        "primary+openbracket",
    ),
    (
        Action::FontUp,
        "font_up",
        "Increase font size",
        "primary+equals",
    ),
    (
        Action::FontDown,
        "font_down",
        "Decrease font size",
        "primary+minus",
    ),
    (Action::ReloadConfig, "reload_config", "Reload config", ""),
    (
        Action::RemoveWorktree,
        "remove_worktree",
        "Remove this session's worktree",
        "",
    ),
    (
        Action::TranscriptView,
        "transcript_view",
        "Show session transcript",
        "primary+shift+t",
    ),
    (Action::Usage, "usage", "Usage dashboard", "primary+u"),
    (
        Action::ToggleThinking,
        "toggle_thinking",
        "Show Claude's thinking",
        "primary+shift+k",
    ),
    (
        Action::ReviewFull,
        "review_full",
        "Review all changes (full width)",
        "primary+shift+r",
    ),
    (
        Action::CheckUpdates,
        "check_updates",
        "Check for updates",
        "",
    ),
    (
        Action::InstallUpdate,
        "install_update",
        "Install available update",
        "",
    ),
    (
        Action::SwitchAccount,
        "switch_account",
        "Switch Claude account",
        "primary+shift+a",
    ),
    (Action::AddAccount, "add_account", "Add Claude account", ""),
    (
        Action::AskCommand,
        "ask_command",
        "Ask Claude for a shell command",
        "primary+i",
    ),
    (
        Action::Export,
        "export_session",
        "Export conversation as Markdown",
        "",
    ),
];

/// An image shown by [`App::preview_image`].
struct ImagePreview {
    path: PathBuf,
    bytes: u64,
    /// Filled by the decoding thread: the pixels to show, and the image's
    /// own size (the pixels are smaller if it was too big for the GPU).
    #[allow(clippy::type_complexity)]
    decoded: Arc<Mutex<Option<Result<(egui::ColorImage, [usize; 2]), String>>>>,
    texture: Option<egui::TextureHandle>,
    size: Option<[usize; 2]>,
    error: Option<String>,
}

/// The local file a terminal link points at, if it is one: an absolute
/// path, `~/…`, `./…` or `../…` (from the session's folder), or `file://`.
fn local_path(target: &str, cwd: Option<&Path>) -> Option<PathBuf> {
    if let Some(rest) = target.strip_prefix("file://") {
        // file://host/path: the path starts at the first slash.
        let path = &rest[rest.find('/')?..];
        return Some(PathBuf::from(percent_decode(path)));
    }
    if let Some(rest) = target.strip_prefix("~/") {
        return Some(promptly_core::paths::home().join(rest));
    }
    if target.starts_with('/') {
        return Some(PathBuf::from(target));
    }
    if target.starts_with("./") || target.starts_with("../") {
        return cwd.map(|d| d.join(target));
    }
    None
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        let hex = |c: u8| (c as char).to_digit(16);
        match (
            b[i],
            b.get(i + 1).and_then(|c| hex(*c)),
            b.get(i + 2).and_then(|c| hex(*c)),
        ) {
            (b'%', Some(h), Some(l)) => {
                out.push((h * 16 + l) as u8);
                i += 3;
            }
            (c, ..) => {
                out.push(c);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Images Promptly can show itself.
fn is_image(p: &Path) -> bool {
    p.extension().and_then(|e| e.to_str()).is_some_and(|e| {
        ["png", "jpg", "jpeg", "gif", "webp"].contains(&e.to_ascii_lowercase().as_str())
    })
}

fn fmt_bytes(n: u64) -> String {
    match n {
        n if n >= 1 << 20 => format!("{:.1} MB", n as f64 / (1u64 << 20) as f64),
        n if n >= 1 << 10 => format!("{} KB", n >> 10),
        n => format!("{n} bytes"),
    }
}

const REVEAL_LABEL: &str = if cfg!(target_os = "macos") {
    "Show in Finder"
} else {
    "Open Folder"
};
const HELP_URL: &str = "https://github.com/martinykiriloff/promptly#readme";
const ISSUES_URL: &str = "https://github.com/martinykiriloff/promptly/issues/new";
/// Settings > Shortcuts (see `settings_window`).
const SHORTCUTS_TAB: usize = 5;

struct Palette {
    query: String,
    sel: usize,
}

struct HistoryPicker {
    query: String,
    results: Vec<SessionRecord>,
    sel: usize,
    dirty: bool,
}

struct FanOut {
    tasks: String,
    cwd: String,
    worktrees: bool,
}

pub struct App {
    cfg: Config,
    cfg_error: Option<String>,
    core: SharedCore,
    tx: Sender<AppEvent>,
    rx: Receiver<AppEvent>,
    ctx: egui::Context,
    panes: BTreeMap<PaneId, PaneEntry>,
    tabs: Vec<Tab>,
    active_tab: usize,
    active: Option<PaneId>,
    next_id: PaneId,
    font_size: f32,
    composer: Composer,
    composer_open: bool,
    review: ReviewState,
    review_open: bool,
    /// Review takes the whole main area, like a pull request page.
    review_full: bool,
    palette: Option<Palette>,
    history: Option<HistoryPicker>,
    fanout: Option<FanOut>,
    flows: flows::Flows,
    /// Plain-English request being turned into a command (shell panes).
    ask: Option<crate::ask::Ask>,
    /// Commands the user's shell knows; filled in the background.
    known_commands: Arc<Mutex<Arc<std::collections::HashSet<String>>>>,
    /// Turn plain English typed in a shell pane into a command.
    ai_commands: bool,
    /// Send the last lines of the terminal along with the request.
    ai_output: bool,
    /// Model for generated commands ("sonnet" or "haiku").
    ai_model: String,
    /// Terminal font family (fonts::BUILTIN = Fira Code Retina).
    terminal_font: String,
    /// Draw the terminal font's ligatures.
    ligatures: bool,
    /// The theme on screen (theme::all() names), picked from the two below.
    theme_name: String,
    /// Follow macOS's Light/Dark mode, or keep one.
    appearance: Appearance,
    light_theme: String,
    dark_theme: String,
    /// What the window's own chrome (traffic lights) was last told.
    window_appearance: Option<Appearance>,
    /// Shortcut overrides from Settings: action name -> spec ("" unbinds).
    key_overrides: std::collections::BTreeMap<String, String>,
    /// Settings > Shortcuts is waiting for keys for this action.
    capturing: Option<&'static str>,
    /// Spending caps (USD); None = no cap.
    session_budget: Option<f64>,
    daily_budget: Option<f64>,
    /// Crash reports from earlier runs, waiting for the user's choice.
    crashes: Vec<PathBuf>,
    /// The user turned off the crash-report offer.
    crash_ask_off: bool,
    /// Saved prompts (Settings > Prompts, and the input's + menu).
    prompts: Vec<promptly_core::prompts::SavedPrompt>,
    /// Installed monospace families, loaded when Settings first needs them.
    mono_families: Arc<Mutex<Option<Vec<String>>>>,
    /// Name typed in the "Add account" sheet, while it is open.
    add_account: Option<String>,
    /// Last time account identities were re-read (to catch a `/login`).
    accounts_checked: Instant,
    settings_open: bool,
    log_open: bool,
    transcript_open: bool,
    grid_mode: bool,
    /// The overview's layout, and the session shown in its details panel.
    board_view: BoardView,
    board_pick: Option<PaneId>,
    usage_mode: bool,
    reduce_motion: bool,
    /// Off by default: show Claude's thinking (Settings › Claude).
    show_thinking: bool,
    thinking_open: bool,
    /// Off by default: Promptly's composer replaces Claude Code's input box.
    show_claude_input: bool,
    update: Arc<Mutex<UpdateState>>,
    recorder: Option<crate::record::Recorder>,
    paste_review: Option<(PaneId, String)>,
    /// An image opened from the terminal (⌘-click), shown over the window.
    preview: Option<ImagePreview>,
    restore: Option<SavedLayout>,
    index: Arc<Mutex<Option<SessionIndex>>>,
    _control: Option<Server>,
    control_path: Option<PathBuf>,
    ctl_path: Option<PathBuf>,
    hooks_locked: bool,
    /// The commit sheet, while open.
    commit_sheet: Option<CommitSheet>,
    /// Notices from background work (push, commit), shown as notifications.
    bg_notices: Arc<Mutex<Vec<String>>>,
    /// Notifications shown at the top, newest last: (id, text, shown at).
    toasts: Vec<(u64, String, Instant)>,
    toast_seq: u64,
    focus_terminal: bool,
    last_poll: Instant,
    shortcuts: Vec<(Action, KeyboardShortcut)>,
    /// The macOS menu bar (None elsewhere, and in tests).
    menu: Option<crate::menu::MenuBar>,
    /// Menu picks waiting for this frame's `ui`.
    menu_picked: Vec<crate::menu::Picked>,
    /// Input to replay next frame (e.g. Paste from a right-click menu).
    injected: Vec<egui::Event>,
    option_as_meta: bool,
    high_contrast: bool,
}

impl App {
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        let ctx = cc.egui_ctx.clone();
        let (cfg, cfg_error) = Config::load();
        let early = Prefs::load();
        crate::fonts::install(&ctx, &early.terminal_font);
        theme::load_custom();
        {
            let (a, light, dark) = appearance_from(&early);
            let light_mode = match a {
                Appearance::Light => true,
                Appearance::Dark => false,
                Appearance::Auto => ctx.system_theme() == Some(egui::Theme::Light),
            };
            theme::set(if light_mode { &light } else { &dark });
        }
        theme::apply_chrome(&ctx, false);
        let _ = shell_integration::install();
        let (tx, rx) = mpsc::channel();
        let core: SharedCore = Arc::new(Mutex::new(Core::new()));
        {
            let mut c = core.lock();
            c.notifications_enabled = cfg.notifications.enabled;
            c.policy.notify_on_finish = cfg.notifications.on_finish;
            c.policy.max_per_minute = cfg.notifications.max_per_minute;
        }

        // Control socket for `promptly-ctl new-session|notify|list|focus`.
        let control_path = ipc::control_socket_path().ok();
        let control = control_path.as_ref().and_then(|p| {
            let tx = tx.clone();
            let ctx = ctx.clone();
            Server::spawn(p.clone(), None, move |m| {
                if let Incoming::Control(req, resp) = m {
                    let _ = tx.send(AppEvent::Control(req, resp));
                    ctx.request_repaint();
                }
            })
            .ok()
        });

        // Session index: refresh in the background now and every two minutes.
        let index: Arc<Mutex<Option<SessionIndex>>> = Arc::new(Mutex::new(None));
        {
            let index = index.clone();
            let tx = tx.clone();
            let ctx = ctx.clone();
            let core = core.clone();
            // History covers every account.
            let projects = move || -> Vec<PathBuf> {
                core.lock()
                    .accounts
                    .iter()
                    .map(|a| a.projects_dir())
                    .collect()
            };
            std::thread::Builder::new()
                .name("session index".into())
                .spawn(move || {
                    let db = promptly_core::paths::data_dir().join("index.sqlite");
                    let Ok(mut idx) = SessionIndex::open(&db) else {
                        return;
                    };
                    for p in projects() {
                        let _ = idx.refresh(&p);
                    }
                    *index.lock() = Some(idx);
                    let _ = tx.send(AppEvent::IndexRefreshed);
                    ctx.request_repaint();
                    loop {
                        std::thread::sleep(Duration::from_secs(120));
                        let dirs = projects();
                        if let Some(idx) = index.lock().as_mut() {
                            for p in dirs {
                                let _ = idx.refresh(&p);
                            }
                        }
                        let _ = tx.send(AppEvent::IndexRefreshed);
                    }
                })
                .ok();
        }

        // Today's tokens across all Claude sessions, rescanned every 30 s.
        {
            let core = core.clone();
            let ctx = ctx.clone();
            std::thread::Builder::new()
                .name("usage scan".into())
                .spawn(move || {
                    loop {
                        let dir = core.lock().active().projects_dir();
                        let d = promptly_core::usage::scan_today(
                            &dir,
                            promptly_core::usage::now_secs(),
                        );
                        core.lock().daily = Some(d);
                        ctx.request_repaint();
                        // Every 30 s, or right away when the account changes.
                        for _ in 0..30 {
                            std::thread::sleep(Duration::from_secs(1));
                            if core.lock().active().projects_dir() != dir {
                                break;
                            }
                        }
                    }
                })
                .ok();
        }
        let ctl_path = std::env::current_exe()
            .ok()
            .and_then(|e| e.parent().map(|d| d.join("promptly-ctl")))
            .filter(|p| p.exists());
        let restore = SavedLayout::load().filter(|l| l.tabs.iter().any(|t| !t.is_empty()));
        let shortcuts = build_shortcuts(&cfg, &Default::default());
        let mut app = Self {
            font_size: cfg.font_size,
            cfg,
            cfg_error,
            core,
            tx,
            rx,
            ctx,
            panes: BTreeMap::new(),
            tabs: vec![],
            active_tab: 0,
            active: None,
            next_id: 1,
            composer: Composer::with_history(Composer::load_history()),
            composer_open: true,
            review: ReviewState::default(),
            review_open: false,
            review_full: false,
            palette: None,
            history: None,
            fanout: None,
            flows: flows::Flows::load(),
            ask: None,
            known_commands: Arc::default(),
            ai_commands: true,
            ai_output: true,
            ai_model: "sonnet".into(),
            terminal_font: crate::fonts::BUILTIN.into(),
            ligatures: true,
            theme_name: theme::DEFAULT.into(),
            appearance: Appearance::Auto,
            light_theme: theme::DEFAULT_LIGHT.into(),
            dark_theme: theme::DEFAULT.into(),
            window_appearance: None,
            key_overrides: Default::default(),
            capturing: None,
            session_budget: None,
            daily_budget: None,
            crashes: promptly_core::crash::pending_in(&promptly_core::crash::dir()),
            crash_ask_off: false,
            prompts: promptly_core::prompts::load(),
            mono_families: Arc::default(),
            add_account: None,
            accounts_checked: Instant::now(),
            settings_open: false,
            log_open: false,
            transcript_open: false,
            grid_mode: false,
            board_view: BoardView::default(),
            board_pick: None,
            usage_mode: false,
            reduce_motion: false,
            show_thinking: false,
            thinking_open: false,
            show_claude_input: false,
            update: Arc::new(Mutex::new(UpdateState::Idle)),
            recorder: crate::record::Recorder::from_env(),
            paste_review: None,
            preview: None,
            restore,
            index,
            _control: control,
            control_path,
            hooks_locked: hooks::managed_hooks_disabled(),
            ctl_path,
            toasts: Vec::new(),
            commit_sheet: None,
            bg_notices: Arc::default(),
            toast_seq: 0,
            focus_terminal: true,
            last_poll: Instant::now() - Duration::from_secs(60),
            shortcuts,
            menu: None,
            menu_picked: vec![],
            injected: vec![],
            option_as_meta: false,
            high_contrast: false,
        };
        let prefs = Prefs::load();
        app.show_thinking = prefs.show_thinking;
        app.show_claude_input = prefs.show_claude_input;
        app.thinking_open = prefs.show_thinking && prefs.thinking_open;
        app.reduce_motion = prefs.reduce_motion;
        app.option_as_meta = prefs.option_as_meta;
        app.high_contrast = prefs.high_contrast;
        app.ai_commands = prefs.ai_commands;
        app.ai_output = prefs.ai_output;
        app.ai_model = prefs.ai_model.clone();
        app.terminal_font = prefs.terminal_font.clone();
        app.ligatures = prefs.ligatures;
        app.theme_name = theme::current().name.to_string();
        (app.appearance, app.light_theme, app.dark_theme) = appearance_from(&prefs);
        app.key_overrides = prefs.keybindings.clone();
        app.session_budget = prefs.session_budget;
        app.crash_ask_off = prefs.crash_ask_off;
        if app.crash_ask_off {
            promptly_core::crash::dismiss(&std::mem::take(&mut app.crashes));
        }
        app.daily_budget = prefs.daily_budget;
        app.core.lock().budgets = crate::session::Budgets {
            session: app.session_budget,
            daily: app.daily_budget,
        };
        app.shortcuts = build_shortcuts(&app.cfg, &app.key_overrides);
        app.menu = crate::menu::MenuBar::install(&app.ctx, &app.named_shortcuts());
        {
            let known = app.known_commands.clone();
            let shell = shell_integration::user_shell(app.cfg.shell.as_deref());
            std::thread::Builder::new()
                .name("known commands".into())
                .spawn(move || *known.lock() = Arc::new(crate::ask::load_known_commands(&shell)))
                .ok();
        }
        if app.high_contrast {
            theme::apply_chrome(&app.ctx, true);
        }
        if app.ctl_path.is_none() {
            app.toast("promptly-ctl not found next to the app: running in transcript-only mode");
        }
        if let Some(l) = &app.restore {
            app.review_open = l.review_open;
            app.composer_open = l.composer_open;
        }
        app.spawn(NewSession::default());
        if app.cfg.updates.check {
            let state = app.update.clone();
            let ctx = app.ctx.clone();
            std::thread::Builder::new()
                .name("update check".into())
                .spawn(move || {
                    std::thread::sleep(Duration::from_secs(8));
                    loop {
                        check_for_update(&state, &ctx, false);
                        std::thread::sleep(Duration::from_secs(6 * 3600));
                    }
                })
                .ok();
        }
        // Open a surface on launch; used for screenshots / golden-image tests.
        match std::env::var("PROMPTLY_DEBUG_OPEN").as_deref() {
            Ok("palette") => app.run(Action::Palette),
            Ok("history") => app.run(Action::History),
            Ok("grid") => app.run(Action::ToggleGrid),
            Ok("fanout") => app.run(Action::FanOut),
            Ok("review") => app.review_open = true,
            Ok("usage") => app.run(Action::Usage),
            _ => {}
        }
        app
    }

    /// Show a notification. Up to four stack; the same text isn't repeated.
    fn toast(&mut self, msg: impl Into<String>) {
        let msg = msg.into();
        self.toasts.retain(|t| t.1 != msg);
        self.toast_seq += 1;
        self.toasts.push((self.toast_seq, msg, Instant::now()));
        if self.toasts.len() > 4 {
            self.toasts.remove(0);
        }
    }

    /// The newest notification's text (control API, tests).
    fn last_toast(&self) -> Option<String> {
        self.toasts.last().map(|t| t.1.clone())
    }

    fn font(&self) -> FontId {
        FontId::monospace(self.font_size)
    }

    fn bold_font(&self) -> FontId {
        FontId::new(self.font_size, crate::fonts::bold_family())
    }

    // ------------------------------------------------------------ sessions

    fn default_cwd(&self) -> PathBuf {
        self.active
            .and_then(|id| self.core.lock().sessions.get(&id).map(|m| m.cwd.clone()))
            .filter(|p| p.is_dir())
            .unwrap_or_else(promptly_core::paths::home)
    }

    pub fn spawn(&mut self, req: NewSession) -> Option<PaneId> {
        match self.try_spawn(req) {
            Ok(id) => Some(id),
            Err(e) => {
                self.toast(format!("Could not start session: {e}"));
                None
            }
        }
    }

    fn try_spawn(&mut self, req: NewSession) -> anyhow::Result<PaneId> {
        let id = self.next_id;
        self.next_id += 1;
        let mut cwd = req.cwd.clone().unwrap_or_else(|| self.default_cwd());
        // A folder that no longer exists (e.g. /tmp after a restart): say
        // so instead of silently starting somewhere else.
        if !cwd.is_dir() {
            let home = promptly_core::paths::home();
            self.toast(format!(
                "{} no longer exists; opened in {} instead",
                short_path(&cwd.to_string_lossy()),
                short_path(&home.to_string_lossy())
            ));
            cwd = home;
        }
        let profile = self.cfg.profile_for(&cwd).cloned();
        let mut env: HashMap<String, String> = profile
            .as_ref()
            .map(|p| p.env.clone().into_iter().collect())
            .unwrap_or_default();
        if let Some(c) = &self.control_path {
            env.insert(
                promptly_core::env::CONTROL.into(),
                c.to_string_lossy().into(),
            );
        }
        env.insert(promptly_core::env::SESSION.into(), id.to_string());
        // The account decides which config folder (and login) Claude uses.
        // Shells get it too, so `claude` typed there matches.
        let account = {
            let c = self.core.lock();
            req.account
                .as_deref()
                .and_then(|a| c.account(a))
                .unwrap_or_else(|| c.active())
                .clone()
        };
        if let Some(dir) = account.env_value() {
            env.insert(promptly_core::accounts::CONFIG_DIR_ENV.into(), dir);
        }
        // A local model: point Claude Code at it, starting Ollama if needed.
        env.extend(account.session_env());
        if let Some(a) = account.local.as_ref().and_then(|m| m.advice())
            && req.claude
        {
            self.toast(a);
        }
        if let Some(m) = account.local.as_ref().filter(|m| m.provider == "Ollama")
            && req.claude
        {
            match promptly_core::local_models::ensure_ollama(&m.base_url) {
                Ok(true) => self.toast(format!(
                    "Started Ollama for {} (context {}k)",
                    m.model,
                    promptly_core::local_models::OLLAMA_CONTEXT
                        .parse::<u32>()
                        .unwrap_or(0)
                        / 1024
                )),
                Ok(false) => {}
                Err(e) => self.toast(e),
            }
        }
        if let Some(ctl) = &self.ctl_path
            && let Some(dir) = ctl.parent()
        {
            let path = std::env::var("PATH").unwrap_or_default();
            env.insert("PATH".into(), format!("{}:{path}", dir.display()));
        }
        let shell = shell_integration::user_shell(self.cfg.shell.as_deref());
        let mut worktree = None;
        let mut link = None;

        let (kind, program, args) = if req.claude {
            let wt_name = req.worktree.clone().or_else(|| {
                profile
                    .as_ref()
                    .filter(|p| p.worktree_per_session && req.resume.is_none())
                    .map(|_| {
                        req.prompt
                            .as_deref()
                            .map(|p| sanitize::one_line(p, 40))
                            .unwrap_or_else(|| format!("session-{id}"))
                    })
            });
            if let Some(wt) = req.in_worktree.clone() {
                cwd = wt.path.clone();
                worktree = Some(wt);
            } else if let Some(name) = wt_name {
                match git::create_worktree(&cwd, &name) {
                    Ok(wt) => {
                        cwd = wt.path.clone();
                        worktree = Some(wt);
                    }
                    Err(e) => self.toast(format!(
                        "Worktree not created ({e}); using {}",
                        cwd.display()
                    )),
                }
            }
            let session_id = req.resume.clone().unwrap_or_else(util::new_uuid);
            let mut args = config::claude_args(&self.cfg, profile.as_ref());
            args.extend(req.args.iter().cloned());
            args.extend(account.session_args());
            if let Some(r) = &req.resume {
                args.extend(["--resume".into(), r.clone()]);
            } else {
                args.extend(["--session-id".into(), session_id.clone()]);
            }
            let inject =
                self.cfg.claude.inject_hooks && !self.hooks_locked && self.ctl_path.is_some();
            if inject {
                let rt = promptly_core::paths::runtime_dir()?;
                let token = util::random_token();
                let socket = rt.join(format!("s-{id}.sock"));
                let settings_path = rt.join(format!("settings-{id}.json"));
                InjectedSettings::build(
                    self.ctl_path.as_ref().unwrap(),
                    self.cfg.claude.wrap_statusline,
                )
                .write_to(&settings_path)?;
                args.extend(["--settings".into(), settings_path.to_string_lossy().into()]);
                env.insert(
                    promptly_core::env::SOCKET.into(),
                    socket.to_string_lossy().into(),
                );
                env.insert(promptly_core::env::TOKEN.into(), token.clone());
                if self.cfg.claude.wrap_statusline
                    && let Some(cmd) = hooks::user_statusline_command(&cwd, &account.dir)
                {
                    env.insert(promptly_core::env::USER_STATUSLINE.into(), cmd);
                }
                link = Some((socket, token, settings_path));
            }
            if let Some(p) = &req.prompt {
                args.push(p.clone());
            }
            // Run through the user's login shell so PATH (nvm, ~/.local/bin)
            // matches what they get in their own terminal.
            let sh_args = login_shell_exec(&shell, self.cfg.claude.binary.clone(), args);
            (PaneKind::Claude { session_id }, shell.clone(), sh_args)
        } else {
            let (program, args) =
                shell_integration::shell_command(&shell, self.cfg.shell_integration, &mut env);
            (PaneKind::Shell, program, args)
        };

        let pane = Pane::spawn(
            id,
            SpawnSpec {
                program,
                args,
                cwd: Some(cwd.clone()),
                env,
                scrollback: self.cfg.scrollback_lines,
            },
            self.tx.clone(),
            self.ctx.clone(),
        )?;
        if kind == PaneKind::Shell
            && let Some(cmd) = profile.as_ref().and_then(|p| p.startup_command.clone())
        {
            pane.write(format!("{cmd}\r").into_bytes());
        }
        let transcript = match &kind {
            PaneKind::Claude { session_id } => Some(account.transcript_path_for(&cwd, session_id)),
            PaneKind::Shell => None,
        };
        {
            let mut meta = SessionMeta::new(kind.clone(), cwd.clone());
            meta.account = account.id.clone();
            meta.worktree = worktree;
            meta.flow = req.flow;
            meta.hooks_injected = link.is_some();
            meta.transcript_path = transcript.clone();
            self.core.lock().sessions.insert(id, meta);
        }
        let claude_link = match (link, transcript) {
            (Some((socket, token, settings)), Some(t)) => Some(ClaudeLink::start(
                id,
                socket,
                token,
                settings,
                t,
                LinkCtx {
                    core: self.core.clone(),
                    tx: self.tx.clone(),
                    ctx: self.ctx.clone(),
                },
            )?),
            (None, Some(t)) => {
                // Transcript-only mode: still tail the transcript for state.
                let rt = promptly_core::paths::runtime_dir()?;
                Some(ClaudeLink::start(
                    id,
                    rt.join(format!("s-{id}.sock")),
                    util::random_token(),
                    rt.join(format!("settings-{id}.json")),
                    t,
                    LinkCtx {
                        core: self.core.clone(),
                        tx: self.tx.clone(),
                        ctx: self.ctx.clone(),
                    },
                )?)
            }
            _ => None,
        };
        self.panes.insert(
            id,
            PaneEntry {
                pane,
                view: ViewState::default(),
                _link: claude_link,
            },
        );
        match req.split {
            Some(vertical) if !self.tabs.is_empty() => {
                let t = &mut self.tabs[self.active_tab];
                t.vertical = vertical;
                t.panes.push(id);
            }
            _ => {
                self.tabs.push(Tab {
                    panes: vec![id],
                    vertical: false,
                });
                if req.flow.is_none() {
                    self.active_tab = self.tabs.len() - 1;
                }
            }
        }
        if req.flow.is_none() {
            self.focus(id);
        }
        self.refresh_branch(id);
        Ok(id)
    }

    fn focus(&mut self, id: PaneId) {
        if let Some(t) = self.tabs.iter().position(|t| t.panes.contains(&id)) {
            self.active_tab = t;
            self.active = Some(id);
            self.focus_terminal = true;
            self.grid_mode = false;
            self.usage_mode = false;
            self.flows.open = None;
        }
    }

    /// Focus a session the user picked; the account at the top follows it.
    fn open_session(&mut self, id: PaneId) {
        self.focus(id);
        let account = self
            .core
            .lock()
            .sessions
            .get(&id)
            .map(|m| m.account.clone());
        if let Some(a) = account {
            self.switch_account(&a);
        }
    }

    fn close(&mut self, id: PaneId) {
        self.panes.remove(&id);
        let meta = {
            let mut c = self.core.lock();
            c.attention.remove(id);
            c.sessions.remove(&id)
        };
        if let Some(wt) = meta.and_then(|m| m.worktree) {
            match git::is_dirty(&wt.path) {
                Some(false) => self.toast(format!(
                    "Worktree kept at {} (clean; remove it from the palette)",
                    wt.path.display()
                )),
                _ => self.toast(format!(
                    "Worktree {} has uncommitted changes and was kept",
                    wt.path.display()
                )),
            }
        }
        for t in &mut self.tabs {
            t.panes.retain(|p| *p != id);
        }
        self.tabs.retain(|t| !t.panes.is_empty());
        if self.tabs.is_empty() {
            self.active = None;
            self.active_tab = 0;
            return;
        }
        self.active_tab = self.active_tab.min(self.tabs.len() - 1);
        if self.active == Some(id) {
            self.active = self.tabs[self.active_tab].panes.last().copied();
            self.focus_terminal = true;
        }
    }

    fn refresh_branch(&self, id: PaneId) {
        let core = self.core.clone();
        let Some(cwd) = core.lock().sessions.get(&id).map(|m| m.cwd.clone()) else {
            return;
        };
        std::thread::spawn(move || {
            let b = git::current_branch(&cwd);
            if let Some(m) = core.lock().sessions.get_mut(&id) {
                m.branch = b;
            }
        });
    }

    fn ordered_panes(&self) -> Vec<PaneId> {
        self.tabs
            .iter()
            .flat_map(|t| t.panes.iter().copied())
            .collect()
    }

    fn send_prompt(&mut self, id: PaneId, text: &str) {
        self.send_message(id, text, &[]);
    }

    /// Type a message into a Claude session: each attachment as a pasted
    /// file path (Claude Code turns image paths into attached images), then
    /// the text, then Enter. Pastes are paced so the TUI sees each one.
    fn send_message(&mut self, id: PaneId, text: &str, attachments: &[PathBuf]) {
        let Some(e) = self.panes.get(&id) else { return };
        let bracketed = e
            .pane
            .term
            .lock()
            .mode()
            .contains(alacritty_terminal::term::TermMode::BRACKETED_PASTE);
        let mut chunks: Vec<Vec<u8>> = Vec::new();
        for p in attachments {
            chunks.push(sanitize::encode_paste(
                &crate::composer::escape_path(p),
                bracketed,
            ));
            chunks.push(b" ".to_vec());
        }
        if !text.trim().is_empty() {
            chunks.push(sanitize::encode_paste(text.trim_end(), bracketed));
        }
        let (tx, ctx) = (self.tx.clone(), self.ctx.clone());
        std::thread::spawn(move || {
            for c in chunks {
                let _ = tx.send(AppEvent::Input(id, c));
                ctx.request_repaint();
                std::thread::sleep(Duration::from_millis(45));
            }
            std::thread::sleep(Duration::from_millis(60));
            let _ = tx.send(AppEvent::Submit(id));
            ctx.request_repaint();
        });
        self.ctx.request_repaint_after(Duration::from_millis(80));
        if let Some(m) = self.core.lock().sessions.get_mut(&id) {
            m.tracker.acknowledge();
        }
    }

    // ------------------------------------------------------------ events

    fn process_events(&mut self) {
        while let Ok(ev) = self.rx.try_recv() {
            match ev {
                AppEvent::Term(id, ev) => self.on_term_event(id, ev),
                AppEvent::Shell(id, mark) => {
                    let mut moved = false;
                    let mut c = self.core.lock();
                    if let Some(m) = c.sessions.get_mut(&id) {
                        match mark {
                            ShellMark::Cwd(p) => {
                                moved = m.cwd != p;
                                if moved {
                                    m.cwd = p;
                                    m.change_seq += 1;
                                }
                            }
                            ShellMark::CommandExecuted => m.command_running = true,
                            ShellMark::CommandFinished(code) => {
                                m.command_running = false;
                                m.last_exit = code;
                                m.change_seq += 1;
                            }
                            ShellMark::PromptStart | ShellMark::CommandStart => {}
                        }
                    }
                    drop(c);
                    if moved {
                        self.refresh_branch(id);
                    }
                }
                AppEvent::Control(req, resp) => self.on_control(req, resp),
                AppEvent::FocusSession(id) => {
                    self.open_session(id);
                    self.ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
                }
                AppEvent::Input(id, bytes) => {
                    if let Some(e) = self.panes.get(&id) {
                        e.pane.write(bytes);
                    }
                }
                AppEvent::Submit(id) => {
                    if let Some(e) = self.panes.get(&id) {
                        e.pane.write(b"\r".as_slice());
                    }
                }
                AppEvent::FlowJob(id, epoch, result) => self.on_flow_job(&id, epoch, result),
                AppEvent::IndexRefreshed => {
                    if let Some(h) = self.history.as_mut() {
                        h.dirty = true;
                    }
                }
            }
        }
    }

    fn on_term_event(&mut self, id: PaneId, ev: alacritty_terminal::event::Event) {
        use alacritty_terminal::event::Event as E;
        let note = {
            let mut c = self.core.lock();
            let Some(m) = c.sessions.get_mut(&id) else {
                return;
            };
            match ev {
                E::Title(t) => {
                    m.title = sanitize::title(&t);
                    None
                }
                E::ResetTitle => {
                    m.title.clear();
                    None
                }
                E::Bell => {
                    let tr = m.tracker.on_bell();
                    c.apply(id, tr)
                }
                E::ClipboardStore(_, text) => {
                    match m.clipboard_allowed {
                        Some(true) => self.ctx.copy_text(text),
                        Some(false) => {}
                        None => m.pending_clipboard = Some(text),
                    }
                    None
                }
                E::ChildExit(status) => {
                    let code = status.code();
                    m.last_exit = code;
                    let tr = m.tracker.on_exit(code);
                    c.log(id, "pty", format!("child exited: {status}"));
                    c.apply(id, tr)
                }
                _ => None,
            }
        };
        if let Some((t, b)) = note {
            crate::notify::send(t, b, Some(id), self.tx.clone(), self.ctx.clone());
        }
    }

    /// Pane id from a pane number or a Claude session id.
    fn resolve_session(&self, session: &str) -> Option<PaneId> {
        session
            .parse::<PaneId>()
            .ok()
            .filter(|id| self.panes.contains_key(id))
            .or_else(|| {
                self.core
                    .lock()
                    .sessions
                    .iter()
                    .find_map(|(id, m)| match &m.kind {
                        PaneKind::Claude { session_id } if session_id == session => Some(*id),
                        _ => None,
                    })
            })
    }

    fn on_control(&mut self, req: ControlRequest, resp: promptly_core::ipc::Responder) {
        use serde_json::json;
        match req {
            ControlRequest::NewSession {
                cwd,
                claude,
                worktree,
                prompt,
            } => {
                let id = self.spawn(NewSession {
                    cwd,
                    claude,
                    worktree,
                    prompt,
                    ..Default::default()
                });
                resp.reply(match id {
                    Some(id) => json!({"ok": true, "session": id}),
                    None => json!({"ok": false, "error": self.last_toast()}),
                });
            }
            ControlRequest::Notify { title, body } => {
                crate::notify::send(
                    sanitize::one_line(&title, 80),
                    sanitize::one_line(&body, 300),
                    None,
                    self.tx.clone(),
                    self.ctx.clone(),
                );
                resp.reply(json!({"ok": true}));
            }
            ControlRequest::Action { name } => match ACTIONS.iter().find(|a| a.1 == name) {
                Some((a, ..)) => {
                    self.run(*a);
                    resp.reply(json!({"ok": true}));
                }
                None => {
                    let names: Vec<_> = ACTIONS.iter().map(|a| a.1).collect();
                    resp.reply(json!({"ok": false, "error": "unknown action", "actions": names}));
                }
            },
            ControlRequest::ListSessions => {
                let c = self.core.lock();
                let list: Vec<_> = c
                    .sessions
                    .iter()
                    .map(|(id, m)| {
                        json!({
                            "session": id,
                            "kind": if m.is_claude() { "claude" } else { "shell" },
                            "claude_session_id": match &m.kind { PaneKind::Claude { session_id } => Some(session_id.clone()), _ => None },
                            "state": m.state().label(),
                            "cwd": m.cwd,
                            "branch": m.branch,
                            "title": m.display_name(),
                            "cost_usd": m.status.cost_usd,
                            "context_percent": m.context_percent(),
                        })
                    })
                    .collect();
                resp.reply(json!({"ok": true, "sessions": list}));
            }
            ControlRequest::Type { session, text } => match self.resolve_session(&session) {
                Some(id) => {
                    if let Some(e) = self.panes.get(&id) {
                        e.pane.write(text.into_bytes());
                    }
                    resp.reply(json!({"ok": true}));
                }
                None => resp.reply(json!({"ok": false, "error": "no such session"})),
            },
            ControlRequest::Focus { session } => {
                let target = session
                    .parse::<PaneId>()
                    .ok()
                    .filter(|id| self.panes.contains_key(id))
                    .or_else(|| {
                        self.core
                            .lock()
                            .sessions
                            .iter()
                            .find_map(|(id, m)| match &m.kind {
                                PaneKind::Claude { session_id } if *session_id == session => {
                                    Some(*id)
                                }
                                _ => None,
                            })
                    });
                match target {
                    Some(id) => {
                        self.focus(id);
                        self.ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
                        resp.reply(json!({"ok": true}));
                    }
                    None => resp.reply(json!({"ok": false, "error": "no such session"})),
                }
            }
        }
    }

    // ------------------------------------------------------------ actions

    fn run(&mut self, a: Action) {
        match a {
            Action::Palette => {
                self.palette = Some(Palette {
                    query: String::new(),
                    sel: 0,
                })
            }
            Action::NewClaude => {
                self.spawn(NewSession {
                    claude: true,
                    ..Default::default()
                });
            }
            Action::NewClaudeWorktree => {
                let name = format!("session-{}", self.next_id);
                self.spawn(NewSession {
                    claude: true,
                    worktree: Some(name),
                    ..Default::default()
                });
            }
            Action::NewShell => {
                self.spawn(NewSession::default());
            }
            Action::SplitRight => {
                self.spawn(NewSession {
                    split: Some(false),
                    ..Default::default()
                });
            }
            Action::SplitDown => {
                self.spawn(NewSession {
                    split: Some(true),
                    ..Default::default()
                });
            }
            Action::ClosePane => {
                if let Some(id) = self.active {
                    self.close(id);
                }
            }
            Action::NextAttention => {
                let next = self
                    .core
                    .lock()
                    .attention
                    .ranked()
                    .first()
                    .map(|i| (i.session, i.state));
                let flow = self.flows.waiting().next().map(|f| f.id.clone());
                match (next, flow) {
                    // Work held up on an answer first, then flows, then news.
                    (Some((id, st)), flow)
                        if flow.is_none()
                            || st.urgency() >= SessionState::WaitingInput.urgency() =>
                    {
                        self.open_session(id)
                    }
                    (_, Some(id)) => self.show_flow(&id),
                    _ => self.toast("No session needs you"),
                }
            }
            Action::ToggleReview => {
                self.review_open = !self.review_open;
                self.review_full = false;
            }
            Action::ToggleThinking => {
                if self.show_thinking {
                    self.thinking_open = !self.thinking_open;
                    self.save_prefs();
                } else {
                    self.toast("Turn on “Show Claude's thinking” in Settings first");
                }
            }
            Action::ReviewFull => {
                self.review_open = true;
                self.review_full = !self.review_full;
                self.grid_mode = false;
                self.usage_mode = false;
                self.flows.open = None;
            }
            Action::ToggleComposer => {
                self.composer_open = !self.composer_open;
                self.composer.focus_requested = self.composer_open;
                self.focus_terminal = !self.composer_open;
            }
            Action::ToggleGrid => {
                self.grid_mode = !self.grid_mode;
                self.usage_mode = false;
                self.flows.open = None;
            }
            Action::History => {
                self.history = Some(HistoryPicker {
                    query: String::new(),
                    results: vec![],
                    sel: 0,
                    dirty: true,
                })
            }
            Action::NewFlow => self.open_flow_sheet(),
            Action::FanOut => {
                self.fanout = Some(FanOut {
                    tasks: String::new(),
                    cwd: self.default_cwd().to_string_lossy().into(),
                    worktrees: true,
                })
            }
            Action::Search => {
                if let Some(e) = self.active.and_then(|id| self.panes.get_mut(&id)) {
                    e.view.search = Some(SearchState::new());
                }
            }
            Action::Settings => self.settings_open = !self.settings_open,
            Action::EventLog => self.log_open = !self.log_open,
            Action::CopyDiagnostics => {
                let d = self.diagnostics();
                self.ctx.copy_text(d);
                self.toast("Diagnostics copied (secrets redacted)");
            }
            Action::NextPane | Action::PrevPane => {
                let order = self.ordered_panes();
                if let (Some(cur), false) = (self.active, order.is_empty()) {
                    let i = order.iter().position(|p| *p == cur).unwrap_or(0);
                    let n = order.len();
                    let j = if a == Action::NextPane {
                        (i + 1) % n
                    } else {
                        (i + n - 1) % n
                    };
                    self.open_session(order[j]);
                }
            }
            Action::FontUp => self.font_size = (self.font_size + 1.0).min(32.0),
            Action::FontDown => self.font_size = (self.font_size - 1.0).max(8.0),
            Action::ReloadConfig => {
                let (cfg, err) = Config::load();
                self.shortcuts = build_shortcuts(&cfg, &self.key_overrides);
                self.sync_menu_shortcuts();
                self.font_size = cfg.font_size;
                self.cfg = cfg;
                self.cfg_error = err;
                self.toast("Config reloaded");
            }
            Action::RemoveWorktree => {
                let wt = self.active.and_then(|id| {
                    self.core
                        .lock()
                        .sessions
                        .get(&id)
                        .and_then(|m| m.worktree.clone())
                });
                match wt {
                    None => self.toast("This session has no worktree"),
                    Some(wt) if self.flows.store.using(&wt.path).is_some() => {
                        self.toast("A flow is using this worktree. Stop the flow first.")
                    }
                    Some(wt) => match git::remove_worktree(&wt) {
                        Ok(()) => {
                            self.toast(format!("Removed worktree; branch {} kept", wt.branch));
                            if let Some(id) = self.active {
                                self.close(id);
                            }
                        }
                        Err(e) => self.toast(e),
                    },
                }
            }
            Action::TranscriptView => self.transcript_open = !self.transcript_open,
            Action::CheckUpdates => {
                let (state, ctx) = (self.update.clone(), self.ctx.clone());
                std::thread::spawn(move || check_for_update(&state, &ctx, true));
            }
            Action::InstallUpdate => {
                let release = match &*self.update.lock() {
                    UpdateState::Available(r) => Some(r.clone()),
                    _ => None,
                };
                match release {
                    Some(r) => {
                        let (state, ctx) = (self.update.clone(), self.ctx.clone());
                        std::thread::spawn(move || install_update(&state, &ctx, r));
                    }
                    None => self.toast("No update to install. Use “Check for updates” first."),
                }
            }
            Action::Usage => {
                self.usage_mode = !self.usage_mode;
                self.grid_mode = false;
                self.flows.open = None;
            }
            Action::SwitchAccount => {
                let next = {
                    let c = self.core.lock();
                    let i = c
                        .accounts
                        .iter()
                        .position(|a| a.id == c.active_account)
                        .unwrap_or(0);
                    c.accounts[(i + 1) % c.accounts.len()].id.clone()
                };
                self.switch_account(&next);
            }
            Action::Export => {
                if let Some(id) = self.active {
                    match self.export_session(id) {
                        Ok(path) => {
                            reveal_in_finder(&path);
                            self.toast(format!("Saved {}", short_path(&path.to_string_lossy())));
                        }
                        Err(e) => self.toast(format!("Couldn't export: {e}")),
                    }
                }
            }
            Action::AddAccount => self.add_account = Some(String::new()),
            Action::AskCommand => {
                self.composer_open = true;
                if !self.composer.text.trim_start().starts_with('#') {
                    self.composer.text = format!("# {}", self.composer.text.trim_start());
                }
                self.composer.focus_requested = true;
            }
        }
    }

    fn diagnostics(&self) -> String {
        let c = self.core.lock();
        let mut s = format!(
            "Promptly {}\nos: {} {}\nclaude: {}\nhooks: {}\n\nsessions:\n",
            env!("CARGO_PKG_VERSION"),
            std::env::consts::OS,
            std::env::consts::ARCH,
            util::run_stdout(std::process::Command::new(&self.cfg.claude.binary).arg("--version"))
                .unwrap_or_else(|| "not found".into()),
            if self.hooks_locked {
                "locked by managed settings"
            } else if self.cfg.claude.inject_hooks {
                "injected"
            } else {
                "disabled"
            },
        );
        for (id, m) in &c.sessions {
            s.push_str(&format!(
                "  #{id} {} state={} hooks_seen={} signal={:?}\n",
                if m.is_claude() { "claude" } else { "shell" },
                m.state().label(),
                m.tracker.hooks_seen(),
                m.tracker.last_signal
            ));
        }
        s.push_str("\nrecent events:\n");
        for e in c.log.iter().rev().take(200).rev() {
            s.push_str(&format!(
                "  #{} {} {}\n",
                e.pane,
                e.kind,
                sanitize::redact_secrets(&e.summary)
            ));
        }
        s
    }

    fn save_layout(&self) {
        let c = self.core.lock();
        let tabs = self
            .tabs
            .iter()
            .map(|t| {
                t.panes
                    .iter()
                    .filter_map(|id| c.sessions.get(id))
                    .filter(|m| m.state() != SessionState::Exited)
                    .map(|m| SavedPane {
                        kind: m.kind.clone(),
                        account: Some(m.account.clone()),
                        cwd: m.cwd.clone(),
                        title: m.title.clone(),
                        worktree: m
                            .worktree
                            .as_ref()
                            .map(|w| (w.path.clone(), w.branch.clone(), w.repo.clone())),
                    })
                    .collect()
            })
            .collect();
        SavedLayout {
            tabs,
            review_open: self.review_open,
            composer_open: self.composer_open,
        }
        .save();
    }

    fn restore_layout(&mut self, layout: SavedLayout) {
        let first_blank = self.panes.len() == 1 && self.active.is_some();
        let blank = if first_blank { self.active } else { None };
        for tab in layout.tabs {
            for (i, p) in tab.into_iter().enumerate() {
                if !p.cwd.is_dir() {
                    continue;
                }
                let split = if i == 0 { None } else { Some(false) };
                let req = match p.kind {
                    PaneKind::Claude { session_id } => NewSession {
                        cwd: Some(p.cwd),
                        claude: true,
                        args: self.args_for_session(&session_id),
                        resume: Some(session_id),
                        split,
                        account: p.account,
                        ..Default::default()
                    },
                    PaneKind::Shell => NewSession {
                        cwd: Some(p.cwd),
                        split,
                        account: p.account,
                        ..Default::default()
                    },
                };
                let id = self.spawn(req);
                if let (Some(id), Some((path, branch, repo))) = (id, p.worktree)
                    && let Some(m) = self.core.lock().sessions.get_mut(&id)
                {
                    m.worktree = Some(git::Worktree { path, branch, repo });
                }
            }
        }
        if let Some(b) = blank {
            self.close(b);
        }
    }

    // ------------------------------------------------------------ UI

    fn handle_shortcuts(&mut self, ctx: &egui::Context) {
        // Settings is waiting for a new shortcut: keys go there, not here.
        if self.capturing.is_some() {
            return;
        }
        let mut fired = vec![];
        ctx.input_mut(|i| {
            for (a, sc) in &self.shortcuts {
                if i.consume_shortcut(sc) {
                    fired.push(*a);
                }
            }
        });
        for a in fired {
            self.run(a);
        }
    }

    /// Show the theme for the current appearance (macOS's Light or Dark mode
    /// when Auto), and keep the window's title bar in the same mode.
    fn follow_appearance(&mut self, ctx: &egui::Context) {
        // A slot naming a removed theme goes back to its default.
        if !theme::find(&self.light_theme).is_some_and(|t| t.light) {
            self.light_theme = theme::DEFAULT_LIGHT.into();
        }
        if !theme::find(&self.dark_theme).is_some_and(|t| !t.light) {
            self.dark_theme = theme::DEFAULT.into();
        }
        let light = match self.appearance {
            Appearance::Light => true,
            Appearance::Dark => false,
            Appearance::Auto => ctx.system_theme() == Some(egui::Theme::Light),
        };
        let want = if light {
            &self.light_theme
        } else {
            &self.dark_theme
        };
        if theme::current().name != want {
            theme::set(want);
            self.theme_name = want.clone();
            theme::apply_chrome(ctx, self.high_contrast);
        }
        if self.window_appearance != Some(self.appearance) {
            self.window_appearance = Some(self.appearance);
            ctx.send_viewport_cmd(egui::ViewportCommand::SetTheme(match self.appearance {
                Appearance::Auto => egui::SystemTheme::SystemDefault,
                Appearance::Light => egui::SystemTheme::Light,
                Appearance::Dark => egui::SystemTheme::Dark,
            }));
        }
    }

    /// Shortcuts by action name, for the menu bar.
    fn named_shortcuts(&self) -> Vec<(&'static str, KeyboardShortcut)> {
        self.shortcuts
            .iter()
            .filter_map(|(a, sc)| {
                ACTIONS
                    .iter()
                    .find(|(x, ..)| x == a)
                    .map(|(_, name, ..)| (*name, *sc))
            })
            .collect()
    }

    fn sync_menu_shortcuts(&self) {
        if let Some(m) = &self.menu {
            m.set_shortcuts(&self.named_shortcuts());
        }
    }

    /// Run what was picked in the menu bar, and keep its items current:
    /// Show/Hide titles, and disabled while a sheet is up or Settings is
    /// recording a shortcut (so those keys reach the window).
    fn menu_frame(&mut self, overlay_open: bool) {
        for p in std::mem::take(&mut self.menu_picked) {
            match p {
                crate::menu::Picked::Action(name) => {
                    if let Some((a, ..)) = ACTIONS.iter().find(|(_, n, ..)| *n == name) {
                        self.run(*a);
                    }
                }
                crate::menu::Picked::Command(id) => match id.as_str() {
                    "help.docs" => open_external(HELP_URL),
                    "help.issue" => open_external(ISSUES_URL),
                    "help.shortcuts" => {
                        self.settings_open = true;
                        self.ctx.data_mut(|d| {
                            d.insert_temp(egui::Id::new("settings-tab"), SHORTCUTS_TAB)
                        });
                    }
                    _ => {}
                },
                // Replayed as input in `raw_input_hook`.
                crate::menu::Picked::Edit(_) => {}
            }
        }
        let show = |on: bool, what: &str| format!("{} {what}", if on { "Hide" } else { "Show" });
        let labels = [
            ("toggle_review", show(self.review_open, "Review Pane")),
            ("toggle_composer", show(self.composer_open, "Composer")),
            (
                "toggle_thinking",
                show(self.thinking_open, "Claude's Thinking"),
            ),
            ("toggle_grid", show(self.grid_mode, "All Sessions")),
            ("usage", show(self.usage_mode, "Usage")),
        ];
        let capturing = self.capturing.is_some();
        if let Some(m) = &mut self.menu {
            for (name, label) in &labels {
                m.set_label(name, label);
            }
            m.set_enabled(!overlay_open && !capturing, !capturing);
        }
    }

    /// Formatted shortcut for an action, e.g. "⌘N".
    fn sc(&self, a: Action) -> Option<String> {
        self.shortcuts
            .iter()
            .find(|(x, _)| *x == a)
            .map(|(_, s)| self.ctx.format_shortcut(s))
    }

    /// Claude's permission prompt, if one is on this session's screen.
    fn permission_prompt(&self, id: PaneId) -> Option<promptly_core::permission::Prompt> {
        let e = self.panes.get(&id)?;
        promptly_core::permission::parse(&term_view::screen_text(&e.pane, 80).join("\n"))
    }

    /// Press the choice the user clicked, after checking the prompt is still
    /// on screen (Promptly never answers on its own).
    fn answer_permission(&mut self, id: PaneId, choice: u8) {
        let Some(keys) = self.permission_prompt(id).and_then(|p| p.keys_for(choice)) else {
            self.toast("That permission prompt is no longer open");
            return;
        };
        if let Some(e) = self.panes.get(&id) {
            e.pane.write(keys);
        }
    }

    /// Write a session's conversation and changes as Markdown in Downloads.
    fn export_session(&self, id: PaneId) -> Result<PathBuf, String> {
        let (title, cwd, branch, model, account, transcript, base, live) = {
            let c = self.core.lock();
            let m = c.sessions.get(&id).ok_or("No session")?;
            if !m.is_claude() {
                return Err("only Claude sessions have a conversation".into());
            }
            (
                m.display_name(),
                m.cwd.clone(),
                m.branch.clone(),
                m.status.model.clone(),
                c.account_tag(&m.account),
                m.transcript_path.clone(),
                m.baselines.clone(),
                m.steps.iter().cloned().collect::<Vec<_>>(),
            )
        };
        let mut changes = promptly_core::session_changes::diff(&cwd, &base)
            .map(|d| d.files)
            .unwrap_or_default();
        if changes.is_empty() {
            changes = promptly_core::git::working_diff(&cwd).unwrap_or_default();
        }
        // The transcript file, or what Promptly has seen live when the file
        // isn't written yet (or the live view has more).
        let file = transcript
            .map(|t| promptly_core::export::read_steps(&t))
            .unwrap_or_default();
        let steps = if live.len() > file.len() { live } else { file };
        if steps.is_empty() {
            return Err("nothing to export yet".into());
        }
        let md = promptly_core::export::markdown(
            &promptly_core::export::Meta {
                title: &title,
                folder: &short_path(&cwd.to_string_lossy()),
                branch: branch.as_deref(),
                model: model.as_deref(),
                account: account.as_deref(),
            },
            &steps,
            &changes,
        );
        let dir = promptly_core::paths::home().join("Downloads");
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let path = dir.join(promptly_core::export::file_name(
            &title,
            &chrono::Local::now().format("%Y-%m-%d-%H%M").to_string(),
        ));
        std::fs::write(&path, md).map_err(|e| e.to_string())?;
        Ok(path)
    }

    /// Settings > Claude Code: the account's permission rules (editable),
    /// MCP servers and skills.
    fn claude_code_section(&mut self, ui: &mut egui::Ui) {
        use promptly_core::claude_settings as cs;
        use theme::tokens as t;
        let (dir, label, home_json) = {
            let c = self.core.lock();
            let a = self
                .active
                .and_then(|id| c.sessions.get(&id))
                .and_then(|m| c.account(&m.account))
                .unwrap_or_else(|| c.active());
            (
                a.dir.clone(),
                a.label(),
                a.identity_file(&promptly_core::paths::home()),
            )
        };
        let path = cs::settings_path(&dir);
        let mut rules = cs::read_rules(&path);
        ui.label(
            RichText::new(format!("{label} · {}", short_path(&path.to_string_lossy())))
                .size(12.0)
                .color(t::TEXT_3()),
        );
        ui.add_space(10.0);
        let mut changed = false;
        for (title, list) in [
            ("Allowed without asking", &mut rules.allow),
            ("Always ask", &mut rules.ask),
            ("Never allowed", &mut rules.deny),
        ] {
            let mut remove = None;
            kit::settings_group(ui, Some(title), |ui| {
                if list.is_empty() {
                    ui.add_space(8.0);
                    ui.label(RichText::new("None").size(12.0).color(t::TEXT_3()));
                    ui.add_space(8.0);
                }
                for (i, rule) in list.iter().enumerate() {
                    let warn = cs::rule_warning(rule).unwrap_or_default();
                    kit::setting_row(ui, i == 0, rule, &warn, |ui| {
                        if kit::icon_button(ui, Icon::Close, "Remove rule", false).clicked() {
                            remove = Some(i);
                        }
                    });
                }
            });
            if let Some(i) = remove {
                list.remove(i);
                changed = true;
            }
        }
        let form_id = egui::Id::new("rule-form");
        let (mut text, mut which): (String, usize) =
            ui.data(|d| d.get_temp(form_id)).unwrap_or_default();
        ui.horizontal(|ui| {
            ui.add(
                egui::TextEdit::singleline(&mut text)
                    .hint_text("Bash(npm test:*)  or  Read  or  Edit(src/**)")
                    .desired_width((ui.available_width() - 260.0).max(160.0))
                    .font(FontId::monospace(12.5)),
            );
            for (i, l) in ["Allow", "Ask", "Deny"].iter().enumerate() {
                if ui.selectable_label(which == i, *l).clicked() {
                    which = i;
                }
            }
            if kit::secondary_button(ui, Some(Icon::Plus), "Add rule").clicked()
                && !text.trim().is_empty()
            {
                let list = match which {
                    1 => &mut rules.ask,
                    2 => &mut rules.deny,
                    _ => &mut rules.allow,
                };
                if !list.iter().any(|r| r == text.trim()) {
                    list.push(text.trim().to_string());
                    changed = true;
                }
                text.clear();
            }
        });
        ui.data_mut(|d| d.insert_temp(form_id, (text, which)));
        if changed {
            match cs::write_rules(&path, &rules) {
                Ok(()) => self.toast("Saved. New Claude sessions use these rules."),
                Err(e) => self.toast(format!("Couldn't save: {e}")),
            }
        }
        ui.add_space(14.0);
        let servers = cs::mcp_servers(&home_json, &path);
        kit::settings_group(ui, Some("MCP servers"), |ui| {
            if servers.is_empty() {
                ui.add_space(8.0);
                ui.label(
                    RichText::new("None configured")
                        .size(12.0)
                        .color(t::TEXT_3()),
                );
                ui.add_space(8.0);
            }
            for (i, (name, how)) in servers.iter().enumerate() {
                kit::setting_row(ui, i == 0, name, how, |_| {});
            }
        });
        let skills: Vec<_> = promptly_core::commands::discover(&promptly_core::paths::home(), &dir)
            .into_iter()
            .filter(|i| i.source != promptly_core::commands::Source::BuiltIn)
            .collect();
        kit::settings_group(
            ui,
            Some(&format!("Commands and skills ({})", skills.len())),
            |ui| {
                if skills.is_empty() {
                    ui.add_space(8.0);
                    ui.label(RichText::new("None").size(12.0).color(t::TEXT_3()));
                    ui.add_space(8.0);
                }
                for (i, it) in skills.iter().take(60).enumerate() {
                    kit::setting_row(
                        ui,
                        i == 0,
                        &format!("/{}", it.name),
                        &it.description,
                        |_| {},
                    );
                }
            },
        );
    }

    /// Settings > Prompts: saved prompts with {{variables}}.
    fn prompts_section(&mut self, ui: &mut egui::Ui) {
        use promptly_core::prompts::{self as pr, SavedPrompt};
        use theme::tokens as t;
        let project = self.active.and_then(|id| {
            let c = self.core.lock();
            c.sessions
                .get(&id)
                .map(|m| promptly_core::git::repo_root(&m.cwd).unwrap_or_else(|| m.cwd.clone()))
        });
        let form_id = egui::Id::new("prompt-form");
        // (index being edited or usize::MAX for a new one, name, body, this project only)
        let mut form: (usize, String, String, bool) = ui.data(|d| d.get_temp(form_id)).unwrap_or((
            usize::MAX,
            String::new(),
            String::new(),
            false,
        ));
        let mut changed = false;
        let mut delete = None;
        kit::settings_group(ui, Some("Saved prompts"), |ui| {
            if self.prompts.is_empty() {
                ui.add_space(8.0);
                ui.label(
                    RichText::new(
                        "None yet. Add one below; use {{name}} for blanks you fill in each time.",
                    )
                    .size(12.0)
                    .color(t::TEXT_3()),
                );
                ui.add_space(8.0);
            }
            for (i, p) in self.prompts.iter().enumerate() {
                let scope = match &p.project {
                    Some(r) => format!("Only in {}", short_path(&r.to_string_lossy())),
                    None => "Every project".into(),
                };
                let vars = pr::variables(&p.body);
                let detail = if vars.is_empty() {
                    scope
                } else {
                    format!("{scope} · asks for {}", vars.join(", "))
                };
                kit::setting_row(ui, i == 0, &p.name, &detail, |ui| {
                    if kit::icon_button(ui, Icon::Close, "Delete", false).clicked() {
                        delete = Some(i);
                    }
                    if kit::secondary_button(ui, None, "Edit").clicked() {
                        form = (i, p.name.clone(), p.body.clone(), p.project.is_some());
                    }
                });
            }
        });
        if let Some(i) = delete {
            self.prompts.remove(i);
            changed = true;
        }
        ui.label(
            RichText::new(if form.0 == usize::MAX {
                "New prompt"
            } else {
                "Edit prompt"
            })
            .size(12.0)
            .strong()
            .color(t::TEXT_2()),
        );
        ui.add_space(4.0);
        ui.add(
            egui::TextEdit::singleline(&mut form.1)
                .hint_text("Name")
                .desired_width(f32::INFINITY),
        );
        ui.add_space(4.0);
        ui.add(
            egui::TextEdit::multiline(&mut form.2)
                .hint_text("Review {{file}} for security issues and suggest fixes.")
                .desired_rows(4)
                .desired_width(f32::INFINITY),
        );
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            if let Some(p) = &project {
                let name = p
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                ui.checkbox(&mut form.3, format!("Only in {name}"))
                    .on_hover_text(short_path(&p.to_string_lossy()));
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let ok = !form.1.trim().is_empty() && !form.2.trim().is_empty();
                ui.add_enabled_ui(ok, |ui| {
                    if kit::secondary_button(ui, Some(Icon::Check), "Save prompt").clicked() {
                        let sp = SavedPrompt {
                            name: form.1.trim().to_string(),
                            body: form.2.clone(),
                            project: if form.3 { project.clone() } else { None },
                        };
                        if form.0 < self.prompts.len() {
                            self.prompts[form.0] = sp;
                        } else {
                            self.prompts.push(sp);
                        }
                        form = (usize::MAX, String::new(), String::new(), false);
                        changed = true;
                    }
                });
            });
        });
        ui.data_mut(|d| d.insert_temp(form_id, form));
        if changed && let Err(e) = pr::save(&self.prompts) {
            self.toast(format!("Couldn't save prompts: {e}"));
        }
    }

    /// Push in the background; the result arrives as a notification.
    fn git_push(&mut self, root: PathBuf) {
        let (notices, ctx) = (self.bg_notices.clone(), self.ctx.clone());
        self.toast("Pushing…");
        std::thread::spawn(move || {
            let msg = match promptly_core::git::push(&root) {
                Ok(branch) => format!("Pushed {branch}"),
                Err(e) => format!("Push failed: {}", e.lines().last().unwrap_or(&e)),
            };
            notices.lock().push(msg);
            ctx.request_repaint();
        });
    }

    /// How to run `claude -p` for the active session (its account and model).
    fn claude_launch(&self, cwd: PathBuf) -> crate::ask::Launch {
        let c = self.core.lock();
        let acct = self
            .active
            .and_then(|id| c.sessions.get(&id))
            .and_then(|m| c.account(&m.account))
            .unwrap_or_else(|| c.active());
        crate::ask::Launch {
            shell: shell_integration::user_shell(self.cfg.shell.as_deref()),
            binary: self.cfg.claude.binary.clone(),
            model: acct
                .local
                .as_ref()
                .map(|l| l.model.clone())
                .unwrap_or_else(|| self.ai_model.clone()),
            cwd,
            config_dir: acct.env_value(),
            env: acct.session_env(),
        }
    }

    /// Commit sheet: message (or "Write with Claude"), then Commit or
    /// Commit & push.
    fn commit_sheet_ui(&mut self, ctx: &egui::Context) {
        use theme::tokens as t;
        let Some(mut sheet) = self.commit_sheet.take() else {
            return;
        };
        // A drafted message arrived.
        if let Some(slot) = sheet.writing.clone()
            && let Some(r) = slot.lock().take()
        {
            sheet.writing = None;
            match r {
                Ok(m) => sheet.message = m,
                Err(e) => self.toast(format!("Couldn't write a message: {e}")),
            }
        }
        let mut close = false;
        let mut commit = false;
        let mut write = false;
        let modal = egui::Modal::new(egui::Id::new("commit-sheet"))
            .frame(kit::floating_frame().inner_margin(egui::Margin::same(20)))
            .show(ctx, |ui| {
                ui.set_width(560.0);
                ui.label(
                    RichText::new("Commit all changes")
                        .size(16.0)
                        .strong()
                        .color(t::TEXT()),
                );
                ui.label(
                    RichText::new(short_path(&sheet.root.to_string_lossy()))
                        .monospace()
                        .size(11.5)
                        .color(t::TEXT_3()),
                );
                ui.add_space(10.0);
                ui.add(
                    egui::TextEdit::multiline(&mut sheet.message)
                        .hint_text("Commit message")
                        .desired_rows(6)
                        .desired_width(f32::INFINITY)
                        .font(FontId::monospace(13.0)),
                );
                ui.add_space(10.0);
                ui.horizontal(|ui| {
                    if sheet.writing.is_some() {
                        ui.add(egui::Spinner::new().size(14.0));
                        ui.label(
                            RichText::new("Claude is writing…")
                                .size(12.0)
                                .color(t::TEXT_2()),
                        );
                        ctx.request_repaint_after(Duration::from_millis(200));
                    } else if kit::secondary_button(ui, Some(Icon::Sparkle), "Write with Claude")
                        .clicked()
                    {
                        write = true;
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let ok = !sheet.message.trim().is_empty();
                        ui.add_enabled_ui(ok, |ui| {
                            if kit::primary_button(
                                ui,
                                Some(Icon::Commit),
                                "Commit & push",
                                None,
                                false,
                            )
                            .clicked()
                            {
                                commit = true;
                                sheet.push = true;
                            }
                            if kit::secondary_button(ui, None, "Commit").clicked() {
                                commit = true;
                            }
                        });
                        if kit::secondary_button(ui, None, "Cancel").clicked() {
                            close = true;
                        }
                    });
                });
            });
        if modal.should_close() {
            close = true;
        }
        if write {
            let slot = Arc::new(Mutex::new(None));
            sheet.writing = Some(slot.clone());
            let launch = self.claude_launch(sheet.root.clone());
            let diff = promptly_core::git::pending_diff_text(&sheet.root, 30_000);
            let ctx = self.ctx.clone();
            std::thread::spawn(move || {
                let system = "You write git commit messages. Reply with only the message: a subject line of at most 72 characters in the imperative mood, then a blank line and a few short bullet points if the change needs them. No code fences.";
                let r = crate::ask::claude_text(
                    &launch,
                    system,
                    &format!("Write the commit message for these changes:\n\n{diff}"),
                );
                *slot.lock() = Some(r);
                ctx.request_repaint();
            });
        }
        if commit {
            match promptly_core::git::commit_all(&sheet.root, &sheet.message) {
                Ok(sha) => {
                    self.toast(format!("Committed {sha}"));
                    self.review.reload_soon();
                    if sheet.push {
                        self.git_push(sheet.root.clone());
                    }
                }
                Err(e) => {
                    self.toast(format!("Commit failed: {e}"));
                    self.commit_sheet = Some(sheet);
                }
            }
            return;
        }
        if !close {
            self.commit_sheet = Some(sheet);
        }
    }

    /// Ask Claude to turn `request` into a command for shell pane `id`.
    fn start_ask(&mut self, id: PaneId, request: String) {
        static OS: std::sync::OnceLock<String> = std::sync::OnceLock::new();
        let os = OS
            .get_or_init(promptly_core::nl_command::os_description)
            .clone();
        let shell = shell_integration::user_shell(self.cfg.shell.as_deref());
        let known = self.known_commands.lock().clone();
        // A follow-up refines the suggestion on screen.
        let previous = self
            .ask
            .as_ref()
            .filter(|a| a.pane == id)
            .and_then(|a| a.ready().map(|s| (a.request.clone(), s.command)));
        let recent_output = if self.ai_output {
            self.panes
                .get(&id)
                .map(|e| term_view::screen_text(&e.pane, 30))
                .unwrap_or_default()
        } else {
            vec![]
        };
        let (cwd, config_dir, acct_env, local_model) = {
            let c = self.core.lock();
            let m = c.sessions.get(&id);
            let cwd = m
                .map(|m| m.cwd.clone())
                .unwrap_or_else(|| self.default_cwd());
            let acct = m
                .and_then(|m| c.account(&m.account))
                .unwrap_or_else(|| c.active());
            (
                cwd,
                acct.env_value(),
                acct.session_env(),
                acct.local.as_ref().map(|l| l.model.clone()),
            )
        };
        let context = promptly_core::nl_command::ShellContext {
            os,
            shell: Path::new(&shell)
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default(),
            cwd: cwd.to_string_lossy().into_owned(),
            package_managers: promptly_core::nl_command::package_managers(&known),
            recent_output,
            previous,
        };
        self.ask = Some(crate::ask::Ask::start(
            id,
            request,
            context,
            crate::ask::Launch {
                shell,
                binary: self.cfg.claude.binary.clone(),
                model: local_model.unwrap_or_else(|| self.ai_model.clone()),
                cwd,
                config_dir,
                env: acct_env,
            },
            self.ctx.clone(),
        ));
        self.composer.focus_requested = true;
    }

    /// Suggestion card above the composer, plus its keys: Enter runs,
    /// Tab edits, Esc dismisses (while the composer is empty and focused).
    fn ask_card(&mut self, ui: &mut egui::Ui) {
        use crate::ask::CardAction;
        let Some(ask) = self.ask.as_ref().filter(|a| Some(a.pane) == self.active) else {
            return;
        };
        let mut act = crate::ask::card(ui, ask);
        ui.add_space(8.0);
        let composer_focused = ui.memory(|m| m.has_focus(crate::composer::edit_id()));
        if act.is_none() && composer_focused && self.composer.text.trim().is_empty() {
            let ready = ask.ready();
            ui.input_mut(|i| {
                if i.consume_key(Modifiers::NONE, Key::Escape) {
                    act = Some(CardAction::Dismiss);
                } else if let Some(s) = &ready {
                    if s.risk != promptly_core::nl_command::Risk::Danger
                        && i.consume_key(Modifiers::NONE, Key::Enter)
                    {
                        act = Some(CardAction::Run(s.command.clone()));
                    } else if i.consume_key(Modifiers::NONE, Key::Tab) {
                        act = Some(CardAction::Edit(s.command.clone()));
                    }
                }
            });
        }
        match act {
            Some(CardAction::Run(cmd)) => {
                let pane = ask.pane;
                self.ask = None;
                self.send_message(pane, &cmd, &[]);
                self.composer.focus_requested = true;
            }
            Some(CardAction::Edit(cmd)) => {
                self.ask = None;
                self.composer.set_command(cmd);
            }
            Some(CardAction::Copy(cmd)) => {
                ui.ctx().copy_text(cmd);
                self.toast("Command copied");
            }
            Some(CardAction::Retry) => {
                let (pane, request) = (ask.pane, ask.request.clone());
                self.ask = None;
                self.start_ask(pane, request);
            }
            Some(CardAction::Dismiss) => {
                self.ask = None;
                self.composer.focus_requested = true;
            }
            None => {}
        }
    }

    fn switch_account(&mut self, id: &str) {
        let (label, email) = {
            let mut c = self.core.lock();
            if c.active_account == id {
                return;
            }
            c.set_active(id);
            c.daily = None;
            let a = c.active();
            (a.short_label(), a.label())
        };
        self.toast(if label == email {
            format!("Switched to {label}. New sessions use this account.")
        } else {
            format!("Switched to {label} ({email}). New sessions use this account.")
        });
    }

    /// Account picker at the top of the sidebar.
    fn account_switcher(&mut self, ui: &mut egui::Ui) {
        use theme::tokens as t;
        let (active, active_ix, accounts, five) = {
            let c = self.core.lock();
            let now = promptly_core::usage::now_secs();
            let five: Vec<Option<f32>> = c
                .accounts
                .iter()
                .map(|a| c.usage_of(&a.id).current(now).0.map(|w| w.used_percentage))
                .collect();
            let ix = c.account_index(&c.active_account);
            (c.active().clone(), ix, c.accounts.clone(), five)
        };
        let (rect, resp) =
            ui.allocate_exact_size(egui::vec2(ui.available_width(), 38.0), egui::Sense::click());
        let h = kit::hover_t(ui, &resp);
        let open = egui::Popup::is_id_open(ui.ctx(), egui::Popup::default_response_id(&resp));
        ui.painter().rect_filled(
            rect,
            egui::CornerRadius::same(7),
            if open {
                t::ACTIVE()
            } else {
                kit::mix(Color32::TRANSPARENT, t::HOVER(), h)
            },
        );
        kit::paint_avatar(
            ui,
            egui::pos2(rect.min.x + 19.0, rect.center().y),
            10.0,
            active.initial(),
            active_ix,
        );
        let text_x = rect.min.x + 36.0;
        let max_w = rect.max.x - text_x - 30.0;
        let title = kit::elide(
            ui,
            &active.label(),
            FontId::proportional(12.5),
            t::TEXT(),
            max_w,
        );
        ui.painter()
            .galley(egui::pos2(text_x, rect.min.y + 4.0), title, t::TEXT());
        let sub = match (&active.org, active.signed_in()) {
            (Some(o), _) => o.clone(),
            (None, true) => "Personal".to_string(),
            (None, false) => "Not signed in".to_string(),
        };
        let sub = kit::elide(ui, &sub, FontId::proportional(11.0), t::TEXT_3(), max_w);
        ui.painter()
            .galley(egui::pos2(text_x, rect.min.y + 21.0), sub, t::TEXT_3());
        kit::paint_icon(
            ui,
            egui::Rect::from_center_size(
                egui::pos2(rect.max.x - 16.0, rect.center().y),
                egui::vec2(14.0, 14.0),
            ),
            Icon::ChevronsUpDown,
            kit::mix(t::TEXT_3(), t::TEXT_1(), h),
        );
        let sc = self.sc(Action::SwitchAccount);
        let resp = resp.on_hover_text(match &sc {
            Some(sc) => format!("Switch Claude account ({sc})"),
            None => "Switch Claude account".into(),
        });
        if resp.clicked() {
            // Pick up logins that happened since the last look.
            self.core.lock().refresh_accounts();
        }
        let mut pick = None;
        let mut add = false;
        egui::Popup::menu(&resp).width(rect.width()).show(|ui| {
            ui.spacing_mut().item_spacing.y = 2.0;
            ui.label(
                RichText::new("Claude accounts")
                    .size(11.5)
                    .strong()
                    .color(t::TEXT_3()),
            );
            ui.add_space(2.0);
            for (i, (a, pct)) in accounts.iter().zip(&five).enumerate() {
                if a.is_local() && !accounts[..i].iter().any(|x| x.is_local()) {
                    ui.add_space(6.0);
                    ui.label(
                        RichText::new("Local models")
                            .size(11.5)
                            .strong()
                            .color(t::TEXT_3()),
                    );
                    ui.add_space(2.0);
                }
                let (r, resp) = ui.allocate_exact_size(
                    egui::vec2(ui.available_width(), 42.0),
                    egui::Sense::click(),
                );
                let h = kit::hover_t(ui, &resp);
                ui.painter().rect_filled(
                    r,
                    egui::CornerRadius::same(7),
                    kit::mix(Color32::TRANSPARENT, t::HOVER(), h),
                );
                kit::paint_avatar(
                    ui,
                    egui::pos2(r.min.x + 18.0, r.center().y),
                    11.0,
                    a.initial(),
                    i,
                );
                let x = r.min.x + 36.0;
                let w = r.max.x - x - 56.0;
                let g = kit::elide(ui, &a.label(), FontId::proportional(13.0), t::TEXT(), w);
                ui.painter()
                    .galley(egui::pos2(x, r.min.y + 5.0), g, t::TEXT());
                let g = kit::elide(ui, &a.detail(), FontId::proportional(11.0), t::TEXT_3(), w);
                ui.painter()
                    .galley(egui::pos2(x, r.min.y + 23.0), g, t::TEXT_3());
                if a.id == active.id {
                    kit::paint_icon(
                        ui,
                        egui::Rect::from_center_size(
                            egui::pos2(r.max.x - 14.0, r.center().y),
                            egui::vec2(14.0, 14.0),
                        ),
                        Icon::Check,
                        t::ACCENT_HOVER(),
                    );
                }
                if let Some(p) = pct {
                    ui.painter().text(
                        egui::pos2(r.max.x - 30.0, r.center().y),
                        egui::Align2::RIGHT_CENTER,
                        format!("{p:.0}%"),
                        FontId::proportional(11.0),
                        t::TEXT_3(),
                    );
                }
                let tip = format!("{}\nFolder: {}", a.label(), a.dir.display());
                if resp.on_hover_text(tip).clicked() {
                    pick = Some(a.id.clone());
                    ui.close();
                }
            }
            ui.add_space(2.0);
            ui.separator();
            if kit::ghost_button(ui, Icon::UserPlus, "Add account…", None).clicked() {
                add = true;
                ui.close();
            }
        });
        if let Some(id) = pick {
            self.switch_account(&id);
        }
        if add {
            self.run(Action::AddAccount);
        }
    }

    /// "Add account" sheet: name it, then sign in from a new session.
    fn add_account_sheet(&mut self, ctx: &egui::Context) {
        use theme::tokens as t;
        let Some(mut name) = self.add_account.take() else {
            return;
        };
        let home = promptly_core::paths::home();
        let mut create = false;
        let mut close = false;
        let modal = egui::Modal::new(egui::Id::new("add-account"))
            .frame(kit::floating_frame().inner_margin(egui::Margin::same(20)))
            .show(ctx, |ui| {
                ui.set_width(440.0);
                ui.horizontal(|ui| {
                    let (r, _) = ui.allocate_exact_size(egui::vec2(32.0, 32.0), egui::Sense::hover());
                    ui.painter()
                        .rect_filled(r, egui::CornerRadius::same(8), t::ACCENT().gamma_multiply(0.18));
                    kit::paint_icon(ui, r.shrink(8.0), Icon::UserPlus, t::ACCENT_HOVER());
                    ui.add_space(4.0);
                    ui.label(RichText::new("Add a Claude account").size(16.0).strong().color(t::TEXT()));
                });
                ui.add_space(8.0);
                ui.label(
                    RichText::new(
                        "Each account gets its own Claude Code folder and sign-in. A new session opens so you can log in.",
                    )
                    .size(12.5)
                    .color(t::TEXT_2()),
                );
                ui.add_space(14.0);
                ui.label(RichText::new("Name").size(12.0).color(t::TEXT_2()));
                ui.add_space(4.0);
                let edit = egui::TextEdit::singleline(&mut name)
                    .hint_text("work, client, side project…")
                    .desired_width(f32::INFINITY)
                    .margin(egui::Margin::symmetric(10, 7))
                    .font(FontId::proportional(13.5));
                let resp = ui.add(edit);
                resp.request_focus();
                let slug: String = name
                    .trim()
                    .to_lowercase()
                    .chars()
                    .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
                    .collect::<String>()
                    .split('-')
                    .filter(|s| !s.is_empty())
                    .collect::<Vec<_>>()
                    .join("-");
                ui.add_space(6.0);
                let exists = !slug.is_empty() && home.join(format!(".claude-{slug}")).exists();
                let hint = if slug.is_empty() {
                    "Creates ~/.claude-<name>".to_string()
                } else if exists {
                    format!("~/.claude-{slug} already exists")
                } else {
                    format!("Creates ~/.claude-{slug}")
                };
                ui.label(
                    RichText::new(hint)
                        .size(11.5)
                        .color(if exists { theme::AMBER() } else { t::TEXT_3() }),
                );
                ui.add_space(18.0);
                let ok = !slug.is_empty() && !exists;
                if ok && ui.input(|i| i.key_pressed(Key::Enter)) {
                    create = true;
                }
                ui.horizontal(|ui| {
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.add_enabled_ui(ok, |ui| {
                            if kit::primary_button(ui, None, "Add and sign in", None, false).clicked() {
                                create = true;
                            }
                        });
                        if kit::secondary_button(ui, None, "Cancel").clicked() {
                            close = true;
                        }
                    });
                });
            });
        if modal.should_close() {
            close = true;
        }
        if create {
            match promptly_core::accounts::create(&home, &name) {
                Ok(dir) => {
                    let id = {
                        let mut c = self.core.lock();
                        c.refresh_accounts();
                        let id = c
                            .accounts
                            .iter()
                            .find(|a| a.dir == dir)
                            .map(|a| a.id.clone());
                        if let Some(id) = &id {
                            c.set_active(id);
                        }
                        id
                    };
                    // Claude Code asks for the theme and sign-in on first run.
                    self.spawn(NewSession {
                        claude: true,
                        account: id,
                        ..Default::default()
                    });
                    self.toast("Sign in with /login if Claude doesn't ask you to.");
                }
                Err(e) => {
                    self.toast(format!("Couldn't add the account: {e}"));
                    self.add_account = Some(name);
                }
            }
        } else if !close {
            self.add_account = Some(name);
        }
    }

    fn sidebar(&mut self, ui: &mut egui::Ui) {
        let mut focus = None;
        let mut close = None;
        let mut actions = vec![];
        // A right-click menu command: select that session, then run it.
        let mut on_session: Option<(PaneId, Action)> = None;

        // Title-bar strip: room for the traffic lights, draggable, with the
        // "New" pull-down at its right edge (like Messages or Notes).
        let top = if cfg!(target_os = "macos") {
            38.0
        } else {
            34.0
        };
        let (strip, _) =
            ui.allocate_exact_size(egui::vec2(ui.available_width(), top), egui::Sense::hover());
        window_drag_zone(ui, strip, "sidebar-drag");
        let plus = egui::Rect::from_center_size(
            egui::pos2(strip.max.x - 20.0, strip.center().y + 1.0),
            egui::vec2(28.0, 28.0),
        );
        let new_sc = self.sc(Action::NewClaude);
        let plus = ui
            .scope_builder(egui::UiBuilder::new().max_rect(plus), |ui| {
                kit::icon_button(
                    ui,
                    Icon::Plus,
                    &match &new_sc {
                        Some(sc) => format!("New Claude Session ({sc}) and more"),
                        None => "New Claude Session and more".into(),
                    },
                    false,
                )
            })
            .inner;
        egui::Popup::menu(&plus).show(|ui| {
            ui.set_min_width(250.0);
            for (label, action) in [
                ("New Claude Session", Action::NewClaude),
                ("New Claude Session in Worktree", Action::NewClaudeWorktree),
                ("New Shell", Action::NewShell),
            ] {
                if self.menu_button(ui, label, action) {
                    actions.push(action);
                }
            }
            ui.separator();
            for (label, action) in [
                ("New Flow…", Action::NewFlow),
                ("Fan Out Tasks…", Action::FanOut),
                ("Resume Session…", Action::History),
            ] {
                if self.menu_button(ui, label, action) {
                    actions.push(action);
                }
            }
        });

        self.account_switcher(ui);
        ui.add_space(6.0);

        // Destinations other than a single session.
        let waiting_flows = self.flows.waiting().count();
        let needs_you = self.core.lock().attention.ranked().len() + waiting_flows;
        let board = kit::sidebar_item(
            ui,
            Icon::Grid,
            "All Sessions",
            (needs_you > 0).then(|| (needs_you.to_string(), theme::AMBER())),
            self.grid_mode,
        );
        if board.clicked() && !self.grid_mode {
            actions.push(Action::ToggleGrid);
        }
        let usage = kit::sidebar_item(ui, Icon::Chart, "Usage", None, self.usage_mode);
        if usage.clicked() && !self.usage_mode {
            actions.push(Action::Usage);
        }
        if let Some(a) = self.update_card(ui) {
            actions.push(a);
        }

        let c = self.core.lock();
        let ranked = c.attention.ranked();
        let mut open_flow: Option<String> = None;
        if needs_you > 0 {
            ui.add_space(8.0);
            kit::section_header(ui, "Needs You", Some(needs_you), theme::AMBER());
            for item in ranked {
                let Some(m) = c.sessions.get(&item.session) else {
                    continue;
                };
                let detail = item
                    .detail
                    .clone()
                    .unwrap_or_else(|| kit::state_label(item.state).to_string());
                let subtitle = format!(
                    "{} · {}",
                    kit::state_label(item.state),
                    sanitize::one_line(&detail, 80)
                );
                let waited = fmt_dur(item.since.elapsed());
                let name = m.display_name();
                let r = kit::row(
                    ui,
                    kit::RowSpec {
                        title: &name,
                        subtitle: &subtitle,
                        dot: theme::state_color(item.state),
                        icon: None,
                        trailing: Some(&waited),
                        active: false,
                        accent: Some(theme::state_color(item.state)),
                    },
                );
                if r.clicked() {
                    focus = Some(item.session);
                }
            }
        }

        open_flow = open_flow.or(self.flow_rows(ui, self.flows.waiting(), true));
        let flows = &self.flows.store.flows;
        if !flows.is_empty() {
            ui.add_space(8.0);
            kit::section_header(ui, "Flows", Some(flows.len()), theme::MUTED());
            // Newest first; the rest are on their own once finished ones go.
            let clicked = egui::ScrollArea::vertical()
                .id_salt("flows")
                .max_height(168.0)
                .auto_shrink([false, true])
                .show(ui, |ui| self.flow_rows(ui, flows.iter().rev(), false))
                .inner;
            open_flow = open_flow.or(clicked);
        }

        ui.add_space(8.0);
        kit::section_header(ui, "Sessions", Some(c.sessions.len()), theme::MUTED());
        // macOS has Settings and the palette in the menu bar; elsewhere a
        // footer holds them.
        let footer_h = if cfg!(target_os = "macos") { 8.0 } else { 44.0 };
        let list_h = (ui.available_height() - footer_h).max(60.0);
        // Sessions in tab order, grouped under their account when there is
        // more than one account.
        let order: Vec<(usize, PaneId)> = self
            .tabs
            .iter()
            .enumerate()
            .flat_map(|(ti, t)| t.panes.iter().map(move |id| (ti, *id)))
            .filter(|(_, id)| c.sessions.contains_key(id))
            .collect();
        type Group = (
            Option<(usize, promptly_core::accounts::Account)>,
            Vec<(usize, PaneId)>,
        );
        let groups: Vec<Group> = if c.multi_account() {
            let mut gs: Vec<Group> = c
                .accounts
                .iter()
                .enumerate()
                .map(|(ai, a)| {
                    let rows = order
                        .iter()
                        .copied()
                        .filter(|(_, id)| c.sessions[id].account == a.id)
                        .collect();
                    (Some((ai, a.clone())), rows)
                })
                .filter(|(_, rows): &Group| !rows.is_empty())
                .collect();
            let orphans: Vec<_> = order
                .iter()
                .copied()
                .filter(|(_, id)| c.account(&c.sessions[id].account).is_none())
                .collect();
            if !orphans.is_empty() {
                gs.push((None, orphans));
            }
            gs
        } else {
            vec![(None, order)]
        };
        let active_account = c.active_account.clone();
        let mut switch_to = None;
        egui::ScrollArea::vertical()
            .id_salt("sessions")
            .max_height(list_h)
            .auto_shrink([false, true])
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 2.0;
                for (gi, (header, rows)) in groups.iter().enumerate() {
                    if let Some((ai, acct)) = header {
                        if gi > 0 {
                            ui.add_space(6.0);
                        }
                        let in_use = acct.id == active_account;
                        if kit::account_header(ui, &acct.short_label(), rows.len(), *ai, in_use)
                            .on_hover_text(if in_use {
                                format!("{}: new sessions use this account", acct.label())
                            } else {
                                format!("Switch to {}", acct.label())
                            })
                            .clicked()
                            && !in_use
                        {
                            switch_to = Some(acct.id.clone());
                        }
                    }
                    for &(ti, pane) in rows {
                        let tab = &self.tabs[ti];
                        let id = &pane;
                        let Some(m) = c.sessions.get(id) else {
                            continue;
                        };
                        let mut name = m.display_name();
                        if tab.panes.len() > 1 {
                            name = format!("{name}  ·  split {}", ti + 1);
                        }
                        let place = m
                            .branch
                            .clone()
                            .unwrap_or_else(|| short_path(&m.cwd.to_string_lossy()));
                        // While working, the latest thought replaces the folder.
                        let thought = (self.show_thinking && m.state() == SessionState::Working)
                            .then(|| {
                                m.steps
                                    .iter()
                                    .rev()
                                    .take_while(|s| {
                                        s.kind != promptly_core::transcript::StepKind::Prompt
                                    })
                                    .find(|s| {
                                        s.kind == promptly_core::transcript::StepKind::Thinking
                                    })
                            })
                            .flatten()
                            .map(|s| sanitize::one_line(&s.text, 90));
                        let (subtitle, trailing) = if m.is_claude() {
                            (
                                match thought {
                                    Some(t) => format!("Thinking: {t}"),
                                    None => format!("{} · {place}", kit::state_label(m.state())),
                                },
                                m.status.cost_usd.map(|c| format!("${c:.2}")),
                            )
                        } else {
                            let s = match (m.command_running, m.last_exit) {
                                (true, _) => "Running".to_string(),
                                (false, Some(c)) if c != 0 => format!("Exit {c}"),
                                _ => "Shell".to_string(),
                            };
                            (format!("{s} · {place}"), None)
                        };
                        let subtitle = if m.muted {
                            format!("{subtitle} · muted")
                        } else {
                            subtitle
                        };
                        let resp = kit::row(
                            ui,
                            kit::RowSpec {
                                title: &name,
                                subtitle: &subtitle,
                                dot: theme::state_color(m.state()),
                                icon: Some(if m.is_claude() {
                                    Icon::Sparkle
                                } else {
                                    Icon::Terminal
                                }),
                                trailing: trailing.as_deref(),
                                active: self.active == Some(*id)
                                    && !self.grid_mode
                                    && self.flows.open.is_none(),
                                accent: None,
                            },
                        );
                        if resp.clicked() {
                            focus = Some(*id);
                        }
                        let id = *id;
                        let cwd = m.cwd.clone();
                        let is_claude = m.is_claude();
                        resp.context_menu(|ui| {
                            ui.set_min_width(220.0);
                            if ui.button("Review Changes").clicked() {
                                on_session = Some((id, Action::ReviewFull));
                                ui.close();
                            }
                            if is_claude && ui.button("Export Conversation as Markdown").clicked() {
                                on_session = Some((id, Action::Export));
                                ui.close();
                            }
                            ui.separator();
                            if ui.button(REVEAL_LABEL).clicked() {
                                reveal_in_finder(&cwd);
                                ui.close();
                            }
                            if ui.button("Copy Path").clicked() {
                                ui.ctx().copy_text(cwd.to_string_lossy().into_owned());
                                ui.close();
                            }
                            ui.separator();
                            if ui
                                .button(if m.muted {
                                    "Unmute Notifications"
                                } else {
                                    "Mute Notifications"
                                })
                                .clicked()
                            {
                                MUTE_TOGGLE.with(|t| t.set(Some(id)));
                                ui.close();
                            }
                            if ui.button("Raise Priority").clicked() {
                                PRIORITY.with(|t| t.set(Some((id, 1))));
                                ui.close();
                            }
                            if ui.button("Lower Priority").clicked() {
                                PRIORITY.with(|t| t.set(Some((id, -1))));
                                ui.close();
                            }
                            ui.separator();
                            if ui.button("Close Session").clicked() {
                                close = Some(id);
                                ui.close();
                            }
                        });
                    }
                }
            });
        drop(c);
        if let Some(id) = open_flow {
            self.show_flow(&id);
        }
        if let Some(id) = switch_to {
            self.switch_account(&id);
        }

        // Footer (no menu bar outside macOS): Settings and the palette.
        if !cfg!(target_os = "macos") {
            ui.with_layout(egui::Layout::bottom_up(egui::Align::Min), |ui| {
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 2.0;
                    if kit::icon_button(ui, Icon::Sliders, "Settings", self.settings_open).clicked()
                    {
                        actions.push(Action::Settings);
                    }
                    if kit::icon_button(ui, Icon::Search, "Command palette", self.palette.is_some())
                        .clicked()
                    {
                        actions.push(Action::Palette);
                    }
                });
            });
        }

        if let Some(id) = MUTE_TOGGLE.with(|t| t.take())
            && let Some(m) = self.core.lock().sessions.get_mut(&id)
        {
            m.muted = !m.muted;
        }
        if let Some((id, d)) = PRIORITY.with(|t| t.take())
            && let Some(m) = self.core.lock().sessions.get_mut(&id)
        {
            m.priority = (m.priority + d).clamp(-3, 3);
        }
        if let Some(id) = focus {
            self.open_session(id);
        }
        if let Some(id) = close {
            self.close(id);
        }
        if let Some((id, a)) = on_session {
            self.open_session(id);
            self.run(a);
        }
        for a in actions {
            self.run(a);
        }
    }

    /// Open a link from the terminal: images in Promptly's own preview,
    /// everything else in its default app.
    fn open_link(&mut self, target: &str, cwd: Option<&Path>) {
        match local_path(target, cwd) {
            // Canonical, so the sheet shows a clean folder (no `..`).
            Some(p) if is_image(&p) && p.is_file() => {
                self.preview_image(p.canonicalize().unwrap_or(p))
            }
            Some(p) => open_external(&p.to_string_lossy()),
            None => open_external(target),
        }
    }

    /// Show an image over the window, decoded off the UI thread.
    fn preview_image(&mut self, path: PathBuf) {
        let decoded = Arc::new(Mutex::new(None));
        let max_side = self.ctx.input(|i| i.max_texture_side);
        let (slot, file, ctx) = (decoded.clone(), path.clone(), self.ctx.clone());
        std::thread::spawn(move || {
            let r = std::fs::read(&file)
                .map_err(|e| e.to_string())
                .and_then(|b| image::load_from_memory(&b).map_err(|e| e.to_string()))
                .map(|img| {
                    let size = [img.width() as usize, img.height() as usize];
                    let img = if img.width().max(img.height()) as usize > max_side {
                        img.thumbnail(max_side as u32, max_side as u32)
                    } else {
                        img
                    };
                    let rgba = img.to_rgba8();
                    let shown = [rgba.width() as usize, rgba.height() as usize];
                    (
                        egui::ColorImage::from_rgba_unmultiplied(shown, rgba.as_raw()),
                        size,
                    )
                });
            *slot.lock() = Some(r);
            ctx.request_repaint();
        });
        let bytes = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
        self.preview = Some(ImagePreview {
            path,
            bytes,
            decoded,
            texture: None,
            size: None,
            error: None,
        });
    }

    /// The image preview sheet: like Quick Look, Space or Esc closes it.
    fn image_preview_ui(&mut self, ctx: &egui::Context) {
        use theme::tokens as t;
        let Some(pv) = self.preview.as_mut() else {
            return;
        };
        if pv.texture.is_none()
            && pv.error.is_none()
            && let Some(r) = pv.decoded.lock().take()
        {
            match r {
                Ok((img, size)) => {
                    pv.size = Some(size);
                    pv.texture =
                        Some(ctx.load_texture("image-preview", img, egui::TextureOptions::LINEAR));
                }
                Err(e) => pv.error = Some(e),
            }
        }
        let screen = ctx.content_rect();
        let max = egui::vec2(screen.width() * 0.8, screen.height() * 0.7);
        // Actual size (one image pixel per screen pixel) when it fits.
        let shown = pv.texture.as_ref().map(|tex| {
            let natural = tex.size_vec2() / ctx.pixels_per_point();
            let natural = match pv.size {
                // Downscaled to fit the GPU: size it as the original.
                Some([w, _]) if w as f32 > tex.size_vec2().x => {
                    natural * (w as f32 / tex.size_vec2().x)
                }
                _ => natural,
            };
            natural * (max.x / natural.x).min(max.y / natural.y).min(1.0)
        });
        let name = pv
            .path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let mut detail = vec![];
        if let Some([w, h]) = pv.size {
            detail.push(format!("{w} × {h}"));
        }
        detail.push(fmt_bytes(pv.bytes));
        if let Some(dir) = pv.path.parent() {
            detail.push(short_path(&dir.to_string_lossy()));
        }
        let (mut close, mut open, mut reveal) = (false, false, false);
        let modal = egui::Modal::new(egui::Id::new("image-preview"))
            .frame(kit::floating_frame())
            .show(ctx, |ui| {
                ui.set_width(shown.map_or(420.0, |s| s.x.max(420.0)));
                ui.horizontal(|ui| {
                    ui.vertical(|ui| {
                        ui.label(RichText::new(&name).size(15.0).strong().color(t::TEXT()));
                        ui.label(
                            RichText::new(detail.join(" · "))
                                .size(11.5)
                                .color(t::TEXT_3()),
                        );
                    });
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Min), |ui| {
                        if kit::icon_button(ui, Icon::Close, "Close (Esc)", false).clicked() {
                            close = true;
                        }
                    });
                });
                ui.add_space(10.0);
                match (&pv.texture, &pv.error, shown) {
                    (Some(tex), _, Some(size)) => {
                        ui.vertical_centered(|ui| {
                            ui.add(
                                egui::Image::new(egui::load::SizedTexture::from_handle(tex))
                                    .fit_to_exact_size(size)
                                    .corner_radius(egui::CornerRadius::same(6)),
                            );
                        });
                    }
                    (_, Some(e), _) => {
                        ui.label(
                            RichText::new(format!("Couldn't open this image: {e}"))
                                .color(t::TEXT_2()),
                        );
                    }
                    _ => {
                        ui.allocate_ui(egui::vec2(ui.available_width(), 240.0), |ui| {
                            ui.centered_and_justified(|ui| ui.spinner());
                        });
                    }
                }
                ui.add_space(12.0);
                ui.horizontal(|ui| {
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let open_label = if cfg!(target_os = "macos") {
                            "Open in Preview"
                        } else {
                            "Open"
                        };
                        if kit::primary_button(ui, None, open_label, None, false).clicked() {
                            open = true;
                        }
                        if kit::secondary_button(ui, None, REVEAL_LABEL).clicked() {
                            reveal = true;
                        }
                    });
                });
            });
        let path = pv.path.clone();
        if open {
            open_external(&path.to_string_lossy());
        }
        if reveal {
            reveal_in_finder(&path);
        }
        if close || open || modal.should_close() || ctx.input(|i| i.key_pressed(Key::Space)) {
            self.preview = None;
            self.focus_terminal = true;
        }
    }

    /// A menu item with its shortcut on the right, as macOS menus show them.
    fn menu_button(&self, ui: &mut egui::Ui, label: &str, action: Action) -> bool {
        let mut b = egui::Button::new(label);
        if let Some(sc) = self.sc(action) {
            b = b.shortcut_text(RichText::new(sc).color(theme::tokens::TEXT_3()));
        }
        let clicked = ui.add(b).clicked();
        if clicked {
            ui.close();
        }
        clicked
    }

    fn save_prefs(&self) {
        Prefs {
            show_thinking: self.show_thinking,
            show_claude_input: self.show_claude_input,
            thinking_open: self.thinking_open,
            reduce_motion: self.reduce_motion,
            option_as_meta: self.option_as_meta,
            high_contrast: self.high_contrast,
            ai_commands: self.ai_commands,
            ai_output: self.ai_output,
            ai_model: self.ai_model.clone(),
            terminal_font: self.terminal_font.clone(),
            ligatures: self.ligatures,
            theme: self.theme_name.clone(),
            appearance: Some(self.appearance),
            light_theme: self.light_theme.clone(),
            dark_theme: self.dark_theme.clone(),
            keybindings: self.key_overrides.clone(),
            session_budget: self.session_budget,
            daily_budget: self.daily_budget,
            crash_ask_off: self.crash_ask_off,
        }
        .save();
    }

    /// Claude's process for the active session: what it thought, did and said.
    fn thinking_ui(&mut self, ui: &mut egui::Ui) {
        use promptly_core::transcript::StepKind;
        use theme::tokens as t;
        let lavender = egui::Color32::from_rgb(0xa9, 0x9c, 0xf7);
        let (steps, name, working, is_claude) = self
            .active
            .and_then(|id| {
                self.core.lock().sessions.get(&id).map(|m| {
                    (
                        m.steps.iter().cloned().collect::<Vec<_>>(),
                        m.display_name(),
                        m.state() == SessionState::Working,
                        m.is_claude(),
                    )
                })
            })
            .unwrap_or_default();

        // Header.
        let (hrect, _) =
            ui.allocate_exact_size(egui::vec2(ui.available_width(), 40.0), egui::Sense::hover());
        ui.painter().line_segment(
            [hrect.left_bottom(), hrect.right_bottom()],
            egui::Stroke::new(1.0, t::BORDER()),
        );
        let mut h = ui.new_child(
            egui::UiBuilder::new()
                .max_rect(hrect.shrink2(egui::vec2(12.0, 0.0)))
                .layout(egui::Layout::left_to_right(egui::Align::Center)),
        );
        h.label(RichText::new("Thinking").size(14.0).color(t::TEXT()));
        if working {
            let phase = if self.reduce_motion {
                1.0
            } else {
                (h.input(|i| i.time) * 2.4).sin() as f32 * 0.35 + 0.65
            };
            let (r, _) = h.allocate_exact_size(egui::vec2(8.0, 8.0), egui::Sense::hover());
            h.painter()
                .circle_filled(r.center(), 3.5, lavender.gamma_multiply(phase));
            h.ctx().request_repaint_after(Duration::from_millis(50));
        }
        let g = kit::elide(
            &h,
            &name,
            egui::FontId::proportional(12.0),
            t::TEXT_3(),
            h.available_width() - 40.0,
        );
        h.label(g);
        h.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if kit::icon_button(ui, Icon::Close, "Hide thinking", false).clicked() {
                self.thinking_open = false;
                self.save_prefs();
            }
        });

        if !is_claude {
            ui.add_space(40.0);
            ui.vertical_centered(|ui| {
                ui.label(
                    RichText::new("Select a Claude session to see its thinking.")
                        .color(t::TEXT_3()),
                );
            });
            return;
        }
        if steps.is_empty() {
            ui.add_space(40.0);
            ui.vertical_centered(|ui| {
                ui.set_max_width(300.0);
                ui.label(RichText::new("Nothing yet").size(15.0).color(t::TEXT_1()));
                ui.label(
                    RichText::new(
                        "Claude's reasoning appears here as it works, alongside the tools it runs.",
                    )
                    .size(12.5)
                    .color(t::TEXT_3()),
                );
            });
            return;
        }

        egui::ScrollArea::vertical()
            .id_salt("thinking-scroll")
            .stick_to_bottom(true)
            .auto_shrink([false, false])
            .show(ui, |ui| {
                egui::Frame::new().inner_margin(egui::Margin::symmetric(14, 10)).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    let mut hidden_run = 0usize;
                    let flush_hidden = |ui: &mut egui::Ui, n: &mut usize| {
                        if *n > 0 {
                            ui.label(
                                RichText::new(if *n == 1 { "Thought without a summary".to_string() } else { format!("Thought {n} times without a summary") })
                                    .size(12.0)
                                    .italics()
                                    .color(t::TEXT_3()),
                            )
                            .on_hover_text("This model or Claude Code version didn't include the thinking text in the transcript.");
                            ui.add_space(6.0);
                            *n = 0;
                        }
                    };
                    for s in &steps {
                        if s.kind == StepKind::ThinkingHidden {
                            hidden_run += 1;
                            continue;
                        }
                        flush_hidden(ui, &mut hidden_run);
                        match s.kind {
                            StepKind::Prompt => {
                                ui.add_space(8.0);
                                egui::Frame::new()
                                    .fill(t::BG_ELEVATED())
                                    .corner_radius(egui::CornerRadius::same(10))
                                    .inner_margin(egui::Margin::symmetric(12, 8))
                                    .show(ui, |ui| {
                                        ui.set_width(ui.available_width());
                                        ui.label(RichText::new("You").size(11.5).color(t::TEXT_3()));
                                        ui.label(RichText::new(sanitize::one_line(&s.text, 400)).size(13.0).color(t::TEXT()));
                                    });
                                ui.add_space(8.0);
                            }
                            StepKind::Thinking => {
                                let resp = egui::Frame::new()
                                    .inner_margin(egui::Margin { left: 12, right: 0, top: 2, bottom: 2 })
                                    .show(ui, |ui| {
                                        ui.set_width(ui.available_width());
                                        ui.label(RichText::new("Thinking").size(11.5).color(lavender));
                                        ui.label(RichText::new(&s.text).size(13.0).italics().color(t::TEXT_1()));
                                    })
                                    .response;
                                let r = resp.rect;
                                ui.painter().rect_filled(
                                    egui::Rect::from_min_size(r.min, egui::vec2(3.0, r.height())),
                                    egui::CornerRadius::same(2),
                                    lavender.gamma_multiply(0.7),
                                );
                                ui.add_space(8.0);
                            }
                            StepKind::Tool => {
                                ui.horizontal(|ui| {
                                    ui.spacing_mut().item_spacing.x = 6.0;
                                    ui.label(RichText::new("⏺").size(11.0).color(theme::GREEN()));
                                    ui.add(egui::Label::new(RichText::new(&s.text).monospace().size(12.0).color(t::TEXT_2())).truncate());
                                });
                                ui.add_space(4.0);
                            }
                            StepKind::Reply => {
                                ui.add_space(4.0);
                                ui.label(RichText::new("Claude").size(11.5).color(t::TEXT_3()));
                                let text = if s.text.chars().count() > 900 {
                                    format!("{}…", s.text.chars().take(900).collect::<String>())
                                } else {
                                    s.text.clone()
                                };
                                ui.label(RichText::new(text).size(13.0).color(t::TEXT_1()));
                                ui.add_space(8.0);
                            }
                            StepKind::ThinkingHidden => {}
                        }
                    }
                    flush_hidden(ui, &mut hidden_run);
                });
            });
    }

    /// The review pane, docked on the right or full width like a PR page.
    fn review_ui(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, full: bool) {
        let target = self.active.and_then(|id| {
            self.core.lock().sessions.get(&id).map(|m| {
                (
                    m.cwd.clone(),
                    m.change_seq,
                    m.baselines.clone(),
                    m.turn_baselines.clone(),
                )
            })
        });
        let Some((cwd, seq, baselines, turn_baselines)) = target else {
            ui.add_space(48.0);
            ui.vertical_centered(|ui| {
                ui.label(RichText::new("No session selected").color(theme::tokens::TEXT_3()));
            });
            return;
        };
        self.review.baselines = baselines;
        self.review.turn_baselines = turn_baselines;
        self.review.sync(&cwd, seq, ctx);
        match self.review.show(ui, full) {
            Some(ReviewAction::OpenInEditor(path, line)) => self.open_in_editor(&path, line),
            Some(ReviewAction::Notice(msg)) => self.toast(msg),
            Some(ReviewAction::Commit(root)) => {
                self.commit_sheet = Some(CommitSheet {
                    root,
                    message: String::new(),
                    writing: None,
                    push: false,
                })
            }
            Some(ReviewAction::Push(root)) => self.git_push(root),
            Some(ReviewAction::PullRequest(root)) => {
                match promptly_core::git::pull_request_url(&root) {
                    Some(url) => {
                        open_external(&url);
                        self.toast("Opened the pull request page in your browser");
                    }
                    None => self.toast("This repository has no GitHub or GitLab origin remote"),
                }
            }
            Some(ReviewAction::SendFeedback(text)) => {
                if let Some(id) = self.active {
                    self.send_prompt(id, &text);
                    self.review_full = false;
                }
            }
            Some(ReviewAction::Close) => {
                self.review_open = false;
                self.review_full = false;
            }
            Some(ReviewAction::ToggleFull) => self.review_full = !self.review_full,
            None => {}
        }
    }

    /// Sidebar card shown only while an update is available, installing,
    /// ready to restart, or failed.
    fn update_card(&mut self, ui: &mut egui::Ui) -> Option<Action> {
        use theme::tokens as t;
        let state = self.update.lock().clone();
        let mut action = None;
        let (title, body, tone) = match &state {
            UpdateState::Available(r) => (
                format!("Update available · v{}", r.version()),
                String::new(),
                t::ACCENT_HOVER(),
            ),
            UpdateState::Working(msg) => ("Updating Promptly".into(), msg.clone(), theme::BLUE()),
            UpdateState::Ready { version, .. } => (
                format!("v{version} installed"),
                "Restart to finish. Sessions are offered back on launch.".into(),
                theme::GREEN(),
            ),
            UpdateState::Failed(e) => ("Update failed".into(), e.clone(), theme::RED()),
            UpdateState::Idle | UpdateState::Checking | UpdateState::UpToDate => return None,
        };
        ui.add_space(8.0);
        egui::Frame::new()
            .fill(t::BG_ELEVATED())
            .stroke(egui::Stroke::new(1.0, t::BORDER()))
            .corner_radius(egui::CornerRadius::same(8))
            .inner_margin(egui::Margin::same(10))
            .show(ui, |ui| {
                ui.vertical(|ui| {
                    ui.set_width(ui.available_width());
                    kit::dot_label(ui, &title, tone, t::TEXT());
                    if !body.is_empty() {
                        ui.label(RichText::new(body).size(11.0).color(t::TEXT_3()));
                    }
                    ui.add_space(6.0);
                    match &state {
                        UpdateState::Available(r) => {
                            ui.horizontal(|ui| {
                                if kit::primary_button(ui, None, "Update", None, false).clicked() {
                                    action = Some(Action::InstallUpdate);
                                }
                                if kit::secondary_button(ui, None, "What’s new").clicked() {
                                    open_external(&r.html_url);
                                }
                            });
                        }
                        UpdateState::Working(_) => {
                            ui.add(egui::Spinner::new().size(14.0));
                        }
                        UpdateState::Ready { target, exe, .. } => {
                            if kit::primary_button(
                                ui,
                                Some(Icon::Refresh),
                                "Restart now",
                                None,
                                false,
                            )
                            .clicked()
                            {
                                self.save_layout();
                                promptly_core::update::relaunch(target, exe);
                                ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
                            }
                        }
                        UpdateState::Failed(_) => {
                            ui.horizontal(|ui| {
                                if kit::secondary_button(ui, None, "Try again").clicked() {
                                    action = Some(Action::CheckUpdates);
                                }
                                if kit::secondary_button(ui, None, "Dismiss").clicked() {
                                    *self.update.lock() = UpdateState::Idle;
                                }
                            });
                        }
                        _ => {}
                    }
                });
            });
        action
    }

    /// Bottom status bar (Zed-style): account and session on the left, live
    /// context, cost and plan limits on the right. Clicking the numbers opens
    /// the usage dashboard.
    fn status_bar(&mut self, ui: &mut egui::Ui) {
        use theme::tokens as t;
        let now = promptly_core::usage::now_secs();
        let (acct_label, acct_ix, multi, five, week, burn, any_working, session) = {
            let c = self.core.lock();
            let a = c.active();
            let (five, week) = c.usage_of(&c.active_account).current(now);
            let mine = || {
                c.sessions
                    .values()
                    .filter(|m| m.account == c.active_account)
            };
            let burn: f64 = mine()
                .filter_map(|m| m.cost_series.rate_per_hour(now as f64, 1800.0))
                .sum();
            let working = mine().any(|m| m.state() == SessionState::Working);
            let session = self.active.and_then(|id| c.sessions.get(&id)).map(|m| {
                (
                    m.is_claude(),
                    m.state(),
                    short_path(&m.cwd.to_string_lossy()),
                    m.branch.clone(),
                    m.context_percent(),
                    m.status.cost_usd,
                    m.status.model.clone().or_else(|| m.stats.model.clone()),
                )
            });
            (
                a.short_label(),
                c.account_index(&c.active_account),
                c.multi_account(),
                five,
                week,
                burn,
                working,
                session,
            )
        };
        let reduce = self.reduce_motion;
        let daily_budget = self.daily_budget;
        let spent = self.core.lock().spend.total;
        let font = FontId::proportional(11.5);
        let mut open_usage = false;
        let mut open_accounts = false;
        ui.horizontal_centered(|ui| {
            ui.spacing_mut().item_spacing.x = 0.0;
            ui.add_space(12.0);
            // Account.
            let r = ui
                .horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    let (d, _) = ui.allocate_exact_size(egui::vec2(8.0, 8.0), egui::Sense::hover());
                    ui.painter()
                        .circle_filled(d.center(), 3.5, kit::avatar_color(acct_ix));
                    ui.label(
                        RichText::new(&acct_label)
                            .font(font.clone())
                            .color(t::TEXT_2()),
                    );
                })
                .response
                .interact(egui::Sense::click())
                .on_hover_text("Claude account in use (⌘⇧A to switch)");
            if r.clicked() && multi {
                open_accounts = true;
            }
            let sep = |ui: &mut egui::Ui| {
                ui.add_space(10.0);
                ui.label(
                    RichText::new("·")
                        .font(FontId::proportional(11.5))
                        .color(t::TEXT_3()),
                );
                ui.add_space(10.0);
            };
            if let Some((true, st, _, _, _, _, _)) = &session {
                sep(ui);
                {
                    let (d, _) =
                        ui.allocate_exact_size(egui::vec2(12.0, 8.0), egui::Sense::hover());
                    ui.painter().circle_filled(
                        egui::pos2(d.min.x + 3.5, d.center().y),
                        3.0,
                        theme::state_color(*st),
                    );
                    ui.label(
                        RichText::new(kit::state_label(*st))
                            .font(font.clone())
                            .color(t::TEXT_2()),
                    );
                }
            }

            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 0.0;
                ui.add_space(12.0);
                let right = ui
                    .horizontal(|ui| {
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            ui.spacing_mut().item_spacing.x = 0.0;
                            let limit = |ui: &mut egui::Ui,
                                         label: &str,
                                         w: &Option<promptly_core::statusline::LimitWindow>,
                                         key: &str| {
                                match w {
                                    Some(w) => {
                                        let pct = charts::tween(
                                            ui,
                                            ("sb", key),
                                            w.used_percentage,
                                            reduce,
                                        );
                                        let (_, col) = charts::limit_level(w.used_percentage);
                                        let col = if w.used_percentage < 70.0 {
                                            t::TEXT_2()
                                        } else {
                                            col
                                        };
                                        ui.label(
                                            RichText::new(format!("{pct:.0}%"))
                                                .font(font.clone())
                                                .color(col),
                                        );
                                        ui.add_space(6.0);
                                        let (r, _) = ui.allocate_exact_size(
                                            egui::vec2(36.0, 10.0),
                                            egui::Sense::hover(),
                                        );
                                        let bar = egui::Rect::from_center_size(
                                            r.center(),
                                            egui::vec2(36.0, 3.0),
                                        );
                                        ui.painter().rect_filled(bar, 1.5, t::BORDER_STRONG());
                                        let mut f = bar;
                                        f.set_width(bar.width() * (pct / 100.0).clamp(0.0, 1.0));
                                        ui.painter().rect_filled(f, 1.5, col);
                                        ui.add_space(6.0);
                                        ui.label(
                                            RichText::new(label)
                                                .font(font.clone())
                                                .color(t::TEXT_3()),
                                        );
                                    }
                                    None => {
                                        ui.label(
                                            RichText::new("—")
                                                .font(font.clone())
                                                .color(t::TEXT_3()),
                                        );
                                        ui.add_space(6.0);
                                        ui.label(
                                            RichText::new(label)
                                                .font(font.clone())
                                                .color(t::TEXT_3()),
                                        );
                                    }
                                }
                            };
                            if let Some(b) = daily_budget {
                                let col = if spent >= b {
                                    theme::RED()
                                } else if spent >= b * 0.8 {
                                    theme::AMBER()
                                } else {
                                    t::TEXT_2()
                                };
                                ui.label(
                                    RichText::new(format!("${spent:.2} / ${b:.0} today"))
                                        .font(font.clone())
                                        .color(col),
                                );
                                ui.add_space(16.0);
                            }
                            limit(ui, "Week", &week, "week");
                            ui.add_space(16.0);
                            limit(ui, "5h", &five, "five");
                            if burn > 0.005 {
                                ui.add_space(16.0);
                                ui.label(
                                    RichText::new(format!("${burn:.2}/h"))
                                        .font(font.clone())
                                        .color(t::TEXT_2()),
                                );
                            }
                            if let Some((true, _, _, _, ctx, cost, model)) = &session {
                                if let Some(m) = model {
                                    ui.add_space(16.0);
                                    ui.label(
                                        RichText::new(m).font(font.clone()).color(t::TEXT_2()),
                                    );
                                }
                                if let Some(c) = cost {
                                    ui.add_space(16.0);
                                    ui.label(
                                        RichText::new(format!("${c:.2}"))
                                            .font(font.clone())
                                            .color(t::TEXT_2()),
                                    );
                                }
                                if let Some(p) = ctx {
                                    ui.add_space(16.0);
                                    let col = if *p >= 80.0 {
                                        theme::AMBER()
                                    } else {
                                        t::TEXT_2()
                                    };
                                    ui.label(
                                        RichText::new(format!("{p:.0}%"))
                                            .font(font.clone())
                                            .color(col),
                                    );
                                    ui.add_space(4.0);
                                    ui.label(
                                        RichText::new("context")
                                            .font(font.clone())
                                            .color(t::TEXT_3()),
                                    );
                                }
                            }
                            if any_working {
                                ui.add_space(16.0);
                                let phase = if reduce {
                                    1.0
                                } else {
                                    (ui.input(|i| i.time) * 2.4).sin() as f32 * 0.35 + 0.65
                                };
                                let (d, _) = ui.allocate_exact_size(
                                    egui::vec2(8.0, 8.0),
                                    egui::Sense::hover(),
                                );
                                ui.painter().circle_filled(
                                    d.center(),
                                    3.0,
                                    theme::GREEN().gamma_multiply(phase),
                                );
                                ui.ctx().request_repaint_after(Duration::from_millis(50));
                            }
                        });
                    })
                    .response
                    .interact(egui::Sense::click())
                    .on_hover_text(
                        "Plan limits for the account in use. Click for the usage dashboard.",
                    );
                if right.clicked() {
                    open_usage = true;
                }
            });
        });
        if open_usage {
            self.run(Action::Usage);
        }
        if open_accounts {
            self.run(Action::SwitchAccount);
        }
    }

    /// Full usage dashboard: limits with history, today's tokens, live sessions.
    fn usage_view(&mut self, ui: &mut egui::Ui) {
        use promptly_core::usage::{fmt_tokens, fmt_until};
        use theme::tokens as t;
        let rect = ui.available_rect_before_wrap();
        window_drag_zone(
            ui,
            egui::Rect::from_min_size(rect.min, egui::vec2(rect.width(), 40.0)),
            "usage-drag",
        );
        let now = promptly_core::usage::now_secs();
        let nowf = now as f64;
        let reduce = self.reduce_motion;
        let mut focus = None;
        let c = self.core.lock();
        let usage = c.usage_of(&c.active_account);
        let (five, week) = usage.current(now);
        let five_hist = usage.five_hour_history.window(nowf, 5.0 * 3600.0);
        let week_hist = usage.seven_day_history.window(nowf, 7.0 * 86_400.0);
        let observed = usage.observed_at;
        let daily = c.daily.clone();
        let account_tag = c.account_tag(&c.active_account);
        let active_account = c.active_account.clone();
        struct Row {
            id: PaneId,
            name: String,
            state: SessionState,
            cost: Option<f64>,
            tokens: Option<u64>,
            ctx: Option<f32>,
            lines: (u64, u64),
            burn: Option<f64>,
            series: Vec<(f64, f64)>,
        }
        let rows: Vec<Row> = c
            .sessions
            .iter()
            .filter(|(_, m)| m.is_claude() && m.account == active_account)
            .map(|(id, m)| Row {
                id: *id,
                name: m.display_name(),
                state: m.state(),
                cost: m.status.cost_usd,
                tokens: m
                    .status
                    .input_tokens
                    .zip(m.status.output_tokens)
                    .map(|(a, b)| a + b),
                ctx: m.context_percent(),
                lines: (
                    m.status.lines_added.unwrap_or(0),
                    m.status.lines_removed.unwrap_or(0),
                ),
                burn: m.cost_series.rate_per_hour(nowf, 1800.0),
                series: m.cost_series.window(nowf, 3600.0),
            })
            .collect();
        drop(c);

        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            egui::Frame::new().inner_margin(egui::Margin { left: 24, right: 24, top: 14, bottom: 24 }).show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(RichText::new("Usage").size(20.0).color(t::TEXT()));
                    if let Some(tag) = &account_tag {
                        ui.label(RichText::new(tag).size(14.0).color(t::TEXT_3()));
                    }
                    let note = match observed {
                        Some(o) => format!("Live from Claude Code · updated {} ago", fmt_until(now - o)),
                        None => "Start a Claude session to receive plan limits".into(),
                    };
                    ui.label(RichText::new(note).size(12.0).color(t::TEXT_3()));
                });
                ui.add_space(14.0);

                // Plan limit cards
                let full = ui.available_width();
                let half = (full - 16.0) / 2.0;
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 16.0;
                    for (label, w, hist, span) in [
                        ("5-hour limit", five, &five_hist, 5.0 * 3600.0),
                        ("Weekly limit", week, &week_hist, 7.0 * 86_400.0),
                    ] {
                        egui::Frame::new()
                            .fill(t::BG_SIDEBAR())
                            .stroke(egui::Stroke::new(1.0, t::BORDER()))
                            .corner_radius(egui::CornerRadius::same(12))
                            .inner_margin(egui::Margin::same(16))
                            .show(ui, |ui| {
                                ui.vertical(|ui| {
                                ui.set_width(half - 34.0);
                                ui.label(RichText::new(label).size(12.5).color(t::TEXT_2()));
                                match w {
                                    Some(w) => {
                                        let pct = charts::tween(ui, ("big", label), w.used_percentage, reduce);
                                        let (level, color) = charts::limit_level(w.used_percentage);
                                        ui.horizontal(|ui| {
                                            ui.label(RichText::new(format!("{pct:.0}%")).size(34.0).color(t::TEXT()));
                                            ui.vertical(|ui| {
                                                ui.add_space(8.0);
                                                ui.label(RichText::new(level).size(12.0).color(color));
                                                ui.label(RichText::new("used").size(11.5).color(t::TEXT_3()));
                                            });
                                        });
                                        let fill = if level == "OK" { t::TEXT_2() } else { color };
                                        charts::limit_bar(ui, pct / 100.0, fill, ui.available_width());
                                        ui.add_space(6.0);
                                        let at = chrono::DateTime::from_timestamp(w.resets_at, 0)
                                            .map(|d| d.with_timezone(&chrono::Local).format("%a %H:%M").to_string())
                                            .unwrap_or_default();
                                        ui.label(
                                            RichText::new(format!("Resets in {} · {at}", fmt_until(w.resets_at - now)))
                                                .size(12.0)
                                                .color(t::TEXT_2()),
                                        );
                                        ui.add_space(8.0);
                                        let size = egui::vec2(ui.available_width(), 56.0);
                                        charts::sparkline(ui, hist, (nowf - span, nowf), Some(100.0), size, theme::BLUE(), |x, y| {
                                            let at = chrono::DateTime::from_timestamp(x as i64, 0)
                                                .map(|d| d.with_timezone(&chrono::Local).format("%a %H:%M").to_string())
                                                .unwrap_or_default();
                                            format!("{at}\n{y:.0}% used")
                                        });
                                    }
                                    None => {
                                        ui.label(RichText::new("—").size(34.0).color(t::TEXT_3()));
                                        ui.label(RichText::new("Reported by Claude Code once a session runs.").size(12.0).color(t::TEXT_3()));
                                    }
                                }
                                });
                            });
                    }
                });
                ui.add_space(16.0);

                // KPI tiles
                let spend: f64 = rows.iter().filter_map(|r| r.cost).sum();
                let burn: f64 = rows.iter().filter_map(|r| r.burn).sum();
                let lines = rows.iter().fold((0, 0), |a, r| (a.0 + r.lines.0, a.1 + r.lines.1));
                let tile_w = (full - 3.0 * 12.0) / 4.0;
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 12.0;
                    let s = charts::tween(ui, "dash-spend", spend as f32, reduce);
                    charts::stat_tile(ui, "Spend, open sessions", &format!("${s:.2}"), &format!("burning ${:.2}/h", burn.max(0.0)), tile_w);
                    let (tok, detail, req) = match &daily {
                        Some(d) => {
                            let tt = d.total();
                            (
                                fmt_tokens(charts::tween(ui, "dash-tok", tt.total() as f32, reduce) as u64),
                                format!("{} out · {} cached", fmt_tokens(tt.output), fmt_tokens(tt.cache_read)),
                                (d.requests, d.sessions),
                            )
                        }
                        None => ("…".into(), "scanning transcripts".into(), (0, 0)),
                    };
                    charts::stat_tile(ui, "Tokens today, all sessions", &tok, &detail, tile_w);
                    charts::stat_tile(
                        ui,
                        "Requests today",
                        &req.0.to_string(),
                        &format!("{} sessions on this Mac", req.1),
                        tile_w,
                    );
                    charts::stat_tile(ui, "Lines changed", &format!("+{} −{}", lines.0, lines.1), "open sessions", tile_w);
                });
                ui.add_space(16.0);

                // Hourly tokens
                if let Some(d) = &daily {
                    egui::Frame::new()
                        .fill(t::BG_SIDEBAR())
                        .stroke(egui::Stroke::new(1.0, t::BORDER()))
                        .corner_radius(egui::CornerRadius::same(12))
                        .inner_margin(egui::Margin::same(16))
                        .show(ui, |ui| { ui.vertical(|ui| {
                            ui.set_width(full - 32.0);
                            ui.label(RichText::new("Tokens by hour, today").size(12.5).color(t::TEXT_2()));
                            ui.add_space(8.0);
                            let hour = ((now - d.day_start) / 3600).clamp(0, 23) as usize;
                            charts::hourly_bars(ui, &d.by_hour, hour, egui::vec2(full - 32.0, 120.0));
                            if !d.by_model.is_empty() {
                                ui.add_space(10.0);
                                for (model, tk) in &d.by_model {
                                    ui.horizontal(|ui| {
                                        ui.label(RichText::new(model).monospace().size(11.5).color(t::TEXT_1()));
                                        ui.label(
                                            RichText::new(format!(
                                                "{} in · {} out · {} cache read · {} cache write",
                                                fmt_tokens(tk.input),
                                                fmt_tokens(tk.output),
                                                fmt_tokens(tk.cache_read),
                                                fmt_tokens(tk.cache_write)
                                            ))
                                            .size(11.5)
                                            .color(t::TEXT_3()),
                                        );
                                    });
                                }
                            }
                        }); });
                    ui.add_space(16.0);
                }

                // Live sessions table
                egui::Frame::new()
                    .fill(t::BG_SIDEBAR())
                    .stroke(egui::Stroke::new(1.0, t::BORDER()))
                    .corner_radius(egui::CornerRadius::same(12))
                    .inner_margin(egui::Margin::same(16))
                    .show(ui, |ui| { ui.vertical(|ui| {
                        ui.set_width(full - 32.0);
                        ui.label(RichText::new("Claude sessions").size(12.5).color(t::TEXT_2()));
                        ui.add_space(6.0);
                        if rows.is_empty() {
                            ui.label(RichText::new("No Claude sessions open").color(t::TEXT_3()));
                        }
                        let cols = [0.30, 0.12, 0.11, 0.11, 0.09, 0.09, 0.18];
                        let w = full - 32.0;
                        let header = ["Session", "Cost", "Tokens", "Rate", "Context", "Lines", "Last hour"];
                        ui.horizontal(|ui| {
                            for (i, h) in header.iter().enumerate() {
                                ui.allocate_ui_with_layout(
                                    egui::vec2(w * cols[i] - 8.0, 18.0),
                                    egui::Layout::left_to_right(egui::Align::Center),
                                    |ui| {
                                        ui.set_min_width(w * cols[i] - 8.0);
                                        ui.label(RichText::new(*h).size(11.0).color(t::TEXT_3()))
                                    },
                                );
                            }
                        });
                        for r in &rows {
                            let resp = ui
                                .horizontal(|ui| {
                                    let cell = |ui: &mut egui::Ui, i: usize, text: RichText| {
                                        ui.allocate_ui_with_layout(
                                            egui::vec2(w * cols[i] - 8.0, 30.0),
                                            egui::Layout::left_to_right(egui::Align::Center),
                                            |ui| {
                                                ui.set_min_width(w * cols[i] - 8.0);
                                                ui.add(egui::Label::new(text).truncate())
                                            },
                                        );
                                    };
                                    cell(ui, 0, RichText::new(format!("   {}", r.name)).color(t::TEXT_1()));
                                    let cost = r.cost.map(|v| charts::tween(ui, ("row-cost", r.id), v as f32, reduce));
                                    cell(ui, 1, RichText::new(cost.map(|v| format!("${v:.2}")).unwrap_or("—".into())).color(t::TEXT()));
                                    cell(ui, 2, RichText::new(r.tokens.map(fmt_tokens).unwrap_or("—".into())).color(t::TEXT_2()));
                                    cell(ui, 3, RichText::new(r.burn.map(|b| format!("${b:.2}/h")).unwrap_or("—".into())).color(t::TEXT_2()));
                                    cell(ui, 4, RichText::new(r.ctx.map(|p| format!("{p:.0}%")).unwrap_or("—".into())).color(t::TEXT_2()));
                                    cell(ui, 5, RichText::new(format!("+{} −{}", r.lines.0, r.lines.1)).color(t::TEXT_2()));
                                    let size = egui::vec2(w * cols[6] - 8.0, 22.0);
                                    charts::sparkline(ui, &r.series, (nowf - 3600.0, nowf), None, size, theme::state_color(r.state), |_, y| format!("${y:.2}"));
                                })
                                .response
                                .interact(egui::Sense::click());
                            // State dot, painted over the "●" glyph position.
                            ui.painter().circle_filled(
                                resp.rect.left_center() + egui::vec2(4.0, 0.0),
                                4.0,
                                theme::state_color(r.state),
                            );
                            if resp.clicked() {
                                focus = Some(r.id);
                            }
                        }
                    }); });
            });
        });
        if let Some(id) = focus {
            self.open_session(id);
        }
    }

    fn pane_header(&mut self, ui: &mut egui::Ui, id: PaneId, is_active: bool) {
        let mut allow_clip = None;
        let mut answer: Option<u8> = None;
        let mut actions = vec![];
        {
            let c = self.core.lock();
            let Some(m) = c.sessions.get(&id) else { return };
            let (rect, _) = ui
                .allocate_exact_size(egui::vec2(ui.available_width(), 36.0), egui::Sense::hover());
            window_drag_zone(ui, rect, ("pane-drag", id));
            ui.painter().line_segment(
                [rect.left_bottom(), rect.right_bottom()],
                egui::Stroke::new(1.0, theme::tokens::BORDER()),
            );
            // Right-hand controls get their space first; the title side is
            // clipped to what is left, so narrow panes never overlap.
            let full = rect.shrink2(egui::vec2(16.0, 0.0));
            let mut rui = ui.new_child(
                egui::UiBuilder::new()
                    .max_rect(full)
                    .layout(egui::Layout::right_to_left(egui::Align::Center)),
            );
            // Icons only; model, cost and context are in the status bar.
            {
                let ui = &mut rui;
                ui.spacing_mut().item_spacing.x = 4.0;
                let tip = |label: &str, a: Action| match self.sc(a) {
                    Some(sc) => format!("{label} ({sc})"),
                    None => label.to_string(),
                };
                if kit::icon_button(
                    ui,
                    Icon::PanelRight,
                    &tip(
                        if self.review_open {
                            "Hide Review Pane"
                        } else {
                            "Review Changes"
                        },
                        Action::ToggleReview,
                    ),
                    self.review_open,
                )
                .clicked()
                {
                    actions.push(Action::ToggleReview);
                }
                if kit::icon_button(
                    ui,
                    Icon::Message,
                    &tip(
                        if self.composer_open {
                            "Hide Composer"
                        } else {
                            "Show Composer"
                        },
                        Action::ToggleComposer,
                    ),
                    self.composer_open,
                )
                .clicked()
                {
                    actions.push(Action::ToggleComposer);
                }
                if kit::icon_button(ui, Icon::Search, &tip("Find", Action::Search), false).clicked()
                {
                    actions.push(Action::Search);
                }
                if self.show_thinking
                    && m.is_claude()
                    && kit::icon_button(
                        ui,
                        Icon::Thought,
                        &tip("Claude's Thinking", Action::ToggleThinking),
                        self.thinking_open,
                    )
                    .clicked()
                {
                    actions.push(Action::ToggleThinking);
                }
            }
            let right_w = rui.min_rect().width();
            let left_rect = full.with_max_x((full.max.x - right_w - 16.0).max(full.min.x));
            let mut hui = ui.new_child(
                egui::UiBuilder::new()
                    .max_rect(left_rect)
                    .layout(egui::Layout::left_to_right(egui::Align::Center)),
            );
            hui.set_clip_rect(left_rect.intersect(ui.clip_rect()));
            let ui = &mut hui;
            ui.spacing_mut().item_spacing.x = 10.0;
            let st = m.state();
            if m.is_claude() {
                let label = match m.tracker.turn_elapsed() {
                    Some(t) if st == SessionState::Working => {
                        format!("{} · {}", kit::state_label(st), fmt_dur(t))
                    }
                    _ => kit::state_label(st).to_string(),
                };
                kit::state_pill(ui, &label, theme::state_color(st))
                    .on_hover_text("Time in this turn");
            } else {
                let (label, col) = match (m.command_running, m.last_exit) {
                    (true, _) => ("Running".to_string(), theme::BLUE()),
                    (false, Some(c)) if c != 0 => (format!("Exit {c}"), theme::RED()),
                    _ => ("Shell".to_string(), theme::MUTED()),
                };
                kit::state_pill(ui, &label, col);
            }
            let title_col = if is_active {
                theme::tokens::TEXT()
            } else {
                theme::tokens::TEXT_2()
            };
            ui.label(
                RichText::new(m.display_name())
                    .size(13.0)
                    .strong()
                    .color(title_col),
            )
            .on_hover_text(m.cwd.to_string_lossy());
            if let Some(tag) = c.account_tag(&m.account) {
                let label = c.account(&m.account).map(|a| a.label()).unwrap_or_default();
                kit::dot_label(
                    ui,
                    &tag,
                    kit::avatar_color(c.account_index(&m.account)),
                    theme::tokens::TEXT_3(),
                )
                .on_hover_text(format!("Claude account: {label}"));
            }
            if let Some(b) = &m.branch {
                let (r, _) = ui.allocate_exact_size(egui::vec2(14.0, 14.0), egui::Sense::hover());
                kit::paint_icon(ui, r, Icon::Branch, theme::tokens::TEXT_3());
                ui.add_space(-6.0);
                ui.label(
                    RichText::new(b)
                        .font(FontId::monospace(11.5))
                        .color(theme::tokens::TEXT_3()),
                );
            }
            if m.is_claude() && !m.hooks_injected {
                kit::dot_label(
                    ui,
                    "transcript-only",
                    theme::AMBER(),
                    theme::tokens::TEXT_3(),
                )
                .on_hover_text("Hooks are not injected; state is derived from the transcript.");
            }
        }
        // Callouts under the header.
        let c = self.core.lock();
        if let Some(m) = c.sessions.get(&id) {
            if m.pending_clipboard.is_some() {
                callout(ui, theme::AMBER(), |ui| {
                    ui.label("This program wants to write to your clipboard.");
                    if ui.button("Allow for this session").clicked() {
                        allow_clip = Some(true);
                    }
                    if ui.button("Deny").clicked() {
                        allow_clip = Some(false);
                    }
                });
            }
            if m.state() == SessionState::WaitingPermission {
                let detail = m.attention_detail.clone();
                let prompt = self.permission_prompt(id);
                callout(ui, theme::AMBER(), |ui| {
                    if let Some(choice) = permission_buttons(ui, prompt.as_ref(), detail.as_deref())
                    {
                        answer = Some(choice);
                    }
                });
            }
        }
        drop(c);
        if let Some(n) = answer {
            self.answer_permission(id, n);
        }
        if let Some(allow) = allow_clip {
            let mut c = self.core.lock();
            if let Some(m) = c.sessions.get_mut(&id) {
                m.clipboard_allowed = Some(allow);
                if let (true, Some(t)) = (allow, m.pending_clipboard.take()) {
                    self.ctx.copy_text(t);
                }
                m.pending_clipboard = None;
            }
        }
        if !actions.is_empty() {
            self.active = Some(id);
        }
        for a in actions {
            self.run(a);
        }
    }

    fn pane_ui(&mut self, ui: &mut egui::Ui, id: PaneId, overlay_open: bool) {
        let is_active = self.active == Some(id);
        self.pane_header(ui, id, is_active);
        let is_claude = self
            .core
            .lock()
            .sessions
            .get(&id)
            .is_some_and(|m| m.is_claude());
        let request_focus = self.active == Some(id) && self.focus_terminal;
        // Search bar
        let mut search_action = None;
        if let Some(e) = self.panes.get_mut(&id)
            && let Some(s) = e.view.search.as_mut()
        {
            egui::Frame::new()
                .fill(theme::tokens::BG_ELEVATED())
                .stroke(egui::Stroke::new(1.0, theme::tokens::BORDER()))
                .corner_radius(egui::CornerRadius::same(8))
                .inner_margin(egui::Margin::symmetric(10, 4))
                .outer_margin(egui::Margin::symmetric(10, 6))
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 4.0;
                        let (ir, _) =
                            ui.allocate_exact_size(egui::vec2(16.0, 16.0), egui::Sense::hover());
                        kit::paint_icon(ui, ir, Icon::Search, theme::tokens::TEXT_3());
                        let r = ui.add(
                            egui::TextEdit::singleline(&mut s.query)
                                .frame(egui::Frame::NONE)
                                .desired_width(260.0)
                                .hint_text("Find in scrollback (regex)"),
                        );
                        if s.focus_requested {
                            r.request_focus();
                            s.focus_requested = false;
                        }
                        if r.changed() {
                            search_action = Some(0);
                        }
                        let enter = r.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
                        if enter {
                            search_action = Some(-1);
                            r.request_focus();
                        }
                        ui.label(
                            RichText::new(&s.status)
                                .size(11.5)
                                .color(theme::tokens::TEXT_3()),
                        );
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if kit::icon_button(ui, Icon::Close, "Close (Esc)", false).clicked()
                                || (r.has_focus() && ui.input(|i| i.key_pressed(Key::Escape)))
                            {
                                search_action = Some(9);
                            }
                            if ui.small_button("Next").clicked() {
                                search_action = Some(1);
                            }
                            if ui.small_button("Previous").on_hover_text("Enter").clicked() {
                                search_action = Some(-1);
                            }
                        });
                    });
                });
        }
        if let (Some(a), Some(e)) = (search_action, self.panes.get_mut(&id)) {
            match a {
                0 => term_view::invalidate_search(&mut e.view),
                9 => {
                    e.view.search = None;
                    self.focus_terminal = true;
                }
                d => term_view::search_step(&e.pane, &mut e.view, d > 0),
            }
        }
        let searching = self.panes.get(&id).is_some_and(|e| e.view.search.is_some());
        let opts = ViewOptions {
            font: self.font(),
            bold_font: self.bold_font(),
            ligatures: self.ligatures,
            claude_pane: is_claude,
            option_as_meta: self.option_as_meta,
            request_focus: request_focus && !searching,
            keyboard_blocked: overlay_open,
            hide_claude_input: !self.show_claude_input,
        };
        let Some(e) = self.panes.get_mut(&id) else {
            return;
        };
        let out = term_view::show(ui, &e.pane, &mut e.view, &opts);
        if request_focus {
            self.focus_terminal = false;
        }
        if out.has_focus && self.active != Some(id) {
            self.active = Some(id);
        }
        if let Some(t) = out.copy {
            self.ctx.copy_text(t);
        }
        if let Some(url) = out.open_url {
            let cwd = self.core.lock().sessions.get(&id).map(|m| m.cwd.clone());
            self.open_link(&url, cwd.as_deref());
        }
        if let Some(p) = out.paste_for_review {
            self.paste_review = Some((id, p));
        }
        if let Some(text) = out.redirect {
            self.composer_open = true;
            self.composer.insert_text(&text);
        }
        if out.typed {
            let mut c = self.core.lock();
            let tr = c
                .sessions
                .get_mut(&id)
                .and_then(|m| m.tracker.acknowledge());
            c.apply(id, tr);
        }
        if let Some(cmd) = out.menu {
            self.active = Some(id);
            match cmd {
                term_view::TermMenu::Paste => {
                    // Through the normal paste path (bracketed, risk check).
                    self.focus_terminal = true;
                    self.injected
                        .extend(crate::menu::edit_events(crate::menu::Edit::Paste));
                    self.ctx.request_repaint();
                }
                term_view::TermMenu::Find => self.run(Action::Search),
                term_view::TermMenu::SplitRight => self.run(Action::SplitRight),
                term_view::TermMenu::SplitDown => self.run(Action::SplitDown),
            }
        }
    }

    fn empty_state(&mut self, ui: &mut egui::Ui) {
        let mut actions = vec![];
        let rect = ui.available_rect_before_wrap();
        window_drag_zone(
            ui,
            egui::Rect::from_min_size(rect.min, egui::vec2(rect.width(), 40.0)),
            "empty-drag",
        );
        let w = 360.0;
        let col = egui::Rect::from_center_size(rect.center(), egui::vec2(w, 300.0));
        let mut cui = ui.new_child(
            egui::UiBuilder::new()
                .max_rect(col)
                .layout(egui::Layout::top_down(egui::Align::Center)),
        );
        let (r, _) = cui.allocate_exact_size(egui::vec2(44.0, 44.0), egui::Sense::hover());
        kit::paint_icon(&cui, r, Icon::Sparkle, theme::tokens::ACCENT_HOVER());
        cui.add_space(8.0);
        cui.label(
            RichText::new("Start a session")
                .size(20.0)
                .color(theme::tokens::TEXT()),
        );
        cui.label(
            RichText::new(
                "Run Claude Code with attention tracking, worktrees and review built in.",
            )
            .size(13.0)
            .color(theme::tokens::TEXT_2()),
        );
        cui.add_space(16.0);
        let sc = self.sc(Action::NewClaude);
        if kit::primary_button(
            &mut cui,
            Some(Icon::Sparkle),
            "New Claude session",
            sc.as_deref(),
            true,
        )
        .clicked()
        {
            actions.push(Action::NewClaude);
        }
        cui.add_space(4.0);
        for (icon, label, a) in [
            (Icon::Terminal, "New shell", Action::NewShell),
            (Icon::Clock, "Resume a session", Action::History),
            (Icon::Check, "New flow", Action::NewFlow),
            (Icon::Fork, "Fan out tasks", Action::FanOut),
        ] {
            let sc = self.sc(a);
            if kit::ghost_button(&mut cui, icon, label, sc.as_deref()).clicked() {
                actions.push(a);
            }
        }
        for a in actions {
            self.run(a);
        }
    }

    fn panes_area(&mut self, ui: &mut egui::Ui, overlay_open: bool) {
        if self.tabs.is_empty() {
            self.empty_state(ui);
            return;
        }
        let tab = &self.tabs[self.active_tab];
        let ids = tab.panes.clone();
        let vertical = tab.vertical;
        let rect = ui.available_rect_before_wrap();
        let n = ids.len() as f32;
        let gap = 1.0;
        for (i, id) in ids.iter().enumerate() {
            let r = if vertical {
                let h = rect.height() / n;
                egui::Rect::from_min_size(
                    rect.min + egui::vec2(0.0, h * i as f32),
                    egui::vec2(rect.width(), h - gap),
                )
            } else {
                let w = rect.width() / n;
                egui::Rect::from_min_size(
                    rect.min + egui::vec2(w * i as f32, 0.0),
                    egui::vec2(w - gap, rect.height()),
                )
            };
            if i > 0 {
                let (a, b) = if vertical {
                    (
                        r.left_top() - egui::vec2(0.0, gap),
                        r.right_top() - egui::vec2(0.0, gap),
                    )
                } else {
                    (
                        r.left_top() - egui::vec2(gap, 0.0),
                        r.left_bottom() - egui::vec2(gap, 0.0),
                    )
                };
                ui.painter()
                    .line_segment([a, b], egui::Stroke::new(1.0, theme::tokens::BORDER()));
            }
            let mut child = ui.new_child(egui::UiBuilder::new().max_rect(r).id_salt(("pane", *id)));
            self.pane_ui(&mut child, *id, overlay_open);
        }
        ui.advance_cursor_after_rect(rect);
    }

    /// One session's facts for the board, list and details panel.
    fn card_info(&self, id: PaneId) -> Option<CardInfo> {
        let c = self.core.lock();
        let m = c.sessions.get(&id)?;
        let st = m.state();
        let claude = m.is_claude();
        let lane = if !claude {
            if m.command_running {
                Lane::Working
            } else {
                Lane::Done
            }
        } else {
            match st {
                SessionState::WaitingPermission
                | SessionState::WaitingInput
                | SessionState::Error => Lane::NeedsYou,
                SessionState::Starting | SessionState::Working => Lane::Working,
                _ => Lane::Done,
            }
        };
        Some(CardInfo {
            id,
            name: m.display_name(),
            st,
            claude,
            lane,
            detail: m.attention_detail.clone(),
            branch: m.branch.clone(),
            folder: short_path(&m.cwd.to_string_lossy()),
            model: m.status.model.clone().or_else(|| m.stats.model.clone()),
            cost: m.status.cost_usd,
            account: c.account_tag(&m.account),
            steps: m.steps.iter().rev().take(14).rev().cloned().collect(),
            started: m.started,
        })
    }

    /// The overview: every session as a board, a list, or live previews.
    fn grid(&mut self, ui: &mut egui::Ui) {
        use theme::tokens as t;
        let rect = ui.available_rect_before_wrap();
        window_drag_zone(
            ui,
            egui::Rect::from_min_size(rect.min, egui::vec2(rect.width(), 40.0)),
            "grid-drag",
        );
        let ids = self.ordered_panes();
        let cards: Vec<CardInfo> = ids.iter().filter_map(|id| self.card_info(*id)).collect();
        if self.board_pick.is_some_and(|p| !ids.contains(&p)) {
            self.board_pick = None;
        }
        ui.add_space(12.0);
        ui.horizontal(|ui| {
            ui.add_space(20.0);
            ui.label(
                RichText::new("All sessions")
                    .size(15.0)
                    .strong()
                    .color(t::TEXT()),
            );
            ui.add_space(6.0);
            ui.label(
                RichText::new(cards.len().to_string())
                    .size(12.0)
                    .color(t::TEXT_3()),
            );
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.add_space(20.0);
                crate::review::seg(
                    ui,
                    "board-view",
                    &mut self.board_view,
                    &[
                        (BoardView::Board, "Board"),
                        (BoardView::List, "List"),
                        (BoardView::Sessions, "Sessions"),
                    ],
                );
            });
        });
        ui.add_space(12.0);
        if self.board_view != BoardView::Sessions {
            self.flow_cards(ui);
        }
        let mut open = None;
        let mut answer: Option<(PaneId, u8)> = None;
        let body = ui.available_rect_before_wrap();
        let show_details = self.board_view != BoardView::Sessions && self.board_pick.is_some();
        let details_w = 360.0;
        let main = if show_details {
            egui::Rect::from_min_max(body.min, egui::pos2(body.max.x - details_w, body.max.y))
        } else {
            body
        };
        let mut mu = ui.new_child(egui::UiBuilder::new().max_rect(main).id_salt("board-main"));
        match self.board_view {
            BoardView::Board => self.board_columns(&mut mu, &cards, &mut open, &mut answer),
            BoardView::List => self.board_list(&mut mu, &cards, &mut open),
            BoardView::Sessions => self.session_previews(&mut mu, &ids, &mut open),
        }
        if show_details && let Some(info) = cards.iter().find(|c| Some(c.id) == self.board_pick) {
            let r = egui::Rect::from_min_max(egui::pos2(main.max.x, body.min.y), body.max);
            ui.painter().rect_filled(r, 0.0, t::BG_SIDEBAR());
            ui.painter().line_segment(
                [r.left_top(), r.left_bottom()],
                egui::Stroke::new(1.0, t::BORDER()),
            );
            let mut du = ui.new_child(
                egui::UiBuilder::new()
                    .max_rect(r.shrink2(egui::vec2(18.0, 4.0)))
                    .id_salt("board-details"),
            );
            self.board_details(&mut du, info, &mut open, &mut answer);
        }
        ui.advance_cursor_after_rect(body);
        if let Some((id, n)) = answer {
            self.answer_permission(id, n);
        }
        if let Some(id) = open {
            self.open_session(id);
        }
    }

    fn board_columns(
        &mut self,
        ui: &mut egui::Ui,
        cards: &[CardInfo],
        open: &mut Option<PaneId>,
        answer: &mut Option<(PaneId, u8)>,
    ) {
        use theme::tokens as t;
        let area = ui
            .available_rect_before_wrap()
            .shrink2(egui::vec2(20.0, 0.0));
        let gap = 14.0;
        let w = (area.width() - gap * 2.0) / 3.0;
        for (i, (lane, title, color)) in [
            (Lane::NeedsYou, "Needs you", theme::AMBER()),
            (Lane::Working, "Working", theme::BLUE()),
            (Lane::Done, "Done", theme::GREEN()),
        ]
        .into_iter()
        .enumerate()
        {
            let col = egui::Rect::from_min_size(
                area.min + egui::vec2(i as f32 * (w + gap), 0.0),
                egui::vec2(w, area.height()),
            );
            ui.painter()
                .rect_filled(col, egui::CornerRadius::same(10), t::BG_SIDEBAR());
            let mut cu = ui.new_child(
                egui::UiBuilder::new()
                    .max_rect(col.shrink(10.0))
                    .id_salt(("lane", i))
                    .layout(egui::Layout::top_down(egui::Align::Min)),
            );
            let in_lane: Vec<&CardInfo> = cards.iter().filter(|c| c.lane == lane).collect();
            cu.horizontal(|ui| {
                let (r, _) = ui.allocate_exact_size(egui::vec2(8.0, 8.0), egui::Sense::hover());
                ui.painter().circle_filled(r.center(), 3.5, color);
                ui.label(RichText::new(title).size(12.5).strong().color(t::TEXT()));
                ui.label(
                    RichText::new(in_lane.len().to_string())
                        .size(12.0)
                        .color(t::TEXT_3()),
                );
            });
            cu.add_space(8.0);
            egui::ScrollArea::vertical()
                .id_salt(("lane-scroll", i))
                .auto_shrink([false, false])
                .show(&mut cu, |ui| {
                    if in_lane.is_empty() {
                        ui.add_space(6.0);
                        ui.label(
                            RichText::new(match lane {
                                Lane::NeedsYou => "Nothing waiting on you",
                                Lane::Working => "Nothing running",
                                Lane::Done => "Nothing finished yet",
                            })
                            .size(12.0)
                            .color(t::TEXT_3()),
                        );
                    }
                    for c in in_lane {
                        self.board_card(ui, c, open, answer);
                        ui.add_space(8.0);
                    }
                });
        }
        ui.advance_cursor_after_rect(area);
    }

    fn board_card(
        &mut self,
        ui: &mut egui::Ui,
        c: &CardInfo,
        open: &mut Option<PaneId>,
        answer: &mut Option<(PaneId, u8)>,
    ) {
        use theme::tokens as t;
        let picked = self.board_pick == Some(c.id);
        let prompt = (c.st == SessionState::WaitingPermission)
            .then(|| self.permission_prompt(c.id))
            .flatten();
        let frame = egui::Frame::new()
            .fill(t::BG_MAIN())
            .stroke(egui::Stroke::new(
                1.0,
                if picked { t::ACCENT() } else { t::BORDER() },
            ))
            .corner_radius(egui::CornerRadius::same(8))
            .inner_margin(egui::Margin::same(12));
        // The card's own click area sits under its buttons.
        let inner = ui.scope_builder(
            egui::UiBuilder::new()
                .id_salt(("card", c.id))
                .sense(egui::Sense::click()),
            |ui| {
                frame.show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal(|ui| {
                        let label = if c.claude {
                            kit::state_label(c.st)
                        } else {
                            "Shell"
                        };
                        kit::state_pill(ui, label, theme::state_color(c.st));
                        let g = kit::elide(
                            ui,
                            &c.name,
                            FontId::proportional(13.0),
                            t::TEXT(),
                            ui.available_width() - 4.0,
                        );
                        ui.label(g);
                    });
                    ui.add_space(2.0);
                    let mut sub = vec![c.folder.clone()];
                    if let Some(b) = &c.branch {
                        sub.push(b.clone());
                    }
                    let g = kit::elide(
                        ui,
                        &sub.join(" · "),
                        FontId::proportional(11.5),
                        t::TEXT_3(),
                        ui.available_width(),
                    );
                    ui.label(g);
                    // The latest activity, live.
                    let latest = c
                        .steps
                        .iter()
                        .rev()
                        .find(|s| !matches!(s.kind, StepKind::ThinkingHidden))
                        .map(|s| s.text.lines().next().unwrap_or("").to_string())
                        .or_else(|| c.detail.clone());
                    if let Some(l) = latest.filter(|l| !l.trim().is_empty()) {
                        ui.add_space(6.0);
                        let g = kit::elide(
                            ui,
                            l.trim(),
                            FontId::monospace(11.0),
                            t::TEXT_2(),
                            ui.available_width(),
                        );
                        ui.label(g);
                    }
                    if let Some(p) = &prompt {
                        ui.add_space(8.0);
                        if let Some(req) = p.request.last() {
                            let g = kit::elide(
                                ui,
                                req,
                                FontId::monospace(11.5),
                                t::TEXT_1(),
                                ui.available_width(),
                            );
                            ui.label(g);
                            ui.add_space(4.0);
                        }
                        ui.horizontal(|ui| {
                            if let Some(n) = p.approve_option()
                                && kit::primary_button(
                                    ui,
                                    Some(Icon::Check),
                                    "Approve",
                                    None,
                                    false,
                                )
                                .clicked()
                            {
                                *answer = Some((c.id, n));
                            }
                            if let Some(n) = p.deny_option()
                                && kit::secondary_button(ui, None, "Deny").clicked()
                            {
                                *answer = Some((c.id, n));
                            }
                        });
                    }
                    if let Some(cost) = c.cost.filter(|x| *x > 0.0) {
                        ui.add_space(4.0);
                        ui.label(
                            RichText::new(format!("${cost:.2}"))
                                .size(11.0)
                                .color(t::TEXT_3()),
                        );
                    }
                })
            },
        );
        let resp = inner.response;
        if resp.double_clicked() {
            *open = Some(c.id);
        } else if resp.clicked() {
            self.board_pick = if picked { None } else { Some(c.id) };
        }
    }

    fn board_list(&mut self, ui: &mut egui::Ui, cards: &[CardInfo], open: &mut Option<PaneId>) {
        use theme::tokens as t;
        let area = ui
            .available_rect_before_wrap()
            .shrink2(egui::vec2(20.0, 0.0));
        let mut lu = ui.new_child(egui::UiBuilder::new().max_rect(area).id_salt("board-list"));
        let cols: [(&str, f32); 6] = [
            ("", 0.13),
            ("Session", 0.27),
            ("Folder", 0.22),
            ("Branch", 0.16),
            ("Model", 0.12),
            ("Cost", 0.10),
        ];
        let w = area.width();
        let row = |ui: &mut egui::Ui,
                   cells: [(String, egui::Color32); 6],
                   first: Option<SessionState>,
                   selected: bool| {
            let (r, resp) = ui.allocate_exact_size(egui::vec2(w, 36.0), egui::Sense::click());
            if selected {
                ui.painter().rect_filled(r, 4.0, t::ACTIVE());
            } else if first.is_some() && resp.hovered() {
                ui.painter().rect_filled(r, 4.0, t::HOVER());
            }
            let mut x = r.min.x + 10.0;
            for (i, ((text, color), (_, frac))) in cells.into_iter().zip(cols).enumerate() {
                let cw = w * frac - 10.0;
                if i == 0
                    && let Some(st) = first
                {
                    ui.painter().circle_filled(
                        egui::pos2(x + 4.0, r.center().y),
                        3.5,
                        theme::state_color(st),
                    );
                    let g = kit::elide(ui, &text, FontId::proportional(12.0), color, cw - 14.0);
                    ui.painter().galley(
                        egui::pos2(x + 14.0, r.center().y - g.size().y / 2.0),
                        g,
                        color,
                    );
                } else {
                    let g = kit::elide(ui, &text, FontId::proportional(12.0), color, cw);
                    ui.painter()
                        .galley(egui::pos2(x, r.center().y - g.size().y / 2.0), g, color);
                }
                x += w * frac;
            }
            ui.painter().line_segment(
                [r.left_bottom(), r.right_bottom()],
                egui::Stroke::new(1.0, t::BORDER()),
            );
            (r, resp)
        };
        let head = cols.map(|(h, _)| (h.to_string(), t::TEXT_3()));
        row(&mut lu, head, None, false);
        egui::ScrollArea::vertical()
            .auto_shrink([false, false])
            .show(&mut lu, |ui| {
                ui.spacing_mut().item_spacing.y = 0.0;
                for c in cards {
                    let label = if c.claude {
                        kit::state_label(c.st)
                    } else {
                        "Shell"
                    };
                    let (_, resp) = row(
                        ui,
                        [
                            (label.to_string(), t::TEXT_2()),
                            (c.name.clone(), t::TEXT()),
                            (c.folder.clone(), t::TEXT_2()),
                            (c.branch.clone().unwrap_or_default(), t::TEXT_2()),
                            (c.model.clone().unwrap_or_default(), t::TEXT_2()),
                            (
                                c.cost.map(|x| format!("${x:.2}")).unwrap_or_default(),
                                t::TEXT_2(),
                            ),
                        ],
                        Some(c.st),
                        self.board_pick == Some(c.id),
                    );
                    if resp.double_clicked() {
                        *open = Some(c.id);
                    } else if resp.clicked() {
                        self.board_pick = Some(c.id);
                    }
                }
            });
    }

    fn board_details(
        &mut self,
        ui: &mut egui::Ui,
        c: &CardInfo,
        open: &mut Option<PaneId>,
        answer: &mut Option<(PaneId, u8)>,
    ) {
        use theme::tokens as t;
        ui.horizontal(|ui| {
            let label = if c.claude {
                kit::state_label(c.st)
            } else {
                "Shell"
            };
            kit::state_pill(ui, label, theme::state_color(c.st));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if kit::icon_button(ui, Icon::Close, "Close details", false).clicked() {
                    self.board_pick = None;
                }
            });
        });
        ui.add_space(6.0);
        ui.label(RichText::new(&c.name).size(16.0).strong().color(t::TEXT()));
        ui.add_space(8.0);
        let mut facts = vec![("Folder", c.folder.clone())];
        if let Some(b) = &c.branch {
            facts.push(("Branch", b.clone()));
        }
        if let Some(m) = &c.model {
            facts.push(("Model", m.clone()));
        }
        if let Some(a) = &c.account {
            facts.push(("Account", a.clone()));
        }
        if let Some(x) = c.cost {
            facts.push(("Cost", format!("${x:.2}")));
        }
        facts.push(("Running for", fmt_elapsed(c.started.elapsed())));
        for (k, v) in facts {
            ui.horizontal(|ui| {
                ui.allocate_ui_with_layout(
                    egui::vec2(84.0, 18.0),
                    egui::Layout::left_to_right(egui::Align::Center),
                    |ui| {
                        ui.set_min_width(84.0);
                        ui.label(RichText::new(k).size(12.0).color(t::TEXT_3()));
                    },
                );
                let g = kit::elide(
                    ui,
                    &v,
                    FontId::proportional(12.0),
                    t::TEXT_1(),
                    ui.available_width(),
                );
                ui.label(g);
            });
        }
        ui.add_space(10.0);
        ui.horizontal(|ui| {
            if kit::primary_button(ui, Some(Icon::Terminal), "Open session", None, false).clicked()
            {
                *open = Some(c.id);
            }
        });
        if c.st == SessionState::WaitingPermission {
            ui.add_space(12.0);
            let prompt = self.permission_prompt(c.id);
            egui::Frame::new()
                .fill(theme::AMBER().gamma_multiply(0.08))
                .stroke(egui::Stroke::new(1.0, theme::AMBER().gamma_multiply(0.5)))
                .corner_radius(egui::CornerRadius::same(8))
                .inner_margin(egui::Margin::same(10))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    if let Some(n) = permission_buttons(ui, prompt.as_ref(), c.detail.as_deref()) {
                        *answer = Some((c.id, n));
                    }
                });
        }
        ui.add_space(14.0);
        ui.label(
            RichText::new("Activity")
                .size(12.0)
                .strong()
                .color(t::TEXT_2()),
        );
        ui.add_space(4.0);
        egui::ScrollArea::vertical()
            .id_salt("details-activity")
            .stick_to_bottom(true)
            .auto_shrink([false, false])
            .show(ui, |ui| {
                if c.steps.is_empty() {
                    ui.label(
                        RichText::new(if c.claude {
                            "Nothing yet"
                        } else {
                            "Shell sessions show their output in the Sessions view"
                        })
                        .size(12.0)
                        .color(t::TEXT_3()),
                    );
                }
                for s in &c.steps {
                    let (icon, color) = match s.kind {
                        StepKind::Prompt => (Icon::Quote, t::TEXT()),
                        StepKind::Reply => (Icon::Sparkle, t::TEXT_1()),
                        StepKind::Tool => (Icon::Terminal, t::TEXT_2()),
                        StepKind::Thinking | StepKind::ThinkingHidden => continue,
                    };
                    ui.horizontal_top(|ui| {
                        let (r, _) =
                            ui.allocate_exact_size(egui::vec2(14.0, 16.0), egui::Sense::hover());
                        kit::paint_icon(ui, r, icon, t::TEXT_3());
                        let text: String = s.text.trim().chars().take(400).collect();
                        ui.add(
                            egui::Label::new(RichText::new(text).size(12.0).color(color)).wrap(),
                        );
                    });
                    ui.add_space(6.0);
                }
            });
    }

    /// Live terminal previews of every session.
    fn session_previews(&mut self, ui: &mut egui::Ui, ids: &[PaneId], open: &mut Option<PaneId>) {
        let cols = ((ids.len() as f32).sqrt().ceil() as usize).clamp(1, 4);
        let gap = 12.0;
        let w = ((ui.available_width() - 32.0 - gap * (cols as f32 - 1.0)) / cols as f32)
            .clamp(220.0, 560.0);
        let mut focus = None;
        egui::ScrollArea::vertical().show(ui, |ui| {
            for chunk in ids.chunks(cols) {
                ui.horizontal(|ui| {
                    ui.add_space(16.0);
                    ui.spacing_mut().item_spacing.x = gap;
                    for id in chunk {
                        let (name, st, detail, branch, is_claude) = {
                            let c = self.core.lock();
                            let Some(m) = c.sessions.get(id) else {
                                continue;
                            };
                            (
                                m.display_name(),
                                m.state(),
                                m.attention_detail.clone(),
                                m.branch.clone(),
                                m.is_claude(),
                            )
                        };
                        let lines = self
                            .panes
                            .get(id)
                            .map(|e| term_view::screen_text(&e.pane, 12))
                            .unwrap_or_default();
                        let (r, resp) =
                            ui.allocate_exact_size(egui::vec2(w, 250.0), egui::Sense::click());
                        let hovered = resp.hovered();
                        let p = ui.painter();
                        p.rect(
                            r,
                            egui::CornerRadius::same(10),
                            theme::tokens::BG_SIDEBAR(),
                            egui::Stroke::new(
                                1.0,
                                if hovered {
                                    theme::state_color(st)
                                } else {
                                    theme::tokens::BORDER()
                                },
                            ),
                            egui::StrokeKind::Inside,
                        );
                        let mut cu = ui.new_child(
                            egui::UiBuilder::new()
                                .max_rect(r.shrink(12.0))
                                .layout(egui::Layout::top_down(egui::Align::Min)),
                        );
                        cu.horizontal(|ui| {
                            let label = if is_claude {
                                kit::state_label(st)
                            } else {
                                "Shell"
                            };
                            kit::state_pill(ui, label, theme::state_color(st));
                            let g = kit::elide(
                                ui,
                                &name,
                                egui::FontId::proportional(13.0),
                                theme::tokens::TEXT(),
                                ui.available_width() - 8.0,
                            );
                            ui.label(g);
                        });
                        let sub = match (&detail, &branch) {
                            (Some(d), _) if st.needs_attention() => d.clone(),
                            (_, Some(b)) => b.clone(),
                            _ => String::new(),
                        };
                        cu.label(
                            RichText::new(sub)
                                .size(11.5)
                                .color(if st.needs_attention() {
                                    theme::AMBER()
                                } else {
                                    theme::tokens::TEXT_3()
                                }),
                        );
                        let preview = cu.available_rect_before_wrap();
                        cu.painter().rect_filled(
                            preview,
                            egui::CornerRadius::same(6),
                            theme::tokens::BG_MAIN(),
                        );
                        let mut y = preview.min.y + 6.0;
                        for l in lines {
                            if y > preview.max.y - 12.0 {
                                break;
                            }
                            let g = kit::elide(
                                &cu,
                                &l,
                                egui::FontId::monospace(10.5),
                                theme::tokens::TEXT_2(),
                                preview.width() - 16.0,
                            );
                            cu.painter().galley(
                                egui::pos2(preview.min.x + 8.0, y),
                                g,
                                theme::tokens::TEXT_2(),
                            );
                            y += 14.0;
                        }
                        if resp.clicked() {
                            focus = Some(*id);
                        }
                    }
                });
                ui.add_space(gap);
            }
        });
        if let Some(id) = focus {
            *open = Some(id);
        }
    }

    /// After a crash: offer to open a prefilled GitHub issue (opt-in).
    fn crash_sheet(&mut self, ctx: &egui::Context) {
        use theme::tokens as t;
        let Some(path) = self.crashes.last().cloned() else {
            return;
        };
        let report = std::fs::read_to_string(&path).unwrap_or_default();
        let mut choice = None;
        let mut dont_ask = false;
        egui::Modal::new(egui::Id::new("crash-sheet"))
            .frame(kit::floating_frame().inner_margin(egui::Margin::same(22)))
            .show(ctx, |ui| {
                ui.set_width(560.0);
                ui.label(
                    RichText::new("Promptly quit unexpectedly last time")
                        .size(16.0)
                        .strong()
                        .color(t::TEXT()),
                );
                ui.add_space(4.0);
                ui.label(
                    RichText::new(
                        "You can report it as a GitHub issue. You'll see the issue before \
                         anything is posted; nothing is sent from here.",
                    )
                    .size(12.5)
                    .color(t::TEXT_2()),
                );
                ui.add_space(10.0);
                egui::Frame::new()
                    .fill(t::BG_MAIN())
                    .corner_radius(egui::CornerRadius::same(6))
                    .inner_margin(egui::Margin::same(10))
                    .show(ui, |ui| {
                        egui::ScrollArea::vertical()
                            .max_height(220.0)
                            .show(ui, |ui| {
                                ui.set_width(ui.available_width());
                                ui.label(
                                    RichText::new(&report)
                                        .monospace()
                                        .size(11.0)
                                        .color(t::TEXT_2()),
                                );
                            });
                    });
                ui.add_space(12.0);
                ui.horizontal(|ui| {
                    ui.checkbox(&mut dont_ask, "Don't ask again");
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if kit::primary_button(ui, None, "Report on GitHub…", None, false).clicked()
                        {
                            choice = Some(true);
                        }
                        if kit::secondary_button(ui, None, "Not now").clicked() {
                            choice = Some(false);
                        }
                    });
                });
            });
        let Some(report_it) = choice else {
            return;
        };
        if report_it {
            open_external(&promptly_core::crash::issue_url(
                promptly_core::update::REPO,
                &report,
            ));
        }
        // One sheet per launch: older reports are dismissed with it.
        promptly_core::crash::dismiss(&std::mem::take(&mut self.crashes));
        if dont_ask {
            self.crash_ask_off = true;
            self.save_prefs();
        }
    }

    fn overlays(&mut self, ctx: &egui::Context) {
        self.crash_sheet(ctx);
        // Command palette
        if let Some(p) = self.palette.as_mut() {
            let mut run = None;
            let mut close = false;
            let shortcuts = self.shortcuts.clone();
            let modal = egui::Modal::new(egui::Id::new("palette"))
                .frame(kit::floating_frame())
                .show(ctx, |ui| {
                    ui.set_width(560.0);
                    let q = p.query.to_ascii_lowercase();
                    let matches: Vec<_> = ACTIONS
                        .iter()
                        .filter(|(a, _, label, _)| {
                            *a != Action::Palette
                                && crate::composer::fuzzy(&label.to_ascii_lowercase(), &q)
                        })
                        .collect();
                    ui.input_mut(|i| {
                        if i.consume_key(Modifiers::NONE, Key::ArrowDown) {
                            p.sel = (p.sel + 1).min(matches.len().saturating_sub(1));
                        }
                        if i.consume_key(Modifiers::NONE, Key::ArrowUp) {
                            p.sel = p.sel.saturating_sub(1);
                        }
                        if i.consume_key(Modifiers::NONE, Key::Escape) {
                            close = true;
                        }
                        if i.consume_key(Modifiers::NONE, Key::Enter) {
                            run = matches.get(p.sel).map(|m| m.0);
                        }
                    });
                    search_field(ui, &mut p.query, "Type a command…");
                    ui.add_space(6.0);
                    p.sel = p.sel.min(matches.len().saturating_sub(1));
                    egui::ScrollArea::vertical()
                        .max_height(360.0)
                        .show(ui, |ui| {
                            ui.spacing_mut().item_spacing.y = 1.0;
                            if matches.is_empty() {
                                ui.label(
                                    RichText::new("No matching commands")
                                        .color(theme::tokens::TEXT_3()),
                                );
                            }
                            for (i, (a, _, label, _)) in matches.iter().enumerate() {
                                let sc = shortcuts
                                    .iter()
                                    .find(|(x, _)| x == a)
                                    .map(|(_, s)| ctx.format_shortcut(s));
                                if list_item(ui, label, None, sc.as_deref(), i == p.sel).clicked() {
                                    run = Some(*a);
                                }
                            }
                        });
                    ui.add_space(4.0);
                    footer_hints(ui, &[("↑↓", "navigate"), ("↵", "run"), ("esc", "close")]);
                });
            if modal.should_close() {
                close = true;
            }
            if close || run.is_some() {
                self.palette = None;
                self.focus_terminal = true;
            }
            if let Some(a) = run {
                self.run(a);
            }
        }

        // History / resume picker
        if let Some(h) = self.history.as_mut() {
            let mut pick = None;
            let mut close = false;
            let modal = egui::Modal::new(egui::Id::new("history"))
                .frame(kit::floating_frame())
                .show(ctx, |ui| {
                    ui.set_width(640.0);
                    ui.input_mut(|i| {
                        if i.consume_key(Modifiers::NONE, Key::ArrowDown) {
                            h.sel = (h.sel + 1).min(h.results.len().saturating_sub(1));
                        }
                        if i.consume_key(Modifiers::NONE, Key::ArrowUp) {
                            h.sel = h.sel.saturating_sub(1);
                        }
                        if i.consume_key(Modifiers::NONE, Key::Escape) {
                            close = true;
                        }
                        if i.consume_key(Modifiers::NONE, Key::Enter) {
                            pick = h.results.get(h.sel).cloned();
                        }
                    });
                    if search_field(
                        ui,
                        &mut h.query,
                        "Search past Claude sessions by text or folder",
                    )
                    .changed()
                    {
                        h.dirty = true;
                        h.sel = 0;
                    }
                    if h.dirty
                        && let Some(idx) = self.index.lock().as_ref()
                    {
                        h.results = idx.search(&h.query, 50).unwrap_or_default();
                        h.dirty = false;
                    }
                    ui.add_space(6.0);
                    if self.index.lock().is_none() {
                        ui.label(
                            RichText::new("Indexing transcripts…").color(theme::tokens::TEXT_3()),
                        );
                    } else if h.results.is_empty() {
                        ui.label(RichText::new("No sessions found").color(theme::tokens::TEXT_3()));
                    }
                    let accounts = self.core.lock().accounts.clone();
                    egui::ScrollArea::vertical()
                        .max_height(420.0)
                        .show(ui, |ui| {
                            ui.spacing_mut().item_spacing.y = 1.0;
                            for (i, rec) in h.results.iter().enumerate() {
                                let date = rec
                                    .last_timestamp
                                    .get(..16)
                                    .unwrap_or(&rec.last_timestamp)
                                    .replace('T', " ");
                                let title = if rec.first_prompt.is_empty() {
                                    "(no prompt)"
                                } else {
                                    rec.first_prompt.as_str()
                                };
                                let mut sub = format!(
                                    "{}  ·  {date}  ·  {} turns",
                                    short_path(&rec.cwd),
                                    rec.turns
                                );
                                if let Some(tag) = accounts
                                    .iter()
                                    .find(|a| a.owns(&rec.path))
                                    .filter(|_| accounts.len() > 1)
                                    .map(|a| a.short_label())
                                {
                                    sub = format!("{sub}  ·  {tag}");
                                }
                                if list_item(ui, title, Some(&sub), None, i == h.sel).clicked() {
                                    pick = Some(rec.clone());
                                }
                            }
                        });
                    ui.add_space(4.0);
                    footer_hints(ui, &[("↑↓", "navigate"), ("↵", "resume"), ("esc", "close")]);
                });
            if modal.should_close() {
                close = true;
            }
            if let Some(rec) = pick {
                self.history = None;
                let cwd = PathBuf::from(&rec.cwd);
                if cwd.is_dir() {
                    // Resume under the account that owns the transcript.
                    let account = self
                        .core
                        .lock()
                        .accounts
                        .iter()
                        .find(|a| a.owns(&rec.path))
                        .map(|a| a.id.clone());
                    self.spawn(NewSession {
                        cwd: Some(cwd),
                        claude: true,
                        resume: Some(rec.session_id),
                        account,
                        ..Default::default()
                    });
                } else {
                    self.toast(format!("{} no longer exists", rec.cwd));
                }
            } else if close {
                self.history = None;
                self.focus_terminal = true;
            }
        }

        self.flow_sheet_ui(ctx);

        // Fan-out
        if let Some(f) = self.fanout.as_mut() {
            let mut launch = false;
            let mut close = false;
            let modal = egui::Modal::new(egui::Id::new("fanout"))
                .frame(kit::floating_frame())
                .show(ctx, |ui| {
                    ui.set_width(560.0);
                    ui.label(
                        RichText::new("Fan out tasks")
                            .size(16.0)
                            .color(theme::tokens::TEXT()),
                    );
                    ui.label(
                        RichText::new("One task per line. Each runs in its own Claude session.")
                            .color(theme::tokens::TEXT_2()),
                    );
                    ui.add_space(8.0);
                    ui.add(
                        egui::TextEdit::multiline(&mut f.tasks)
                            .desired_rows(7)
                            .desired_width(f32::INFINITY)
                            .margin(egui::Margin::same(10))
                            .hint_text("Add rate limiting to the API\nWrite tests for the parser"),
                    );
                    ui.add_space(6.0);
                    ui.label(
                        RichText::new("Repository")
                            .size(12.0)
                            .color(theme::tokens::TEXT_2()),
                    );
                    ui.add(
                        egui::TextEdit::singleline(&mut f.cwd)
                            .desired_width(f32::INFINITY)
                            .margin(egui::Margin::symmetric(10, 6)),
                    );
                    ui.add_space(4.0);
                    ui.checkbox(&mut f.worktrees, "Give each session its own git worktree");
                    ui.add_space(10.0);
                    let n = f.tasks.lines().filter(|l| !l.trim().is_empty()).count();
                    ui.horizontal(|ui| {
                        if ui.button("Cancel").clicked() || ui.input(|i| i.key_pressed(Key::Escape))
                        {
                            close = true;
                        }
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            let label = match n {
                                0 => "Add a task to launch".to_string(),
                                1 => "Launch 1 session".to_string(),
                                n => format!("Launch {n} sessions"),
                            };
                            ui.add_enabled_ui(n > 0, |ui| {
                                if kit::primary_button(ui, Some(Icon::Fork), &label, None, false)
                                    .clicked()
                                {
                                    launch = true;
                                }
                            });
                        });
                    });
                });
            if modal.should_close() {
                close = true;
            }
            if launch {
                let f = self.fanout.take().unwrap();
                let cwd = config::expand_tilde(Path::new(f.cwd.trim()));
                for task in f.tasks.lines().map(str::trim).filter(|l| !l.is_empty()) {
                    self.spawn(NewSession {
                        cwd: Some(cwd.clone()),
                        claude: true,
                        worktree: f.worktrees.then(|| task.to_string()),
                        prompt: Some(task.to_string()),
                        ..Default::default()
                    });
                }
                self.grid_mode = true;
                self.flows.open = None;
            } else if close {
                self.fanout = None;
            }
        }

        self.image_preview_ui(ctx);

        // Paste preview
        if let Some((id, text)) = self.paste_review.clone() {
            let mut decision = None;
            egui::Modal::new(egui::Id::new("paste"))
                .frame(kit::floating_frame())
                .show(ctx, |ui| {
                    ui.set_width(580.0);
                    let risk = sanitize::PasteRisk::of(&text);
                    ui.label(
                        RichText::new("Review this paste")
                            .size(16.0)
                            .color(theme::tokens::TEXT()),
                    );
                    let mut why = vec![format!("{} lines", risk.lines)];
                    if risk.control_chars > 0 {
                        why.push(format!("{} hidden control characters", risk.control_chars));
                    }
                    if risk.paste_terminator {
                        why.push("a sequence that could escape paste mode".into());
                    }
                    ui.label(
                        RichText::new(format!("Contains {}.", why.join(", ")))
                            .color(theme::tokens::TEXT_2()),
                    );
                    ui.add_space(8.0);
                    egui::Frame::new()
                        .fill(theme::tokens::BG_MAIN())
                        .corner_radius(egui::CornerRadius::same(8))
                        .inner_margin(egui::Margin::same(10))
                        .show(ui, |ui| {
                            egui::ScrollArea::vertical()
                                .max_height(280.0)
                                .show(ui, |ui| {
                                    ui.label(
                                        RichText::new(sanitize::visible_controls(&text))
                                            .monospace(),
                                    );
                                });
                        });
                    ui.add_space(10.0);
                    ui.horizontal(|ui| {
                        if ui.button("Cancel").clicked() || ui.input(|i| i.key_pressed(Key::Escape))
                        {
                            decision = Some(None);
                        }
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if kit::primary_button(ui, None, "Paste safely", None, false)
                                .on_hover_text("Removes control characters")
                                .clicked()
                            {
                                decision = Some(Some(sanitize::strip_paste_controls(&text)));
                            }
                            if ui.button("Paste as is").clicked() {
                                decision = Some(Some(text.clone()));
                            }
                        });
                    });
                });
            if let Some(d) = decision {
                self.paste_review = None;
                self.focus_terminal = true;
                if let (Some(t), Some(e)) = (d, self.panes.get(&id)) {
                    let bracketed = e
                        .pane
                        .term
                        .lock()
                        .mode()
                        .contains(alacritty_terminal::term::TermMode::BRACKETED_PASTE);
                    e.pane.write(sanitize::encode_paste(&t, bracketed));
                }
            }
        }

        // Restore banner
        if let Some(l) = &self.restore {
            let n: usize = l.tabs.iter().map(Vec::len).sum();
            let mut answer = None;
            egui::Area::new(egui::Id::new("restore"))
                .anchor(egui::Align2::CENTER_TOP, [0.0, 52.0])
                .show(ctx, |ui| {
                    kit::floating_frame()
                        .inner_margin(egui::Margin::symmetric(14, 10))
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                let (r, _) = ui.allocate_exact_size(
                                    egui::vec2(16.0, 16.0),
                                    egui::Sense::hover(),
                                );
                                kit::paint_icon(ui, r, Icon::Refresh, theme::tokens::TEXT_2());
                                ui.label(
                                    RichText::new(format!(
                                        "Restore {n} session{} from last time?",
                                        if n == 1 { "" } else { "s" }
                                    ))
                                    .color(theme::tokens::TEXT()),
                                );
                                ui.add_space(8.0);
                                if ui.button("Dismiss").clicked() {
                                    answer = Some(false);
                                }
                                if kit::primary_button(ui, None, "Restore", None, false).clicked() {
                                    answer = Some(true);
                                }
                            });
                        });
                });
            if let Some(a) = answer {
                let l = self.restore.take().unwrap();
                if a {
                    self.restore_layout(l);
                }
            }
        }

        self.settings_window(ctx);
        self.add_account_sheet(ctx);
        self.commit_sheet_ui(ctx);
        let notices: Vec<String> = std::mem::take(&mut *self.bg_notices.lock());
        for n in notices {
            self.toast(n);
        }
        self.log_window(ctx);
        self.transcript_window(ctx);

        self.toasts_ui(ctx);
    }

    /// Stacked notifications at the top. Each closes after six seconds
    /// (longer while the pointer is on it) or with its ✕.
    fn toasts_ui(&mut self, ctx: &egui::Context) {
        const LIFE: Duration = Duration::from_secs(6);
        let mut close = None;
        let mut hovered = None;
        if self.toasts.is_empty() {
            return;
        }
        egui::Area::new(egui::Id::new("toasts"))
            .anchor(egui::Align2::CENTER_TOP, [0.0, 48.0])
            .show(ctx, |ui| {
                ui.spacing_mut().item_spacing.y = 6.0;
                for (id, msg, _) in &self.toasts {
                    let r = kit::floating_frame()
                        .corner_radius(egui::CornerRadius::same(14))
                        .inner_margin(egui::Margin {
                            left: 16,
                            right: 6,
                            top: 6,
                            bottom: 6,
                        })
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                ui.label(RichText::new(msg.as_str()).color(theme::tokens::TEXT()));
                                if kit::icon_button(ui, Icon::Close, "Dismiss", false).clicked() {
                                    close = Some(*id);
                                }
                            });
                        })
                        .response;
                    if r.contains_pointer() {
                        hovered = Some(*id);
                    }
                }
            });
        let now = Instant::now();
        for t in self.toasts.iter_mut() {
            if Some(t.0) == hovered {
                t.2 = now; // reading it: keep it up
            }
        }
        self.toasts
            .retain(|t| Some(t.0) != close && t.2.elapsed() < LIFE);
        if !self.toasts.is_empty() {
            ctx.request_repaint_after(Duration::from_millis(500));
        }
    }

    fn settings_window(&mut self, ctx: &egui::Context) {
        use theme::tokens as t;
        if !self.settings_open {
            self.capturing = None; // closing Settings cancels a rebind
            return;
        }
        const SECTIONS: [(Icon, &str); 9] = [
            (Icon::Sparkle, "Claude"),
            (Icon::Users, "Accounts"),
            (Icon::Eye, "Appearance"),
            (Icon::Clock, "Notifications"),
            (Icon::Refresh, "Updates"),
            (Icon::Search, "Shortcuts"),
            (Icon::Terminal, "Claude Code"),
            (Icon::Quote, "Prompts"),
            (Icon::Sliders, "Advanced"),
        ];
        let tab_id = egui::Id::new("settings-tab");
        let mut tab: usize = ctx.data(|d| d.get_temp(tab_id)).unwrap_or(0);
        let mut actions = vec![];
        let mut close = false;
        let before = (
            self.show_thinking,
            self.show_claude_input,
            self.reduce_motion,
            self.option_as_meta,
            self.high_contrast,
            (self.ai_commands, self.ai_output, self.ai_model.clone()),
            (
                self.terminal_font.clone(),
                self.ligatures,
                (
                    self.appearance,
                    self.light_theme.clone(),
                    self.dark_theme.clone(),
                ),
            ),
            (
                self.session_budget.map(f64::to_bits),
                self.daily_budget.map(f64::to_bits),
            ),
        );
        let modal = egui::Modal::new(egui::Id::new("settings"))
            .frame(
                kit::floating_frame()
                    .fill(t::BG_MAIN())
                    .inner_margin(egui::Margin::ZERO),
            )
            .show(ctx, |ui| {
                let size = egui::vec2(780.0, 540.0)
                    .min(ctx.content_rect().size() - egui::vec2(48.0, 48.0));
                let (rect, _) = ui.allocate_exact_size(size, egui::Sense::hover());

                // Category sidebar.
                let nav = egui::Rect::from_min_size(rect.min, egui::vec2(200.0, rect.height()));
                ui.painter().rect_filled(
                    nav,
                    egui::CornerRadius {
                        nw: 14,
                        sw: 14,
                        ne: 0,
                        se: 0,
                    },
                    t::BG_SIDEBAR(),
                );
                ui.painter().vline(
                    nav.max.x,
                    nav.y_range(),
                    egui::Stroke::new(1.0, t::BORDER()),
                );
                let mut nui = ui.new_child(
                    egui::UiBuilder::new().max_rect(nav.shrink2(egui::vec2(10.0, 16.0))),
                );
                nui.horizontal(|ui| {
                    ui.add_space(8.0);
                    ui.label(
                        RichText::new("Settings")
                            .size(15.0)
                            .strong()
                            .color(t::TEXT()),
                    );
                });
                nui.add_space(12.0);
                nui.spacing_mut().item_spacing.y = 2.0;
                for (i, (icon, label)) in SECTIONS.iter().enumerate() {
                    if kit::nav_item(&mut nui, *icon, label, tab == i).clicked() {
                        tab = i;
                    }
                }
                nui.with_layout(egui::Layout::bottom_up(egui::Align::Min), |ui| {
                    ui.horizontal(|ui| {
                        ui.add_space(8.0);
                        ui.label(
                            RichText::new(format!("Promptly {}", current_version()))
                                .size(11.5)
                                .color(t::TEXT_3()),
                        );
                    });
                });

                // Content.
                let content = egui::Rect::from_min_max(egui::pos2(nav.max.x, rect.min.y), rect.max);
                let mut cui = ui.new_child(
                    egui::UiBuilder::new().max_rect(content.shrink2(egui::vec2(28.0, 18.0))),
                );
                cui.horizontal(|ui| {
                    ui.label(
                        RichText::new(SECTIONS[tab].1)
                            .size(19.0)
                            .strong()
                            .color(t::TEXT()),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if kit::icon_button(ui, Icon::Close, "Close (Esc)", false).clicked() {
                            close = true;
                        }
                    });
                });
                cui.add_space(14.0);
                egui::ScrollArea::vertical()
                    .id_salt(("settings-scroll", tab))
                    .auto_shrink([false, false])
                    .show(&mut cui, |ui| {
                        ui.set_width(ui.available_width() - 4.0);
                        self.settings_section(ui, tab, &mut actions);
                    });
            });
        ctx.data_mut(|d| d.insert_temp(tab_id, tab));
        if close || modal.should_close() {
            self.settings_open = false;
        }
        if before
            != (
                self.show_thinking,
                self.show_claude_input,
                self.reduce_motion,
                self.option_as_meta,
                self.high_contrast,
                (self.ai_commands, self.ai_output, self.ai_model.clone()),
                (
                    self.terminal_font.clone(),
                    self.ligatures,
                    (
                        self.appearance,
                        self.light_theme.clone(),
                        self.dark_theme.clone(),
                    ),
                ),
                (
                    self.session_budget.map(f64::to_bits),
                    self.daily_budget.map(f64::to_bits),
                ),
            )
        {
            self.save_prefs();
            self.core.lock().budgets = crate::session::Budgets {
                session: self.session_budget,
                daily: self.daily_budget,
            };
        }
        for a in actions {
            self.run(a);
        }
    }

    fn accounts_section(&mut self, ui: &mut egui::Ui, actions: &mut Vec<Action>) {
        use theme::tokens as t;
        let (accounts, active) = {
            let c = self.core.lock();
            (c.accounts.clone(), c.active_account.clone())
        };
        let mut use_id = None;
        kit::settings_group(ui, Some("On this Mac"), |ui| {
            for (i, a) in accounts.iter().enumerate() {
                let detail = a
                    .local
                    .as_ref()
                    .and_then(|m| m.advice())
                    .map(|adv| format!("{} · {adv}", a.detail()))
                    .unwrap_or_else(|| a.detail());
                kit::setting_row(ui, i == 0, &a.label(), &detail, |ui| {
                    if a.id == active {
                        kit::pill(ui, "In use", t::ACCENT_HOVER());
                    } else if kit::secondary_button(ui, None, "Use").clicked() {
                        use_id = Some(a.id.clone());
                    }
                });
            }
        });
        // Any Anthropic-compatible server (a LiteLLM proxy, a remote GPU box,
        // LM Studio on another port...).
        let servers = self.core.lock().servers().to_vec();
        let mut remove = None;
        let form_id = egui::Id::new("server-form");
        let mut form: [String; 4] = ui.data(|d| d.get_temp(form_id)).unwrap_or_default();
        let mut add = None;
        kit::settings_group(ui, Some("Model servers"), |ui| {
            for (i, sv) in servers.iter().enumerate() {
                kit::setting_row(
                    ui,
                    i == 0,
                    &format!("{} · {}", sv.name, sv.model),
                    &sv.base_url,
                    |ui| {
                        if kit::secondary_button(ui, None, "Remove").clicked() {
                            remove = Some(i);
                        }
                    },
                );
            }
            ui.add_space(10.0);
            ui.label(
                RichText::new("Add a server with an Anthropic-compatible API (Ollama and LM Studio models on this Mac are found automatically).")
                    .size(11.5)
                    .color(t::TEXT_3()),
            );
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                // URL gets the extra room; the other three share the rest.
                let unit =
                    ((ui.available_width() - 3.0 * ui.spacing().item_spacing.x) / 5.0).floor();
                for (i, hint) in [
                    "Name",
                    "URL (http://host:port)",
                    "Model",
                    "Token (optional)",
                ]
                .iter()
                .enumerate()
                {
                    ui.add(
                        egui::TextEdit::singleline(&mut form[i])
                            .hint_text(*hint)
                            .desired_width(if i == 1 { unit * 2.0 } else { unit } - 8.0),
                    );
                }
            });
            ui.add_space(6.0);
            let ok = !form[0].trim().is_empty()
                && form[1].trim().starts_with("http")
                && !form[2].trim().is_empty();
            ui.add_enabled_ui(ok, |ui| {
                if kit::secondary_button(ui, Some(Icon::Plus), "Add server").clicked() {
                    add = Some(promptly_core::accounts::CustomServer {
                        name: form[0].trim().into(),
                        base_url: form[1].trim().trim_end_matches('/').into(),
                        model: form[2].trim().into(),
                        token: Some(form[3].trim().to_string()).filter(|t| !t.is_empty()),
                    });
                }
            });
            ui.add_space(10.0);
        });
        if let Some(sv) = add {
            self.core.lock().add_server(sv);
            form = Default::default();
        }
        if let Some(i) = remove {
            self.core.lock().remove_server(i);
        }
        ui.data_mut(|d| d.insert_temp(form_id, form));

        let mut renames = vec![];
        kit::settings_group(ui, Some("Names"), |ui| {
            for (i, a) in accounts.iter().enumerate() {
                let folder = a
                    .dir
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                kit::setting_row(
                    ui,
                    i == 0,
                    &format!("~/{folder}"),
                    "Shown on sessions and in the switcher.",
                    |ui| {
                        let key = egui::Id::new(("account-name", &a.id));
                        let mut buf = ui
                            .data(|d| d.get_temp::<String>(key))
                            .unwrap_or_else(|| a.name.clone().unwrap_or_default());
                        let mut auto = a.clone();
                        auto.name = None;
                        let resp = ui.add(
                            egui::TextEdit::singleline(&mut buf)
                                .hint_text(auto.short_label())
                                .desired_width(170.0)
                                .margin(egui::Margin::symmetric(8, 5)),
                        );
                        if resp.lost_focus() && buf.trim() != a.name.clone().unwrap_or_default() {
                            renames.push((a.id.clone(), buf.clone()));
                        }
                        ui.data_mut(|d| d.insert_temp(key, buf));
                    },
                );
            }
        });
        ui.horizontal(|ui| {
            if kit::secondary_button(ui, Some(Icon::UserPlus), "Add account…").clicked() {
                actions.push(Action::AddAccount);
            }
        });
        ui.add_space(10.0);
        ui.label(
            RichText::new(
                "Each account is a Claude Code folder with its own sign-in, settings, skills and history. New sessions use the account in use; running sessions keep theirs.",
            )
            .size(11.5)
            .color(t::TEXT_3()),
        );
        if !renames.is_empty() {
            let mut c = self.core.lock();
            for (id, name) in renames {
                c.rename_account(&id, &name);
            }
        }
        if let Some(id) = use_id {
            self.switch_account(&id);
        }
    }

    /// Settings > Shortcuts: every action with its keys; click to rebind.
    fn shortcuts_section(&mut self, ui: &mut egui::Ui) {
        use theme::tokens as t;
        // Waiting for keys: the next shortcut-like press is the new binding.
        if let Some(name) = self.capturing {
            let mut done: Option<Option<String>> = None;
            ui.input_mut(|i| {
                i.events.retain(|e| {
                    let egui::Event::Key {
                        key,
                        pressed: true,
                        modifiers,
                        ..
                    } = e
                    else {
                        return true;
                    };
                    if *key == Key::Escape && modifiers.is_none() {
                        done = Some(None); // cancel
                    } else if matches!(key, Key::Backspace | Key::Delete) && modifiers.is_none() {
                        done = Some(Some(String::new())); // unbind
                    } else if let Some(spec) = shortcut_spec(*key, *modifiers) {
                        done = Some(Some(spec));
                    }
                    false
                });
            });
            if let Some(result) = done {
                if let Some(spec) = result {
                    self.key_overrides.insert(name.to_string(), spec);
                    self.shortcuts = build_shortcuts(&self.cfg, &self.key_overrides);
                    self.sync_menu_shortcuts();
                    self.save_prefs();
                }
                self.capturing = None;
            }
        }
        let mut change = None;
        let mut reset = None;
        kit::settings_group(ui, None, |ui| {
            for (i, (a, name, label, _)) in ACTIONS.iter().enumerate() {
                let keys = self.sc(*a);
                let clash = self.shortcuts.iter().find(|(b, sc)| {
                    b != a && self.shortcuts.iter().any(|(x, s)| x == a && s == sc)
                });
                let detail = match clash {
                    Some((other, _)) => {
                        let other = ACTIONS
                            .iter()
                            .find(|x| x.0 == *other)
                            .map(|x| x.2)
                            .unwrap_or("");
                        format!("Same keys as \u{201c}{other}\u{201d}")
                    }
                    None => String::new(),
                };
                let capturing = self.capturing == Some(*name);
                let custom = self.key_overrides.contains_key(*name);
                kit::setting_row(ui, i == 0, label, &detail, |ui| {
                    if capturing {
                        ui.label(
                            RichText::new("Press keys…  Esc cancels · Delete unbinds")
                                .size(12.0)
                                .color(t::ACCENT_HOVER()),
                        );
                        return;
                    }
                    if custom
                        && kit::icon_button(ui, Icon::Refresh, "Reset to default", false).clicked()
                    {
                        reset = Some(*name);
                    }
                    let shown = keys.unwrap_or_else(|| "—".into());
                    if kit::secondary_button(ui, None, &shown)
                        .on_hover_text("Click, then press the new keys")
                        .clicked()
                    {
                        change = Some(*name);
                    }
                });
            }
        });
        if let Some(n) = change {
            self.capturing = Some(n);
        }
        if let Some(n) = reset {
            self.key_overrides.remove(n);
            self.shortcuts = build_shortcuts(&self.cfg, &self.key_overrides);
            self.sync_menu_shortcuts();
            self.save_prefs();
        }
    }

    fn settings_section(&mut self, ui: &mut egui::Ui, tab: usize, actions: &mut Vec<Action>) {
        use theme::tokens as t;
        match tab {
            0 => {
                if self.hooks_locked {
                    egui::Frame::new()
                        .fill(theme::AMBER().gamma_multiply(0.10))
                        .stroke(egui::Stroke::new(1.0, theme::AMBER().gamma_multiply(0.35)))
                        .corner_radius(egui::CornerRadius::same(10))
                        .inner_margin(egui::Margin::symmetric(14, 10))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.label(
                                RichText::new("Hooks are locked down by organization-managed settings. Promptly reads transcripts instead.")
                                    .size(12.5)
                                    .color(theme::AMBER()),
                            );
                        });
                    ui.add_space(14.0);
                }
                kit::settings_group(ui, Some("Input"), |ui| {
                    kit::setting_row(
                        ui,
                        true,
                        "Show Claude Code's own input box",
                        "Off: Promptly's composer is the only input. Menus and permission prompts stay visible.",
                        switch(&mut self.show_claude_input),
                    );
                    let changed = kit::setting_row(
                        ui,
                        false,
                        "Show Claude's thinking",
                        "Reasoning, tool calls and replies in a side panel; latest thought in the sidebar.",
                        switch(&mut self.show_thinking),
                    );
                    if changed {
                        self.thinking_open = self.show_thinking;
                    }
                });
                kit::settings_group(ui, Some("Shell commands"), |ui| {
                    kit::setting_row(
                        ui,
                        true,
                        "Turn plain English into commands",
                        "In shell tabs, \"install nvm using brew\" asks Claude for the command. Start with # to always ask.",
                        switch(&mut self.ai_commands),
                    );
                    kit::setting_row(
                        ui,
                        false,
                        "Include recent terminal output",
                        "Sends the last 30 lines so \"fix that error\" works.",
                        switch(&mut self.ai_output),
                    );
                    kit::setting_row(
                        ui,
                        false,
                        "Model",
                        "Uses your Claude login; nothing is saved to history.",
                        |ui| {
                            for (id, label) in [("haiku", "Haiku"), ("sonnet", "Sonnet")] {
                                if ui.selectable_label(self.ai_model == id, label).clicked() {
                                    self.ai_model = id.into();
                                }
                            }
                        },
                    );
                });
                kit::settings_group(ui, Some("Integration"), |ui| {
                    kit::setting_row(
                        ui,
                        true,
                        "Inject session-scoped hooks",
                        "Applies to new sessions. ~/.claude/settings.json is never modified.",
                        switch(&mut self.cfg.claude.inject_hooks),
                    );
                    kit::setting_row(
                        ui,
                        false,
                        "Wrap the status line",
                        "Reads cost and context %, then chains to your own status line.",
                        switch(&mut self.cfg.claude.wrap_statusline),
                    );
                });
                let json = match &self.ctl_path {
                    Some(ctl) => serde_json::to_string_pretty(
                        &InjectedSettings::build(ctl, self.cfg.claude.wrap_statusline).json,
                    )
                    .unwrap_or_default(),
                    None => "promptly-ctl not found: nothing is injected.".into(),
                };
                let open_id = ui.id().with("hooks-json");
                let mut open = ui.data(|d| d.get_temp::<bool>(open_id)).unwrap_or(false);
                kit::settings_group(ui, Some("Injected settings"), |ui| {
                    kit::setting_row(
                        ui,
                        true,
                        "Passed with --settings for each session",
                        "Your own hooks keep running alongside.",
                        |ui| {
                            if kit::secondary_button(
                                ui,
                                Some(if open {
                                    Icon::ChevronDown
                                } else {
                                    Icon::ChevronRight
                                }),
                                if open { "Hide" } else { "Show" },
                            )
                            .clicked()
                            {
                                open = !open;
                            }
                        },
                    );
                    if open {
                        egui::ScrollArea::vertical()
                            .id_salt("hooks-json")
                            .max_height(220.0)
                            .show(ui, |ui| {
                                ui.add_space(4.0);
                                ui.label(
                                    RichText::new(json)
                                        .monospace()
                                        .size(11.5)
                                        .color(t::TEXT_2()),
                                );
                                ui.add_space(10.0);
                            });
                    }
                });
                ui.data_mut(|d| d.insert_temp(open_id, open));
            }
            1 => self.accounts_section(ui, actions),
            2 => {
                kit::settings_group(ui, None, |ui| {
                    kit::setting_row(
                        ui,
                        true,
                        "Appearance",
                        "Auto follows your Mac's Light and Dark mode.",
                        |ui| {
                            crate::review::seg(
                                ui,
                                "appearance",
                                &mut self.appearance,
                                &[
                                    (Appearance::Auto, "Auto"),
                                    (Appearance::Light, "Light"),
                                    (Appearance::Dark, "Dark"),
                                ],
                            )
                        },
                    );
                });
                // A theme for each mode in use, three cards per row.
                let mut picked: Option<(bool, String)> = None;
                let mut removed: Option<String> = None;
                for light in [true, false] {
                    let shown = match self.appearance {
                        Appearance::Auto => true,
                        Appearance::Light => light,
                        Appearance::Dark => !light,
                    };
                    if !shown {
                        continue;
                    }
                    let current = if light {
                        self.light_theme.clone()
                    } else {
                        self.dark_theme.clone()
                    };
                    let title = if light { "Light theme" } else { "Dark theme" };
                    kit::settings_group(ui, Some(title), |ui| {
                        ui.add_space(12.0);
                        let themes: Vec<_> = theme::all()
                            .into_iter()
                            .filter(|p| p.light == light)
                            .collect();
                        let cols = 3;
                        let gap = 10.0;
                        let w = ((ui.available_width() - gap * (cols as f32 - 1.0)) / cols as f32)
                            .floor();
                        for row in themes.chunks(cols) {
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = gap;
                                for p in row {
                                    let card = theme_card(ui, p, w, p.name == current);
                                    if card.clicked() {
                                        picked = Some((light, p.name.to_string()));
                                    }
                                    if p.custom {
                                        card.context_menu(|ui| {
                                            if ui.button("Remove Theme").clicked() {
                                                removed = Some(p.name.to_string());
                                                ui.close();
                                            }
                                        });
                                    }
                                }
                            });
                            ui.add_space(gap);
                        }
                    });
                }
                ui.horizontal(|ui| {
                    if kit::secondary_button(ui, Some(Icon::Plus), "Import VS Code Theme…")
                        .on_hover_text("A color theme .json from a VS Code / Cursor extension")
                        .clicked()
                        && let Some(f) = rfd::FileDialog::new()
                            .add_filter("VS Code theme", &["json", "jsonc"])
                            .set_title("Import a VS Code theme")
                            .pick_file()
                    {
                        match theme::import(&f) {
                            Ok(name) => {
                                self.toast(format!("Imported {name}"));
                                let light = theme::find(&name).is_some_and(|t| t.light);
                                picked = Some((light, name));
                            }
                            Err(e) => self.toast(format!("Couldn't import: {e}")),
                        }
                    }
                    ui.label(
                        RichText::new("Right-click an imported theme to remove it.")
                            .size(11.5)
                            .color(t::TEXT_3()),
                    );
                });
                ui.add_space(10.0);
                // A removed theme's slot goes back to its default.
                if let Some(name) = removed {
                    theme::remove(&name);
                }
                if let Some((light, name)) = picked {
                    if light {
                        self.light_theme = name;
                    } else {
                        self.dark_theme = name;
                    }
                }
                self.follow_appearance(ui.ctx());
                // Installed monospace fonts, scanned once in the background.
                if self.mono_families.lock().is_none() {
                    *self.mono_families.lock() = Some(vec![]);
                    let slot = self.mono_families.clone();
                    let ctx = ui.ctx().clone();
                    std::thread::spawn(move || {
                        let names = crate::fonts::system_monospace()
                            .into_iter()
                            .map(|f| f.name)
                            .filter(|n| n != crate::fonts::BUILTIN)
                            .collect();
                        *slot.lock() = Some(names);
                        ctx.request_repaint();
                    });
                }
                let families = self.mono_families.lock().clone().unwrap_or_default();
                let mut new_font = None;
                kit::settings_group(ui, Some("Terminal"), |ui| {
                    kit::setting_row(
                        ui,
                        true,
                        "Font",
                        "Monospace fonts installed on this Mac.",
                        |ui| {
                            let r = kit::secondary_button(
                                ui,
                                Some(Icon::ChevronDown),
                                &self.terminal_font,
                            );
                            egui::Popup::menu(&r).show(|ui| {
                                ui.set_min_width(260.0);
                                egui::ScrollArea::vertical()
                                    .max_height(320.0)
                                    .show(ui, |ui| {
                                        let builtin =
                                            format!("{} (built in)", crate::fonts::BUILTIN);
                                        if ui
                                            .selectable_label(
                                                self.terminal_font == crate::fonts::BUILTIN,
                                                builtin,
                                            )
                                            .clicked()
                                        {
                                            new_font = Some(crate::fonts::BUILTIN.to_string());
                                            ui.close();
                                        }
                                        if families.is_empty() {
                                            ui.label(
                                                RichText::new("Looking for installed fonts…")
                                                    .size(12.0)
                                                    .color(theme::tokens::TEXT_3()),
                                            );
                                        }
                                        for f in &families {
                                            if ui
                                                .selectable_label(self.terminal_font == *f, f)
                                                .clicked()
                                            {
                                                new_font = Some(f.clone());
                                                ui.close();
                                            }
                                        }
                                    });
                            });
                        },
                    );
                    kit::setting_row(
                        ui,
                        false,
                        "Ligatures",
                        "Join character pairs like -> != => into one symbol, if the font has them.",
                        switch(&mut self.ligatures),
                    );
                    // Preview in the terminal font itself.
                    ui.add_space(10.0);
                    egui::Frame::new()
                        .fill(theme::c32(theme::BG()))
                        .corner_radius(egui::CornerRadius::same(8))
                        .inner_margin(egui::Margin::symmetric(12, 10))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            let sample = "fn main() -> Result<(), Error> {\n    if a != b && x >= 0 { ok(|v| v => v) }\n}";
                            if self.ligatures {
                                ui.label(
                                    RichText::new(sample)
                                        .font(FontId::monospace(13.0))
                                        .color(theme::tokens::TEXT_1()),
                                );
                            } else {
                                // One glyph at a time, as the terminal draws it.
                                for line in sample.lines() {
                                    ui.horizontal(|ui| {
                                        ui.spacing_mut().item_spacing.x = 0.0;
                                        for ch in line.chars() {
                                            ui.label(
                                                RichText::new(ch.to_string())
                                                    .font(FontId::monospace(13.0))
                                                    .color(theme::tokens::TEXT_1()),
                                            );
                                        }
                                    });
                                }
                            }
                        });
                    ui.add_space(10.0);
                    kit::setting_row(ui, false, "Font size", "", |ui| {
                        kit::stepper(ui, &mut self.font_size, 8.0..=32.0, " pt")
                    });
                    kit::setting_row(
                        ui,
                        false,
                        "Use Option as Meta",
                        "Sends Esc-prefixed keys for Option combinations.",
                        switch(&mut self.option_as_meta),
                    );
                });
                if let Some(f) = new_font
                    && f != self.terminal_font
                {
                    self.terminal_font = f;
                    crate::fonts::install(ui.ctx(), &self.terminal_font);
                }
                let mut hc = false;
                kit::settings_group(ui, Some("Accessibility"), |ui| {
                    kit::setting_row(
                        ui,
                        true,
                        "Reduce motion",
                        "No animated numbers or transitions.",
                        switch(&mut self.reduce_motion),
                    );
                    hc = kit::setting_row(
                        ui,
                        false,
                        "High contrast",
                        "",
                        switch(&mut self.high_contrast),
                    );
                });
                if hc {
                    theme::apply_chrome(ui.ctx(), self.high_contrast);
                }
            }
            3 => {
                let budget_row = |ui: &mut egui::Ui,
                                  first: bool,
                                  label: &str,
                                  detail: &str,
                                  v: &mut Option<f64>,
                                  default: f64| {
                    kit::setting_row(ui, first, label, detail, |ui| {
                        let mut on = v.is_some();
                        if kit::toggle_switch(ui, &mut on).changed() {
                            *v = on.then_some(default);
                        }
                        if let Some(x) = v.as_mut() {
                            ui.add_space(8.0);
                            ui.add(
                                egui::DragValue::new(x)
                                    .range(0.5..=10_000.0)
                                    .speed(0.5)
                                    .prefix("$")
                                    .fixed_decimals(2),
                            );
                        }
                    });
                };
                kit::settings_group(ui, Some("Budgets"), |ui| {
                    budget_row(
                        ui,
                        true,
                        "Per-session budget",
                        "Notify when one session's cost passes this.",
                        &mut self.session_budget,
                        5.0,
                    );
                    budget_row(
                        ui,
                        false,
                        "Daily budget",
                        "Notify at 80% and 100% of today's spend across sessions.",
                        &mut self.daily_budget,
                        20.0,
                    );
                });
                let spent = self.core.lock().spend.total;
                ui.label(
                    RichText::new(format!("Spent today: ${spent:.2}"))
                        .size(12.0)
                        .color(t::TEXT_3()),
                );
                ui.add_space(12.0);
                let mut c = self.core.lock();
                kit::settings_group(ui, None, |ui| {
                    kit::setting_row(
                        ui,
                        true,
                        "Native notifications",
                        "When a session needs approval or is waiting for you.",
                        switch(&mut c.notifications_enabled),
                    );
                    kit::setting_row(
                        ui,
                        false,
                        "Notify when a turn finishes",
                        "",
                        switch(&mut c.policy.notify_on_finish),
                    );
                });
            }
            4 => {
                let update = self.update.lock().clone();
                let mut restart = false;
                let status = match &update {
                    UpdateState::Checking => "Checking…".to_string(),
                    UpdateState::UpToDate => "Promptly is up to date.".to_string(),
                    UpdateState::Available(r) => format!("Version {} is available.", r.version()),
                    UpdateState::Working(m) => m.clone(),
                    UpdateState::Ready { version, .. } => {
                        format!("Version {version} is ready. Restart to finish.")
                    }
                    UpdateState::Failed(e) => e.clone(),
                    UpdateState::Idle => String::new(),
                };
                kit::settings_group(ui, None, |ui| {
                    kit::setting_row(
                        ui,
                        true,
                        &format!("Promptly {}", current_version()),
                        &status,
                        |ui| {
                            // Right-to-left: the update action sits at the far right,
                            // "Check now" beside it.
                            match &update {
                                UpdateState::Available(r) => {
                                    if kit::primary_button(
                                        ui,
                                        None,
                                        &format!("Update to {}", r.version()),
                                        None,
                                        false,
                                    )
                                    .clicked()
                                    {
                                        actions.push(Action::InstallUpdate);
                                    }
                                    ui.add_space(6.0);
                                }
                                UpdateState::Working(_) | UpdateState::Checking => {
                                    ui.add(egui::Spinner::new().size(14.0));
                                    ui.add_space(8.0);
                                }
                                UpdateState::Ready { .. } => {
                                    if kit::primary_button(ui, None, "Restart now", None, false)
                                        .clicked()
                                    {
                                        restart = true;
                                    }
                                    ui.add_space(6.0);
                                }
                                _ => {}
                            }
                            let busy =
                                matches!(update, UpdateState::Checking | UpdateState::Working(_));
                            ui.add_enabled_ui(!busy, |ui| {
                                if kit::secondary_button(ui, Some(Icon::Refresh), "Check now")
                                    .clicked()
                                {
                                    actions.push(Action::CheckUpdates);
                                }
                            });
                        },
                    );
                    kit::setting_row(
                        ui,
                        false,
                        "Check for updates automatically",
                        "",
                        switch(&mut self.cfg.updates.check),
                    );
                });
                if restart && let UpdateState::Ready { target, exe, .. } = &update {
                    self.save_layout();
                    promptly_core::update::relaunch(target, exe);
                    ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
                }
            }
            5 => self.shortcuts_section(ui),
            6 => self.claude_code_section(ui),
            7 => self.prompts_section(ui),
            _ => {
                let path = Config::path().to_string_lossy().to_string();
                kit::settings_group(ui, Some("Configuration"), |ui| {
                    kit::setting_row(ui, true, "Config file", &short_path(&path), |ui| {
                        if kit::secondary_button(ui, None, "Reload").clicked() {
                            actions.push(Action::ReloadConfig);
                        }
                    });
                    if let Some(e) = &self.cfg_error {
                        ui.add_space(6.0);
                        ui.label(RichText::new(e).size(12.0).color(theme::RED()));
                        ui.add_space(8.0);
                    }
                });
                kit::settings_group(ui, Some("Diagnostics"), |ui| {
                    kit::setting_row(
                        ui,
                        true,
                        "Offer to report crashes",
                        "After a crash, ask whether to open a GitHub issue with the details. Nothing is sent on its own.",
                        |ui| {
                            let mut on = !self.crash_ask_off;
                            if kit::toggle_switch(ui, &mut on).changed() {
                                self.crash_ask_off = !on;
                                self.save_prefs();
                            }
                        },
                    );
                    kit::setting_row(
                        ui,
                        false,
                        "Hook event log",
                        "Every hook event Promptly received.",
                        |ui| {
                            if kit::secondary_button(ui, None, "Open").clicked() {
                                actions.push(Action::EventLog);
                            }
                        },
                    );
                    kit::setting_row(
                        ui,
                        false,
                        "Diagnostics",
                        "Versions, paths and session states for bug reports.",
                        |ui| {
                            if kit::secondary_button(ui, None, "Copy").clicked() {
                                actions.push(Action::CopyDiagnostics);
                            }
                        },
                    );
                });
            }
        }
    }

    fn log_window(&mut self, ctx: &egui::Context) {
        let mut open = self.log_open;
        egui::Window::new("Hook event log")
            .open(&mut open)
            .default_size([620.0, 360.0])
            .show(ctx, |ui| {
                let c = self.core.lock();
                egui::ScrollArea::vertical()
                    .stick_to_bottom(true)
                    .show(ui, |ui| {
                        for e in &c.log {
                            let t =
                                e.at.duration_since(std::time::UNIX_EPOCH)
                                    .map(|d| d.as_secs() % 86400)
                                    .unwrap_or(0);
                            ui.label(
                                RichText::new(format!(
                                    "{:02}:{:02}:{:02}  #{:<3} {:<5} {}",
                                    t / 3600,
                                    (t / 60) % 60,
                                    t % 60,
                                    e.pane,
                                    e.kind,
                                    e.summary
                                ))
                                .monospace()
                                .small(),
                            );
                        }
                    });
            });
        self.log_open = open;
    }

    /// A reliable alternative to scrolling the TUI: the session's own transcript.
    fn transcript_window(&mut self, ctx: &egui::Context) {
        if !self.transcript_open {
            return;
        }
        let path = self.active.and_then(|id| {
            self.core
                .lock()
                .sessions
                .get(&id)
                .and_then(|m| m.transcript_path.clone())
        });
        let mut open = true;
        egui::Window::new("Session transcript")
            .open(&mut open)
            .default_size([640.0, 480.0])
            .show(ctx, |ui| {
                let Some(p) = path else {
                    ui.label("Not a Claude session.");
                    return;
                };
                let Ok(text) = std::fs::read_to_string(&p) else {
                    ui.label("Transcript not written yet.");
                    return;
                };
                egui::ScrollArea::vertical()
                    .stick_to_bottom(true)
                    .show(ui, |ui| {
                        for line in text.lines() {
                            let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else {
                                continue;
                            };
                            let ty = v["type"].as_str().unwrap_or("");
                            if (ty != "user" && ty != "assistant")
                                || v["isSidechain"].as_bool() == Some(true)
                            {
                                continue;
                            }
                            let content = &v["message"]["content"];
                            if let Some(t) = promptly_core::transcript::message_text(content) {
                                let col = if ty == "user" {
                                    theme::BLUE()
                                } else {
                                    Color32::from_gray(0xd0)
                                };
                                ui.label(
                                    RichText::new(if ty == "user" { "You" } else { "Claude" })
                                        .small()
                                        .strong()
                                        .color(col),
                                );
                                ui.label(t);
                                ui.add_space(6.0);
                            }
                            if let Some(blocks) = content.as_array() {
                                for b in blocks.iter().filter(|b| b["type"] == "tool_use") {
                                    let name = b["name"].as_str().unwrap_or("tool");
                                    ui.label(
                                        RichText::new(format!("⏺ {name}"))
                                            .small()
                                            .monospace()
                                            .color(theme::MUTED()),
                                    );
                                }
                            }
                        }
                    });
            });
        self.transcript_open = open;
    }
}

thread_local! {
    static MUTE_TOGGLE: std::cell::Cell<Option<PaneId>> = const { std::cell::Cell::new(None) };
    static PRIORITY: std::cell::Cell<Option<(PaneId, i8)>> = const { std::cell::Cell::new(None) };
}

impl eframe::App for App {
    fn raw_input_hook(&mut self, _ctx: &egui::Context, raw: &mut egui::RawInput) {
        raw.events.append(&mut self.injected);
        let Some(m) = &self.menu else { return };
        for p in m.take_picked() {
            match p {
                crate::menu::Picked::Edit(e) => raw.events.extend(crate::menu::edit_events(e)),
                other => self.menu_picked.push(other),
            }
        }
    }

    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        // Runs even while the window is hidden: PTY, control and query events
        // keep flowing without a visible frame.
        self.process_events();
        self.tick_flows(ctx);
        let window_focused = ctx.input(|i| i.viewport().focused.unwrap_or(true));
        self.core.lock().focused = if window_focused { self.active } else { None };
        // Re-read account identities now and then, so a `/login` in a new
        // account shows its email without a restart.
        if self.accounts_checked.elapsed() > Duration::from_secs(15) {
            self.accounts_checked = Instant::now();
            self.core.lock().refresh_accounts();
            // Local models (a new `ollama pull` shows up), off the UI thread.
            let (core, ctx) = (self.core.clone(), ctx.clone());
            std::thread::spawn(move || {
                let models = promptly_core::local_models::discover();
                if core.lock().set_local_models(models) {
                    ctx.request_repaint();
                }
            });
        }
        if self.last_poll.elapsed() > Duration::from_secs(5) {
            self.last_poll = Instant::now();
            // Follow each session's live folder (cd in a shell, Claude moving
            // into a repo), then refresh its branch.
            let pids: Vec<(PaneId, u32)> = self
                .panes
                .iter()
                .map(|(id, e)| (*id, e.pane.child_pid))
                .collect();
            for (id, pid) in pids {
                if let Some(cwd) = promptly_core::util::process_cwd(pid)
                    && let Some(m) = self.core.lock().sessions.get_mut(&id)
                    && m.cwd != cwd
                {
                    m.cwd = cwd;
                    m.change_seq += 1;
                }
                self.refresh_branch(id);
            }
        }
        // Reset countdowns in the usage card tick every second.
        if self.core.lock().usage.values().any(|u| u.limits.is_some()) {
            ctx.request_repaint_after(Duration::from_secs(1));
        }
        // Keep elapsed timers ticking while something is working.
        if self
            .core
            .lock()
            .sessions
            .values()
            .any(|m| m.state() == SessionState::Working)
        {
            ctx.request_repaint_after(Duration::from_secs(1));
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        use theme::tokens as t;
        let ctx = ui.ctx().clone();
        if let Some(r) = self.recorder.as_mut() {
            r.frame(&ctx);
        }
        self.follow_appearance(&ctx);
        let overlay_open = self.palette.is_some()
            || self.history.is_some()
            || self.fanout.is_some()
            || self.flows.sheet.is_some()
            || self.paste_review.is_some()
            || self.preview.is_some();
        if !overlay_open {
            self.handle_shortcuts(&ctx);
        }
        self.menu_frame(overlay_open);
        // Files dropped anywhere on the window become composer attachments.
        let (dropped, hovering) = ctx.input(|i| {
            (
                i.raw
                    .dropped_files
                    .iter()
                    .map(|f| f.path().to_path_buf())
                    .filter(|p| !p.as_os_str().is_empty())
                    .collect::<Vec<_>>(),
                !i.raw.hovered_files.is_empty(),
            )
        });
        if !dropped.is_empty() {
            self.composer_open = true;
            self.composer.attach(dropped);
        }
        if hovering {
            let screen = ctx.content_rect();
            egui::Area::new(egui::Id::new("drop-overlay"))
                .order(egui::Order::Foreground)
                .fixed_pos(screen.min)
                .interactable(false)
                .show(&ctx, |ui| {
                    ui.painter()
                        .rect_filled(screen, 0.0, egui::Color32::from_black_alpha(150));
                    let r = egui::Rect::from_center_size(screen.center(), egui::vec2(420.0, 120.0));
                    ui.painter().rect(
                        r,
                        egui::CornerRadius::same(16),
                        theme::tokens::BG_ELEVATED(),
                        egui::Stroke::new(2.0, theme::tokens::ACCENT_HOVER()),
                        egui::StrokeKind::Inside,
                    );
                    ui.painter().text(
                        r.center() - egui::vec2(0.0, 12.0),
                        egui::Align2::CENTER_CENTER,
                        "Drop to attach",
                        egui::FontId::proportional(20.0),
                        theme::tokens::TEXT(),
                    );
                    ui.painter().text(
                        r.center() + egui::vec2(0.0, 18.0),
                        egui::Align2::CENTER_CENTER,
                        "Screenshots, PDFs, videos or any file",
                        egui::FontId::proportional(13.0),
                        theme::tokens::TEXT_2(),
                    );
                });
        }
        let waiting = self.core.lock().attention.len() + self.flows.waiting().count();
        ctx.send_viewport_cmd(egui::ViewportCommand::Title(if waiting > 0 {
            format!("Promptly ({waiting})")
        } else {
            "Promptly".into()
        }));

        egui::Panel::bottom("statusbar")
            .resizable(false)
            .exact_size(26.0)
            .show_separator_line(false)
            .frame(egui::Frame::new().fill(t::BG_SIDEBAR()))
            .show(ui, |ui| {
                let r = ui.max_rect();
                ui.painter()
                    .hline(r.x_range(), r.min.y, egui::Stroke::new(1.0, t::BORDER()));
                self.status_bar(ui);
            });

        egui::Panel::left("sidebar")
            .resizable(true)
            .default_size(264.0)
            .size_range(210.0..=380.0)
            .frame(
                egui::Frame::new()
                    .fill(t::BG_SIDEBAR())
                    .inner_margin(egui::Margin {
                        left: 10,
                        right: 10,
                        top: 0,
                        bottom: 6,
                    }),
            )
            .show(ui, |ui| self.sidebar(ui));

        if self.show_thinking
            && self.thinking_open
            && !self.grid_mode
            && !self.usage_mode
            && self.flows.open.is_none()
            && !(self.review_open && self.review_full)
        {
            egui::Panel::right("thinking")
                .resizable(true)
                .default_size(380.0)
                .size_range(280.0..=720.0)
                .frame(egui::Frame::new().fill(t::BG_SIDEBAR()))
                .show(ui, |ui| self.thinking_ui(ui));
        }

        if self.review_open
            && !self.review_full
            && !self.grid_mode
            && !self.usage_mode
            && self.flows.open.is_none()
        {
            egui::Panel::right("review")
                .resizable(true)
                .default_size(720.0)
                .size_range(360.0..=1600.0)
                .frame(egui::Frame::new().fill(t::BG_SIDEBAR()))
                .show(ui, |ui| self.review_ui(ui, &ctx, false));
        }

        if self.composer_open
            && !self.grid_mode
            && !self.usage_mode
            && self.flows.open.is_none()
            && !(self.review_open && self.review_full)
            && self.active.is_some()
        {
            egui::Panel::bottom("composer")
                .resizable(false)
                .show_separator_line(false)
                .frame(
                    egui::Frame::new()
                        .fill(t::BG_MAIN())
                        .inner_margin(egui::Margin {
                            left: 12,
                            right: 12,
                            top: 10,
                            bottom: 10,
                        }),
                )
                .show(ui, |ui| {
                    let (cwd, target, claude_dir, is_shell) = {
                        let c = self.core.lock();
                        let m = self.active.and_then(|id| c.sessions.get(&id));
                        let is_shell = m.is_some_and(|m| !m.is_claude());
                        let dir = m
                            .and_then(|m| c.account(&m.account))
                            .unwrap_or_else(|| c.active())
                            .dir
                            .clone();
                        match m {
                            Some(m) => (m.cwd.clone(), m.display_name(), dir, is_shell),
                            None => (
                                promptly_core::paths::home(),
                                "no session".into(),
                                dir,
                                false,
                            ),
                        }
                    };
                    // ⌘V with an image on the clipboard attaches it, even from
                    // the terminal.
                    if self.composer.poll_image_paste(ui.ctx()) {
                        self.composer.focus_requested = true;
                        self.focus_terminal = false;
                    }
                    self.composer.shell_mode = is_shell && self.ai_commands;
                    {
                        let c = self.core.lock();
                        let m = self.active.and_then(|id| c.sessions.get(&id));
                        self.composer.claude_mode = m.is_some_and(|m| m.is_claude());
                        self.composer.model = m
                            .and_then(|m| m.status.model.clone().or_else(|| m.stats.model.clone()));
                        self.composer.effort = m.and_then(|m| m.effort.clone());
                        self.composer.local_model = m
                            .and_then(|m| c.account(&m.account))
                            .and_then(|a| a.local.as_ref().map(|l| l.model.clone()));
                        let project = m.map(|m| {
                            promptly_core::git::repo_root(&m.cwd).unwrap_or_else(|| m.cwd.clone())
                        });
                        self.composer.prompts =
                            promptly_core::prompts::for_project(&self.prompts, project.as_deref())
                                .into_iter()
                                .cloned()
                                .collect();
                    }
                    self.composer.known_commands = self.known_commands.lock().clone();
                    self.ask_card(ui);
                    let send_sc = self.sc(Action::ToggleComposer);
                    let _ = send_sc;
                    match self.composer.show(
                        ui,
                        &cwd,
                        &claude_dir,
                        &self.cfg.snippets.clone(),
                        &target,
                    ) {
                        Some(ComposerAction::Send { text, attachments }) => {
                            if let Some(id) = self.active {
                                self.send_message(id, &text, &attachments);
                                // With Claude's own input hidden, the composer keeps focus.
                                if self.show_claude_input {
                                    self.focus_terminal = true;
                                }
                            }
                        }
                        Some(ComposerAction::Command(cmd)) => {
                            if let Some(id) = self.active {
                                if let Some(level) = cmd.strip_prefix("/effort ")
                                    && let Some(m) = self.core.lock().sessions.get_mut(&id)
                                {
                                    m.effort = Some(level.to_string());
                                }
                                self.send_message(id, &cmd, &[]);
                                self.composer.focus_requested = true;
                            }
                        }
                        Some(ComposerAction::Ask { request }) => {
                            if let Some(id) = self.active {
                                self.start_ask(id, request);
                            }
                        }
                        Some(ComposerAction::FocusTerminal) => self.focus_terminal = true,
                        None => {}
                    }
                });
        }

        egui::CentralPanel::no_frame().show(ui, |ui| {
            ui.painter().rect_filled(ui.max_rect(), 0.0, t::BG_MAIN());
            if self.usage_mode {
                self.usage_view(ui);
            } else if self.grid_mode {
                self.grid(ui);
            } else if self.flows.open.is_some() {
                self.flow_page(ui);
            } else if self.review_open && self.review_full {
                ui.painter()
                    .rect_filled(ui.max_rect(), 0.0, t::BG_SIDEBAR());
                self.review_ui(ui, &ctx, true);
            } else {
                self.panes_area(ui, overlay_open);
            }
        });

        self.overlays(&ctx);
    }

    fn on_exit(&mut self) {
        self.save_layout();
    }
}

impl App {
    fn open_in_editor(&mut self, path: &Path, line: Option<u32>) {
        let editor = std::env::var("VISUAL")
            .or_else(|_| std::env::var("EDITOR"))
            .unwrap_or_else(|_| "vi".into());
        let bin = editor.split_whitespace().next().unwrap_or("vi").to_string();
        let name = Path::new(&bin)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("")
            .to_string();
        let terminal_editor = [
            "vi", "vim", "nvim", "nano", "emacs", "hx", "helix", "micro", "kak", "mg",
        ]
        .contains(&name.as_str());
        let target = path.to_string_lossy().to_string();
        if terminal_editor {
            let line_arg = line.map(|l| format!(" +{l}")).unwrap_or_default();
            let cwd = path.parent().map(Path::to_path_buf);
            if let Some(id) = self.spawn(NewSession {
                cwd,
                split: Some(false),
                ..Default::default()
            }) && let Some(e) = self.panes.get(&id)
            {
                e.pane.write(
                    format!("{editor}{line_arg} {}\r", hooks::shell_quote(&target)).into_bytes(),
                );
            }
        } else {
            let mut cmd = std::process::Command::new("/bin/sh");
            let loc = match (line, name.as_str()) {
                (Some(l), "code" | "cursor" | "zed" | "subl") => format!("{target}:{l}"),
                _ => target,
            };
            let goto = if matches!(name.as_str(), "code" | "cursor") {
                " -g"
            } else {
                ""
            };
            cmd.arg("-c")
                .arg(format!("{editor}{goto} {}", hooks::shell_quote(&loc)));
            if let Err(e) = cmd.spawn() {
                self.toast(format!("Could not start {editor}: {e}"));
            }
        }
    }
}

#[derive(Clone)]
enum UpdateState {
    Idle,
    Checking,
    UpToDate,
    Available(promptly_core::update::Release),
    Working(String),
    Ready {
        version: String,
        target: promptly_core::update::InstallTarget,
        exe: PathBuf,
    },
    Failed(String),
}

/// Version used for update comparison. `PROMPTLY_FAKE_VERSION` lets a test
/// build pretend to be older to exercise the update flow.
fn current_version() -> String {
    std::env::var("PROMPTLY_FAKE_VERSION").unwrap_or_else(|_| env!("CARGO_PKG_VERSION").to_string())
}

fn check_for_update(state: &Mutex<UpdateState>, ctx: &egui::Context, manual: bool) {
    // Never interrupt an install in progress.
    if matches!(
        *state.lock(),
        UpdateState::Working(_) | UpdateState::Ready { .. }
    ) {
        return;
    }
    *state.lock() = UpdateState::Checking;
    let next = match promptly_core::update::check(&current_version()) {
        Ok(Some(r)) => UpdateState::Available(r),
        Ok(None) => UpdateState::UpToDate,
        Err(e) if manual => UpdateState::Failed(format!("Could not check for updates: {e}")),
        Err(_) => UpdateState::Idle, // background checks fail quietly (offline)
    };
    *state.lock() = next;
    ctx.request_repaint();
}

fn install_update(
    state: &Mutex<UpdateState>,
    ctx: &egui::Context,
    release: promptly_core::update::Release,
) {
    use promptly_core::update;
    let set = |s: UpdateState| {
        *state.lock() = s;
        ctx.request_repaint();
    };
    let target = match update::install_target() {
        Ok(t) => t,
        Err(e) => return set(UpdateState::Failed(e)),
    };
    let work = promptly_core::paths::data_dir()
        .join("updates")
        .join(release.version());
    let progress = |m: &str| set(UpdateState::Working(m.to_string()));
    let result = update::download_and_verify(&release, &work, &progress).and_then(|staged| {
        progress("Installing…");
        update::install(&staged, &target)
    });
    let _ = std::fs::remove_dir_all(&work);
    match result {
        Ok(exe) => set(UpdateState::Ready {
            version: release.version().to_string(),
            target,
            exe,
        }),
        Err(e) => set(UpdateState::Failed(e)),
    }
}

/// Scenes rendered by the offscreen screenshot test (`shots.rs`).
#[cfg(test)]
pub type Scene = (&'static str, fn(&mut App));

#[cfg(test)]
impl App {
    /// Marketing renders: start a real Claude session in `cwd`.
    pub fn demo_claude(&mut self, cwd: &str) -> Option<PaneId> {
        self.spawn(NewSession {
            cwd: Some(cwd.into()),
            claude: true,
            ..Default::default()
        })
    }

    /// Visible text of a pane (marketing renders).
    pub fn demo_screen(&self, id: PaneId) -> String {
        self.panes
            .get(&id)
            .map(|e| term_view::screen_text(&e.pane, 200).join("\n"))
            .unwrap_or_default()
    }

    /// Type raw bytes into a pane.
    pub fn demo_type(&self, id: PaneId, bytes: &[u8]) {
        if let Some(e) = self.panes.get(&id) {
            e.pane.write(bytes.to_vec());
        }
    }

    /// Send a message the way the composer does.
    pub fn demo_send(&mut self, id: PaneId, text: &str) {
        self.send_message(id, text, &[]);
    }

    /// The session's own edits: (path, added, removed) per file.
    pub fn demo_session_changes(&self, id: PaneId) -> Vec<(String, u32, u32)> {
        let (cwd, base) = {
            let c = self.core.lock();
            let Some(m) = c.sessions.get(&id) else {
                return vec![];
            };
            (m.cwd.clone(), m.baselines.clone())
        };
        promptly_core::session_changes::diff(&cwd, &base)
            .map(|d| {
                d.files
                    .into_iter()
                    .map(|f| (f.path, f.added, f.removed))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Make an account (or local model) the active one.
    pub fn demo_use_account(&mut self, id: &str) {
        self.switch_account(id);
    }

    /// The session's account id, reported cost and reported model.
    pub fn demo_session_account(
        &self,
        id: PaneId,
    ) -> Option<(String, Option<f64>, Option<String>)> {
        self.core
            .lock()
            .sessions
            .get(&id)
            .map(|m| (m.account.clone(), m.status.cost_usd, m.status.model.clone()))
    }

    /// Extra `claude` arguments for new sessions (tests).
    pub fn demo_claude_args(&mut self, args: &[&str]) {
        self.cfg.claude.extra_args = args.iter().map(|a| a.to_string()).collect();
    }

    /// The permission prompt on screen, and answering it like the buttons do.
    pub fn demo_permission(&self, id: PaneId) -> Option<promptly_core::permission::Prompt> {
        self.permission_prompt(id)
    }

    pub fn demo_answer(&mut self, id: PaneId, choice: u8) {
        self.answer_permission(id, choice);
    }

    /// Files in the session's This session / Last prompt views (tests).
    pub fn demo_changes(&self, id: PaneId, turn: bool) -> Vec<(String, u32, u32)> {
        let (cwd, base) = {
            let c = self.core.lock();
            let Some(m) = c.sessions.get(&id) else {
                return vec![];
            };
            (
                m.cwd.clone(),
                if turn {
                    m.turn_baselines.clone()
                } else {
                    m.baselines.clone()
                },
            )
        };
        promptly_core::session_changes::diff(&cwd, &base)
            .map(|d| {
                d.files
                    .into_iter()
                    .map(|f| (f.path, f.added, f.removed))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Revert a file in the review's current view, like the Revert button.
    pub fn demo_revert_file(&mut self, path: &str) -> Result<String, String> {
        let d = self.review.shown().cloned().ok_or("review not loaded")?;
        let fi = d
            .files
            .iter()
            .position(|f| f.path == path)
            .ok_or("file not listed")?;
        self.review.demo_do_revert(&d, fi)
    }

    /// Draft a commit message with Claude, like the sheet's button (blocking).
    pub fn demo_commit_message(&self, root: &std::path::Path) -> Result<String, String> {
        let launch = self.claude_launch(root.to_path_buf());
        let diff = promptly_core::git::pending_diff_text(root, 30_000);
        crate::ask::claude_text(
            &launch,
            "You write git commit messages. Reply with only the message: a subject line of at most 72 characters in the imperative mood, then a blank line and a few short bullet points if the change needs them. No code fences.",
            &format!("Write the commit message for these changes:\n\n{diff}"),
        )
    }

    /// The session's state (tests).
    pub fn demo_state(&self, id: PaneId) -> Option<SessionState> {
        self.core.lock().sessions.get(&id).map(|m| m.state())
    }

    /// Start a plain shell in `cwd` (tests).
    pub fn demo_shell(&mut self, cwd: &str) -> Option<PaneId> {
        self.spawn(NewSession {
            cwd: Some(cwd.into()),
            ..Default::default()
        })
    }

    /// Open the review pane full-width on a scope (tests).
    pub fn demo_review(&mut self, scope: promptly_core::git::DiffScope, commit: Option<String>) {
        self.review_open = true;
        self.review_full = true;
        self.settings_open = false;
        self.review.scope = scope;
        self.review.commit = commit;
    }

    pub fn demo_review_shown(&self) -> Option<promptly_core::git::ReviewDiff> {
        self.review.shown().cloned()
    }

    /// Switch theme like the Settings picker does (tests).
    pub fn demo_theme(&mut self, name: &str) {
        theme::set(name);
        self.theme_name = name.to_string();
        if theme::current().light {
            self.appearance = Appearance::Light;
            self.light_theme = name.to_string();
        } else {
            self.appearance = Appearance::Dark;
            self.dark_theme = name.to_string();
        }
        theme::apply_chrome(&self.ctx, false);
    }

    pub fn demo_settings_tab(&mut self, tab: usize) {
        self.settings_open = true;
        self.review_open = false;
        self.ctx
            .data_mut(|d| d.insert_temp(egui::Id::new("settings-tab"), tab));
    }

    pub fn demo_budgets(&mut self, session: Option<f64>, daily: Option<f64>, spent: f64) {
        self.session_budget = session;
        self.daily_budget = daily;
        let mut c = self.core.lock();
        c.budgets = crate::session::Budgets { session, daily };
        c.spend.total = spent;
    }

    pub fn demo_add_prompt(&mut self, name: &str, body: &str) {
        self.prompts.push(promptly_core::prompts::SavedPrompt {
            name: name.into(),
            body: body.into(),
            project: None,
        });
        let _ = promptly_core::prompts::save(&self.prompts);
    }

    /// Pick a saved prompt from the input's + menu.
    pub fn demo_use_prompt(&mut self, i: usize) {
        self.settings_open = false;
        let p = self.prompts[i].clone();
        self.composer.use_prompt(p);
    }

    pub fn demo_composer_text(&self) -> String {
        self.composer.text.clone()
    }

    pub fn demo_export(&self, id: PaneId) -> Result<PathBuf, String> {
        self.export_session(id)
    }

    pub fn demo_flow(
        &mut self,
        task: &str,
        repo: &Path,
        opts: promptly_core::flow::Options,
    ) -> Result<String, String> {
        let id = self.start_flow(task, repo, opts)?;
        self.show_flow(&id);
        Ok(id)
    }

    pub fn demo_flow_state(&self, id: &str) -> Option<promptly_core::flow::Flow> {
        self.flows.store.get(id).cloned()
    }

    pub fn demo_flow_pane(&self, id: &str, role: promptly_core::flow::Role) -> Option<PaneId> {
        self.flow_pane(self.flows.store.get(id)?, role)
    }

    pub fn demo_flow_open(&mut self, id: &str) {
        self.show_flow(id);
    }

    pub fn demo_flow_sheet(&mut self) {
        self.run(Action::NewFlow);
    }

    pub fn demo_board(&mut self, view: &str, pick: Option<PaneId>) {
        self.settings_open = false;
        self.review_open = false;
        self.grid_mode = true;
        self.board_view = match view {
            "list" => BoardView::List,
            "sessions" => BoardView::Sessions,
            _ => BoardView::Board,
        };
        self.board_pick = pick;
    }

    pub fn demo_lane(&self, id: PaneId) -> Option<&'static str> {
        self.card_info(id).map(|c| match c.lane {
            Lane::NeedsYou => "needs-you",
            Lane::Working => "working",
            Lane::Done => "done",
        })
    }

    /// ⌘-click on a link in the terminal (screenshots).
    pub fn demo_open_link(&mut self, target: &str) {
        self.open_link(target, None);
    }

    pub fn demo_close_overlays(&mut self) {
        self.preview = None;
        self.settings_open = false;
        self.grid_mode = false;
        self.review_open = false;
        self.review_full = false;
    }

    /// Claude is working on a turn.
    pub fn demo_working(&self, id: PaneId) -> bool {
        self.core
            .lock()
            .sessions
            .get(&id)
            .is_some_and(|m| m.state() == SessionState::Working)
    }

    /// The session finished a turn and reported its cost.
    pub fn demo_settled(&self, id: PaneId) -> bool {
        self.core.lock().sessions.get(&id).is_some_and(|m| {
            m.status.cost_usd.is_some()
                && matches!(
                    m.state(),
                    SessionState::Idle | SessionState::Done | SessionState::WaitingInput
                )
        })
    }

    pub fn demo_view(&mut self, review: bool, usage: bool, palette: bool) {
        self.review_open = review;
        self.review_full = false;
        self.usage_mode = usage;
        self.palette = None;
        if palette {
            self.run(Action::Palette);
        }
    }

    /// Ask for a harmless command (the Enter-runs-it check).
    pub fn run_ask_scene(&mut self) {
        if let Some(id) = self.active {
            self.ask = None;
            self.composer.text.clear();
            self.composer.focus_requested = true;
            self.start_ask(id, "print the word promptly-ok".into());
        }
    }

    /// A command suggestion or update check is still running.
    pub fn ask_pending(&self) -> bool {
        self.ask
            .as_ref()
            .is_some_and(|a| matches!(a.status(), crate::ask::Status::Thinking))
            || matches!(*self.update.lock(), UpdateState::Checking)
    }
}

#[cfg(test)]
pub fn shot_scenes() -> Vec<Scene> {
    vec![
        ("02-repo-review", |a| {
            a.spawn(NewSession {
                cwd: Some("/tmp/prdemo2".into()),
                ..Default::default()
            });
            a.review_open = true;
        }),
        ("03-review-full", |a| a.run(Action::ReviewFull)),
        ("04-composer-slash", |a| {
            a.run(Action::ReviewFull);
            a.review_open = false;
            a.composer.text = "/re".into();
            a.composer.focus_requested = true;
        }),
        ("05-thinking", |a| {
            a.composer.text.clear();
            a.show_thinking = true;
            a.thinking_open = true;
        }),
        ("06-usage", |a| a.run(Action::Usage)),
        ("07-palette", |a| {
            a.run(Action::Usage);
            a.run(Action::Palette);
        }),
        ("08-settings", |a| {
            a.palette = None;
            a.settings_open = true;
        }),
        ("09-accounts-settings", |a| {
            a.ctx
                .data_mut(|d| d.insert_temp(egui::Id::new("settings-tab"), 1usize));
        }),
        ("10-add-account", |a| {
            a.settings_open = false;
            a.add_account = Some("Client".into());
        }),
        ("11-second-account-shell", |a| {
            a.add_account = None;
            a.usage_mode = false;
            let other = a
                .core
                .lock()
                .accounts
                .iter()
                .find(|x| !x.is_home)
                .map(|x| x.id.clone());
            if let Some(id) = a.spawn(NewSession {
                cwd: Some("/tmp".into()),
                account: other,
                ..Default::default()
            }) && let Some(e) = a.panes.get(&id)
            {
                e.pane.write(
                    b"clear; echo \"CLAUDE_CONFIG_DIR=${CLAUDE_CONFIG_DIR:-<unset>}\"\r".to_vec(),
                );
            }
        }),
        ("12-home-account-shell", |a| {
            let home = a.core.lock().accounts[0].id.clone();
            if let Some(id) = a.spawn(NewSession {
                cwd: Some("/tmp".into()),
                account: Some(home),
                ..Default::default()
            }) && let Some(e) = a.panes.get(&id)
            {
                e.pane.write(
                    b"clear; echo \"CLAUDE_CONFIG_DIR=${CLAUDE_CONFIG_DIR:-<unset>}\"\r".to_vec(),
                );
            }
        }),
        ("14-ask-chip", |a| {
            a.composer.text = "Install nvm using brew".into();
            a.composer.focus_requested = true;
        }),
        ("15-ask-card", |a| {
            a.composer.text.clear();
            if let Some(id) = a.active {
                a.start_ask(id, "Install nvm using brew".into());
            }
        }),
        ("16-ask-danger", |a| {
            if let Some(id) = a.active {
                a.ask = None;
                a.start_ask(id, "delete every node_modules folder under my home".into());
            }
        }),
        ("21-ligatures-on", |a| {
            a.settings_open = false;
            a.ask = None;
            a.thinking_open = false;
            if let Some(id) = a.spawn(NewSession {
                cwd: Some("/tmp".into()),
                ..Default::default()
            }) && let Some(e) = a.panes.get(&id)
            {
                e.pane.write(
                    b"clear; printf '%s\\n' 'fn add(a: i32) -> i32 { a => b; x != y; z === w; p >= q && r <= s |> t :: u }'\r"
                        .to_vec(),
                );
            }
        }),
        ("22-ligatures-off", |a| a.ligatures = false),
        ("23-font-settings", |a| {
            a.ligatures = true;
            a.settings_open = true;
            a.ctx
                .data_mut(|d| d.insert_temp(egui::Id::new("settings-tab"), 2usize));
        }),
        ("20-update-available", |a| {
            a.ask = None;
            a.settings_open = true;
            a.ctx
                .data_mut(|d| d.insert_temp(egui::Id::new("settings-tab"), 4usize));
            a.run(Action::CheckUpdates);
        }),
        ("17-open-other-account", |a| {
            a.ask = None;
            let other = {
                let c = a.core.lock();
                c.sessions
                    .iter()
                    .find(|(_, m)| m.account != c.active_account)
                    .map(|(id, _)| *id)
            };
            if let Some(id) = other {
                a.open_session(id);
            }
        }),
    ]
}

/// Light or dark: follow macOS, or keep one.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
enum Appearance {
    #[default]
    Auto,
    Light,
    Dark,
}

/// Appearance and the theme for each mode. Prefs from before the setting
/// existed keep what the user chose: a theme they picked stays, in its own
/// mode; the default theme becomes Auto.
fn appearance_from(p: &Prefs) -> (Appearance, String, String) {
    let (light, dark) = (theme::DEFAULT_LIGHT.to_string(), theme::DEFAULT.to_string());
    match p.appearance {
        Some(a) => (a, p.light_theme.clone(), p.dark_theme.clone()),
        None if p.theme == theme::DEFAULT => (Appearance::Auto, light, dark),
        None if theme::find(&p.theme).is_some_and(|t| t.light) => {
            (Appearance::Light, p.theme.clone(), dark)
        }
        None => (Appearance::Dark, light, p.theme.clone()),
    }
}

/// Interface preferences changed from Settings, remembered between launches.
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(default)]
struct Prefs {
    show_thinking: bool,
    show_claude_input: bool,
    thinking_open: bool,
    reduce_motion: bool,
    option_as_meta: bool,
    high_contrast: bool,
    ai_commands: bool,
    ai_output: bool,
    ai_model: String,
    terminal_font: String,
    ligatures: bool,
    theme: String,
    /// None in prefs saved before there was an Appearance setting.
    appearance: Option<Appearance>,
    light_theme: String,
    dark_theme: String,
    keybindings: std::collections::BTreeMap<String, String>,
    #[serde(default)]
    session_budget: Option<f64>,
    #[serde(default)]
    daily_budget: Option<f64>,
    crash_ask_off: bool,
}

impl Default for Prefs {
    fn default() -> Self {
        Self {
            show_thinking: false,
            show_claude_input: false,
            thinking_open: false,
            reduce_motion: false,
            option_as_meta: false,
            high_contrast: false,
            ai_commands: true,
            ai_output: true,
            ai_model: "sonnet".into(),
            terminal_font: crate::fonts::BUILTIN.into(),
            ligatures: true,
            theme: theme::DEFAULT.into(),
            appearance: None,
            light_theme: theme::DEFAULT_LIGHT.into(),
            dark_theme: theme::DEFAULT.into(),
            keybindings: Default::default(),
            session_budget: None,
            daily_budget: None,
            crash_ask_off: false,
        }
    }
}

impl Prefs {
    fn path() -> PathBuf {
        promptly_core::paths::data_dir().join("prefs.json")
    }
    fn load() -> Self {
        std::fs::read(Self::path())
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default()
    }
    fn save(&self) {
        if let Ok(b) = serde_json::to_vec_pretty(self) {
            let p = Self::path();
            if let Some(d) = p.parent() {
                let _ = std::fs::create_dir_all(d);
            }
            let _ = promptly_core::util::write_private(&p, &b);
        }
    }
}

/// Arguments that make the user's login shell exec `bin args...`, so PATH
/// (nvm, ~/.local/bin) matches what they get in their own terminal.
pub fn login_shell_exec(shell: &str, bin: String, args: Vec<String>) -> Vec<String> {
    let sh_name = Path::new(shell)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("");
    if sh_name == "fish" {
        let cmd = std::iter::once(bin)
            .chain(args)
            .map(|a| hooks::shell_quote(&a))
            .collect::<Vec<_>>()
            .join(" ");
        vec!["-l".into(), "-c".into(), format!("exec {cmd}")]
    } else {
        let mut v = vec![
            "-l".into(),
            "-i".into(),
            "-c".into(),
            r#"exec "$0" "$@""#.into(),
            bin,
        ];
        v.extend(args);
        v
    }
}

/// A theme preview: its window chrome, accent and terminal colors.
fn theme_card(ui: &mut egui::Ui, p: &theme::Palette, w: f32, selected: bool) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(w, 92.0), egui::Sense::click());
    let h = kit::hover_t(ui, &resp);
    let painter = ui.painter_at(rect);
    let r = egui::CornerRadius::same(9);
    painter.rect_filled(rect, r, p.bg_main);
    // Sidebar strip with two "rows", one active.
    let side = egui::Rect::from_min_size(rect.min, egui::vec2(w * 0.28, 66.0));
    painter.rect_filled(
        side,
        egui::CornerRadius {
            nw: 9,
            ..Default::default()
        },
        p.bg_sidebar,
    );
    for (i, c) in [p.active, p.hover].into_iter().enumerate() {
        painter.rect_filled(
            egui::Rect::from_min_size(
                side.min + egui::vec2(6.0, 10.0 + i as f32 * 14.0),
                egui::vec2(side.width() - 12.0, 9.0),
            ),
            3.0,
            c,
        );
    }
    // "Code" lines in terminal colors, and an accent button.
    let x0 = side.max.x + 10.0;
    let lines = [(p.ansi[4], 0.55), (p.ansi[2], 0.4), (p.ansi[5], 0.65)];
    for (i, (c, frac)) in lines.into_iter().enumerate() {
        painter.rect_filled(
            egui::Rect::from_min_size(
                egui::pos2(x0, rect.min.y + 12.0 + i as f32 * 12.0),
                egui::vec2((rect.max.x - x0 - 10.0) * frac, 5.0),
            ),
            2.5,
            theme::c32(c),
        );
    }
    painter.rect_filled(
        egui::Rect::from_min_size(
            egui::pos2(rect.max.x - 34.0, rect.min.y + 48.0),
            egui::vec2(24.0, 10.0),
        ),
        3.0,
        p.accent,
    );
    // Name bar.
    let bar = egui::Rect::from_min_max(egui::pos2(rect.min.x, rect.max.y - 26.0), rect.max);
    painter.rect_filled(
        bar,
        egui::CornerRadius {
            sw: 9,
            se: 9,
            ..Default::default()
        },
        p.bg_elevated,
    );
    painter.text(
        bar.left_center() + egui::vec2(10.0, 0.0),
        egui::Align2::LEFT_CENTER,
        p.name,
        FontId::proportional(12.0),
        p.text,
    );
    if selected {
        kit::paint_icon(
            ui,
            egui::Rect::from_center_size(
                bar.right_center() - egui::vec2(14.0, 0.0),
                egui::vec2(12.0, 12.0),
            ),
            Icon::Check,
            p.accent,
        );
    }
    let stroke = if selected {
        egui::Stroke::new(2.0, theme::tokens::ACCENT())
    } else {
        egui::Stroke::new(
            1.0,
            kit::mix(theme::tokens::BORDER(), theme::tokens::TEXT_3(), h),
        )
    };
    painter.rect_stroke(rect, r, stroke, egui::StrokeKind::Inside);
    resp.on_hover_text(p.name)
}

/// Approve / deny buttons for Claude's permission prompt: exactly Claude's
/// own choices. Returns the choice clicked.
fn permission_buttons(
    ui: &mut egui::Ui,
    prompt: Option<&promptly_core::permission::Prompt>,
    detail: Option<&str>,
) -> Option<u8> {
    use theme::tokens as t;
    let mut picked = None;
    ui.vertical(|ui| {
        ui.label(
            RichText::new(
                prompt
                    .map(|p| p.question.as_str())
                    .unwrap_or("Claude needs your approval"),
            )
            .size(13.0)
            .strong()
            .color(t::TEXT()),
        );
        let request: Vec<String> = match prompt {
            Some(p) if !p.request.is_empty() => p.request.clone(),
            _ => detail.map(|d| vec![d.to_string()]).unwrap_or_default(),
        };
        for line in request.iter().take(6) {
            ui.label(
                RichText::new(line)
                    .monospace()
                    .size(12.0)
                    .color(t::TEXT_1()),
            );
        }
        let Some(p) = prompt else {
            ui.label(
                RichText::new("Answer in the terminal below.")
                    .size(12.0)
                    .color(t::TEXT_2()),
            );
            return;
        };
        ui.add_space(6.0);
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = egui::vec2(6.0, 6.0);
            for (n, label) in &p.options {
                // Keep buttons short: drop Claude's trailing hints.
                let short = label
                    .split(" · ")
                    .next()
                    .unwrap_or(label)
                    .split(" (")
                    .next()
                    .unwrap_or(label);
                let short: String = if short.chars().count() > 44 {
                    format!("{}…", short.chars().take(42).collect::<String>().trim_end())
                } else {
                    short.to_string()
                };
                let text = format!("{n}  {short}");
                let r = if Some(*n) == p.approve_option() {
                    kit::primary_button(ui, Some(Icon::Check), &text, None, false)
                } else {
                    kit::secondary_button(ui, None, &text)
                };
                if r.on_hover_text(label.as_str()).clicked() {
                    picked = Some(*n);
                }
            }
        });
    });
    picked
}

/// How the overview shows sessions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum BoardView {
    #[default]
    Board,
    List,
    Sessions,
}

/// Board columns.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Lane {
    NeedsYou,
    Working,
    Done,
}

/// What the board shows about a session.
struct CardInfo {
    id: PaneId,
    name: String,
    st: SessionState,
    claude: bool,
    lane: Lane,
    detail: Option<String>,
    branch: Option<String>,
    folder: String,
    model: Option<String>,
    cost: Option<f64>,
    account: Option<String>,
    steps: Vec<promptly_core::transcript::Step>,
    started: Instant,
}

/// "2h 5m", "3m", "40s".
fn fmt_elapsed(d: Duration) -> String {
    let s = d.as_secs();
    match s {
        0..=59 => format!("{s}s"),
        60..=3599 => format!("{}m", s / 60),
        _ => format!("{}h {}m", s / 3600, s / 60 % 60),
    }
}

/// A result a background thread fills in.
type Pending<T> = Arc<Mutex<Option<Result<T, String>>>>;

/// The commit sheet's state.
struct CommitSheet {
    root: PathBuf,
    message: String,
    /// "Write with Claude" in flight.
    writing: Option<Pending<String>>,
    /// Commit and then push.
    push: bool,
}

/// Show a file in Finder (or its folder on Linux).
fn reveal_in_finder(path: &Path) {
    #[cfg(target_os = "macos")]
    let _ = std::process::Command::new("open")
        .arg("-R")
        .arg(path)
        .spawn();
    #[cfg(not(target_os = "macos"))]
    if let Some(dir) = path.parent() {
        let _ = std::process::Command::new("xdg-open").arg(dir).spawn();
    }
}

/// Settings-row control: a switch bound to `on`; yields whether it changed.
fn switch(on: &mut bool) -> impl FnOnce(&mut egui::Ui) -> bool + '_ {
    move |ui| kit::toggle_switch(ui, on).changed()
}

/// Lets the user move the window by dragging empty chrome (needed with the
/// unified macOS title bar). Double-click zooms, like a native title bar.
fn window_drag_zone(
    ui: &mut egui::Ui,
    rect: egui::Rect,
    id: impl std::hash::Hash + std::fmt::Debug,
) {
    let r = ui.interact(rect, egui::Id::new(id), egui::Sense::click_and_drag());
    if r.drag_started() {
        ui.ctx().send_viewport_cmd(egui::ViewportCommand::StartDrag);
    }
    if r.double_clicked() {
        let max = ui.ctx().input(|i| i.viewport().maximized.unwrap_or(false));
        ui.ctx()
            .send_viewport_cmd(egui::ViewportCommand::Maximized(!max));
    }
}

/// Tinted inline notice under a pane header.
fn callout(ui: &mut egui::Ui, color: Color32, body: impl FnOnce(&mut egui::Ui)) {
    egui::Frame::new()
        .fill(color.gamma_multiply(0.10))
        .stroke(egui::Stroke::new(1.0, color.gamma_multiply(0.35)))
        .corner_radius(egui::CornerRadius::same(8))
        .inner_margin(egui::Margin::symmetric(12, 8))
        .outer_margin(egui::Margin::symmetric(10, 6))
        .show(ui, |ui| {
            ui.horizontal_wrapped(body);
        });
}

/// Large borderless search input with a leading icon, used in pickers.
fn search_field(ui: &mut egui::Ui, text: &mut String, hint: &str) -> egui::Response {
    ui.horizontal(|ui| {
        let (r, _) = ui.allocate_exact_size(egui::vec2(18.0, 18.0), egui::Sense::hover());
        kit::paint_icon(ui, r, Icon::Search, theme::tokens::TEXT_3());
        let resp = ui.add(
            egui::TextEdit::singleline(text)
                .frame(egui::Frame::NONE)
                .font(egui::FontId::proportional(16.0))
                .hint_text(
                    RichText::new(hint)
                        .size(16.0)
                        .color(theme::tokens::TEXT_3()),
                )
                .desired_width(f32::INFINITY),
        );
        resp.request_focus();
        resp
    })
    .inner
    .on_hover_cursor(egui::CursorIcon::Text)
    .union(ui.separator())
}

/// Selectable picker row with optional subtitle and shortcut keycap.
fn list_item(
    ui: &mut egui::Ui,
    title: &str,
    subtitle: Option<&str>,
    shortcut: Option<&str>,
    selected: bool,
) -> egui::Response {
    use theme::tokens as t;
    let h = if subtitle.is_some() { 46.0 } else { 34.0 };
    let (rect, resp) =
        ui.allocate_exact_size(egui::vec2(ui.available_width(), h), egui::Sense::click());
    if resp.hovered() && !selected {
        ui.painter()
            .rect_filled(rect, egui::CornerRadius::same(7), t::HOVER());
    }
    if selected {
        ui.painter()
            .rect_filled(rect, egui::CornerRadius::same(7), t::ACTIVE());
        ui.painter().rect_filled(
            egui::Rect::from_min_size(rect.min + egui::vec2(0.0, 8.0), egui::vec2(3.0, h - 16.0)),
            egui::CornerRadius::same(2),
            t::ACCENT_HOVER(),
        );
        resp.scroll_to_me(None);
    }
    let max_w = rect.width() - 24.0 - if shortcut.is_some() { 90.0 } else { 0.0 };
    let col = if selected { t::TEXT() } else { t::TEXT_1() };
    let g = kit::elide(ui, title, egui::FontId::proportional(13.5), col, max_w);
    let ty = if subtitle.is_some() {
        rect.min.y + 7.0
    } else {
        rect.center().y - g.size().y / 2.0
    };
    ui.painter()
        .galley(egui::pos2(rect.min.x + 12.0, ty), g, col);
    if let Some(sub) = subtitle {
        let g = kit::elide(
            ui,
            sub,
            egui::FontId::proportional(11.5),
            t::TEXT_3(),
            max_w,
        );
        ui.painter().galley(
            egui::pos2(rect.min.x + 12.0, rect.min.y + 26.0),
            g,
            t::TEXT_3(),
        );
    }
    if let Some(sc) = shortcut {
        ui.painter().text(
            egui::pos2(rect.max.x - 12.0, rect.center().y),
            egui::Align2::RIGHT_CENTER,
            sc,
            egui::FontId::proportional(12.0),
            t::TEXT_3(),
        );
    }
    resp
}

fn footer_hints(ui: &mut egui::Ui, hints: &[(&str, &str)]) {
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 4.0;
        for (k, label) in hints {
            kit::kbd(ui, k);
            ui.label(
                RichText::new(*label)
                    .size(11.5)
                    .color(theme::tokens::TEXT_3()),
            );
            ui.add_space(8.0);
        }
    });
}

#[allow(dead_code)]
fn dot(ui: &mut egui::Ui, color: Color32) {
    let (r, _) = ui.allocate_exact_size(egui::vec2(8.0, 8.0), egui::Sense::hover());
    ui.painter().circle_filled(r.center(), 4.0, color);
}

fn fmt_dur(d: Duration) -> String {
    let s = d.as_secs();
    if s < 60 {
        format!("{s}s")
    } else if s < 3600 {
        format!("{}m{:02}s", s / 60, s % 60)
    } else {
        format!("{}h{:02}m", s / 3600, (s / 60) % 60)
    }
}

fn short_path(p: &str) -> String {
    let home = promptly_core::paths::home().to_string_lossy().to_string();
    match p.strip_prefix(&home) {
        Some(rest) => format!("~{rest}"),
        None => p.to_string(),
    }
}

fn open_external(target: &str) {
    let t = if let Some(rest) = target.strip_prefix("~/") {
        promptly_core::paths::home()
            .join(rest)
            .to_string_lossy()
            .to_string()
    } else {
        target.to_string()
    };
    // Only hand off schemes we understand; never run arbitrary strings.
    let ok = ["http://", "https://", "file://", "mailto:"]
        .iter()
        .any(|s| t.starts_with(s))
        || t.starts_with('/');
    if !ok {
        return;
    }
    let opener = if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    };
    let _ = std::process::Command::new(opener).arg(&t).spawn();
}

/// Parse `primary+shift+p` style shortcuts. `primary` is Cmd on macOS and
/// Ctrl+Shift on Linux (plain Ctrl belongs to the terminal there).
pub fn parse_shortcut(spec: &str) -> Option<KeyboardShortcut> {
    let mut m = Modifiers::NONE;
    let mut key = None;
    for part in spec.split('+').map(|s| s.trim().to_ascii_lowercase()) {
        match part.as_str() {
            "primary" => {
                if cfg!(target_os = "macos") {
                    m.mac_cmd = true;
                    m.command = true;
                } else {
                    if m.shift {
                        m.alt = true;
                    }
                    m.ctrl = true;
                    m.command = true;
                    m.shift = true;
                }
            }
            "cmd" | "super" => {
                m.mac_cmd = cfg!(target_os = "macos");
                m.command = true;
            }
            "ctrl" => {
                m.ctrl = true;
                if !cfg!(target_os = "macos") {
                    m.command = true;
                }
            }
            "shift" => {
                if m.shift && m.ctrl && !cfg!(target_os = "macos") {
                    m.alt = true; // primary already implies shift on Linux
                } else {
                    m.shift = true;
                }
            }
            "alt" | "option" => m.alt = true,
            k => key = parse_key(k),
        }
    }
    key.map(|k| KeyboardShortcut::new(m, k))
}

fn parse_key(k: &str) -> Option<Key> {
    Some(match k {
        "comma" | "," => Key::Comma,
        "equals" | "=" | "plus" => Key::Equals,
        "minus" | "-" => Key::Minus,
        "openbracket" | "[" => Key::OpenBracket,
        "closebracket" | "]" => Key::CloseBracket,
        "enter" => Key::Enter,
        "space" => Key::Space,
        "tab" => Key::Tab,
        other => {
            return Key::from_name(&other.to_ascii_uppercase()).or_else(|| Key::from_name(other));
        }
    })
}

/// Shortcuts: Settings overrides, then the config file, then defaults.
fn build_shortcuts(
    cfg: &Config,
    overrides: &std::collections::BTreeMap<String, String>,
) -> Vec<(Action, KeyboardShortcut)> {
    ACTIONS
        .iter()
        .filter_map(|(a, name, _, default)| {
            let spec = overrides
                .get(*name)
                .map(String::as_str)
                .or_else(|| cfg.binding(name))
                .unwrap_or(default);
            parse_shortcut(spec).map(|s| (*a, s))
        })
        .collect()
}

/// A captured key press as a shortcut spec ("cmd+shift+k"), or None for a
/// press that can't be a shortcut (no modifier on a letter, digit or symbol).
fn shortcut_spec(key: Key, m: Modifiers) -> Option<String> {
    let mut parts = vec![];
    if cfg!(target_os = "macos") {
        if m.mac_cmd || m.command {
            parts.push("cmd");
        }
        if m.ctrl {
            parts.push("ctrl");
        }
    } else if m.ctrl || m.command {
        parts.push("ctrl");
    }
    if m.alt {
        parts.push("alt");
    }
    if m.shift {
        parts.push("shift");
    }
    let name = key.name().to_ascii_lowercase();
    let is_fkey =
        name.starts_with('f') && name.len() > 1 && name[1..].chars().all(|c| c.is_ascii_digit());
    if (parts.is_empty() || parts == ["shift"]) && !is_fkey {
        return None; // plain typing keys stay typing keys
    }
    parts.push(&name);
    Some(parts.join("+"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shortcuts_parse() {
        let s = parse_shortcut("primary+shift+p").unwrap();
        assert_eq!(s.logical_key, Key::P);
        assert!(s.modifiers.shift);
        assert_eq!(
            parse_shortcut("primary+comma").unwrap().logical_key,
            Key::Comma
        );
        assert_eq!(
            parse_shortcut("primary+closebracket").unwrap().logical_key,
            Key::CloseBracket
        );
        assert!(parse_shortcut("").is_none());
        // Every default binding parses.
        for (_, name, _, d) in ACTIONS {
            if !d.is_empty() {
                assert!(parse_shortcut(d).is_some(), "{name}");
            }
        }
    }

    #[test]
    fn default_shortcuts_are_unique() {
        let cfg = Config::default();
        let s = build_shortcuts(&cfg, &Default::default());
        for (i, (a, x)) in s.iter().enumerate() {
            for (b, y) in &s[i + 1..] {
                assert!(
                    !(x.logical_key == y.logical_key && x.modifiers == y.modifiers),
                    "{a:?} vs {b:?}"
                );
            }
        }
    }

    #[test]
    fn settings_overrides_win_and_can_unbind() {
        let mut cfg = Config::default();
        cfg.keybindings
            .insert("new_shell".into(), "cmd+shift+t".into());
        let mut ov = std::collections::BTreeMap::new();
        ov.insert("new_shell".to_string(), "cmd+alt+t".to_string());
        ov.insert("palette".to_string(), String::new());
        let s = build_shortcuts(&cfg, &ov);
        let find = |a: Action| s.iter().find(|(x, _)| *x == a).map(|(_, k)| *k);
        let shell = find(Action::NewShell).expect("bound");
        assert!(
            shell.modifiers.alt && shell.logical_key == Key::T,
            "override beats config"
        );
        assert!(find(Action::Palette).is_none(), "empty override unbinds");
        assert!(find(Action::NewClaude).is_some(), "others keep defaults");
    }

    #[test]
    fn captured_keys_become_specs() {
        let cmd = Modifiers {
            command: true,
            mac_cmd: cfg!(target_os = "macos"),
            ..Default::default()
        };
        let cmd_shift = Modifiers { shift: true, ..cmd };
        let spec = shortcut_spec(Key::K, cmd_shift).unwrap();
        let back = parse_shortcut(&spec).unwrap();
        assert_eq!(back.logical_key, Key::K);
        assert!(back.modifiers.shift && back.modifiers.command, "{spec}");
        assert_eq!(
            shortcut_spec(Key::K, Modifiers::NONE),
            None,
            "plain letters stay typing"
        );
        assert_eq!(shortcut_spec(Key::K, Modifiers::SHIFT), None);
        assert!(
            shortcut_spec(Key::F5, Modifiers::NONE).is_some(),
            "function keys alone are fine"
        );
        assert_eq!(
            parse_shortcut(&shortcut_spec(Key::Comma, cmd).unwrap())
                .unwrap()
                .logical_key,
            Key::Comma
        );
    }

    #[test]
    fn menu_bar_names_real_actions() {
        use crate::menu::{Entry, LAYOUT};
        for (menu, entries) in LAYOUT {
            for e in *entries {
                if let Entry::Action(name, _) = e {
                    assert!(
                        ACTIONS.iter().any(|(_, n, ..)| n == name),
                        "{menu} menu: no action named {name}"
                    );
                }
            }
        }
    }

    #[test]
    fn appearance_migrates_old_prefs() {
        let old = |theme: &str| Prefs {
            theme: theme.into(),
            ..Default::default()
        };
        // The default theme now follows the system.
        assert_eq!(appearance_from(&old("Promptly")).0, Appearance::Auto);
        // A theme someone picked stays, in its own mode.
        let (a, light, _) = appearance_from(&old("GitHub Light"));
        assert_eq!((a, light.as_str()), (Appearance::Light, "GitHub Light"));
        let (a, _, dark) = appearance_from(&old("Dracula"));
        assert_eq!((a, dark.as_str()), (Appearance::Dark, "Dracula"));
        // Saved with the setting: used as is.
        let p = Prefs {
            appearance: Some(Appearance::Dark),
            ..Default::default()
        };
        assert_eq!(appearance_from(&p).0, Appearance::Dark);
    }

    #[test]
    fn links_resolve_to_local_files() {
        let cwd = Path::new("/work/repo");
        assert_eq!(
            local_path("/tmp/a.png", Some(cwd)),
            Some(PathBuf::from("/tmp/a.png"))
        );
        assert_eq!(
            local_path("./shots/a.png", Some(cwd)),
            Some(PathBuf::from("/work/repo/./shots/a.png"))
        );
        assert_eq!(
            local_path("file:///Users/me/My%20Shot.png", None),
            Some(PathBuf::from("/Users/me/My Shot.png"))
        );
        assert_eq!(
            local_path("file://my-mac.local/tmp/x.png", None),
            Some(PathBuf::from("/tmp/x.png"))
        );
        assert_eq!(local_path("https://example.com/a.png", Some(cwd)), None);
        assert_eq!(local_path("./a.png", None), None);
        assert!(is_image(Path::new("/x/Shot.PNG")));
        assert!(!is_image(Path::new("/x/notes.md")));
    }
}
