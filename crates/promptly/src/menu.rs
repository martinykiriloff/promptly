//! The macOS menu bar. Its items are the same actions as the command palette,
//! with the user's own shortcuts, so a rebound shortcut shows up (and works)
//! in the menu too.
//!
//! macOS offers a key equivalent to the menu before the window sees it, so
//! once a shortcut is in the menu, the menu is what runs it. The Edit items
//! therefore stand in for what egui-winit does with those keys (Copy, Paste,
//! Undo…), and text fields and the terminal behave exactly as before.
//!
//! On other platforms there is no menu bar; every method is a no-op.

// Without a menu bar the layout and most picks go unused.
#![cfg_attr(not(target_os = "macos"), allow(dead_code))]

use egui::KeyboardShortcut;
use std::sync::atomic::{AtomicBool, Ordering};

/// An Edit command, replayed as the input egui would have received.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Edit {
    Undo,
    Redo,
    Cut,
    Copy,
    Paste,
    SelectAll,
}

/// Items AppKit implements itself.
#[derive(Clone, Copy, Debug)]
pub enum Native {
    About,
    Services,
    Hide,
    HideOthers,
    ShowAll,
    Quit,
    Minimize,
    Zoom,
    BringAllToFront,
}

pub enum Entry {
    /// Runs the action with this name (the app's action table). Its
    /// shortcut is whatever the user has bound.
    Action(&'static str, &'static str),
    Edit(Edit, &'static str),
    /// A menu-only command, handled by the app by its id.
    Command(&'static str, &'static str),
    Native(Native),
    Separator,
}

use Entry::*;

/// The menu bar, in Apple's order: app, File, Edit, View, then the app's
/// own menus, Window and Help. Titles follow Apple's style: title case,
/// and an ellipsis when the item asks for more before it acts.
pub const LAYOUT: &[(&str, &[Entry])] = &[
    (
        "Promptly",
        &[
            Native(self::Native::About),
            Action("check_updates", "Check for Updates…"),
            Separator,
            Action("settings", "Settings…"),
            Action("reload_config", "Reload Config File"),
            Separator,
            Native(self::Native::Services),
            Separator,
            Native(self::Native::Hide),
            Native(self::Native::HideOthers),
            Native(self::Native::ShowAll),
            Separator,
            Native(self::Native::Quit),
        ],
    ),
    (
        "File",
        &[
            Action("new_claude", "New Claude Session"),
            Action("new_claude_worktree", "New Claude Session in Worktree"),
            Action("new_shell", "New Shell"),
            Action("new_flow", "New Flow…"),
            Action("fan_out", "Fan Out Tasks…"),
            Separator,
            Action("history", "Resume Session…"),
            Separator,
            Action("export_session", "Export Conversation as Markdown"),
            Separator,
            Action("close_pane", "Close Session"),
        ],
    ),
    (
        "Edit",
        &[
            Edit(self::Edit::Undo, "Undo"),
            Edit(self::Edit::Redo, "Redo"),
            Separator,
            Edit(self::Edit::Cut, "Cut"),
            Edit(self::Edit::Copy, "Copy"),
            Edit(self::Edit::Paste, "Paste"),
            Edit(self::Edit::SelectAll, "Select All"),
            Separator,
            Action("search", "Find…"),
        ],
    ),
    (
        "View",
        &[
            Action("palette", "Command Palette…"),
            Separator,
            Action("toggle_grid", "Show All Sessions"),
            Action("usage", "Show Usage"),
            Separator,
            Action("toggle_review", "Show Review Pane"),
            Action("review_full", "Review All Changes"),
            Action("toggle_composer", "Show Composer"),
            Action("toggle_thinking", "Show Claude's Thinking"),
            Separator,
            Action("transcript_view", "Session Transcript"),
            Action("event_log", "Hook Event Log"),
            Separator,
            Action("font_up", "Bigger"),
            Action("font_down", "Smaller"),
        ],
    ),
    (
        "Session",
        &[
            Action("next_attention", "Go to Session That Needs You"),
            Action("next_pane", "Next Session"),
            Action("prev_pane", "Previous Session"),
            Separator,
            Action("split_right", "Split Right"),
            Action("split_down", "Split Down"),
            Separator,
            Action("ask_command", "Ask Claude for a Command…"),
            Separator,
            Action("switch_account", "Switch Claude Account…"),
            Action("add_account", "Add Claude Account…"),
            Action("remove_worktree", "Remove Worktree"),
        ],
    ),
    (
        "Window",
        &[
            Native(self::Native::Minimize),
            Native(self::Native::Zoom),
            Separator,
            Native(self::Native::BringAllToFront),
        ],
    ),
    (
        "Help",
        &[
            Command("help.docs", "Promptly Help"),
            Command("help.shortcuts", "Keyboard Shortcuts"),
            Separator,
            Command("help.issue", "Report an Issue…"),
            Action("copy_diagnostics", "Copy Diagnostics"),
        ],
    ),
];

/// What the user picked in the menu bar.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Picked {
    /// An action name from the app's action table.
    Action(String),
    Edit(Edit),
    /// A [`Entry::Command`] id.
    Command(String),
}

static ENABLED: AtomicBool = AtomicBool::new(false);

/// Let [`MenuBar::install`] build the menu bar. Only the app's own `main`
/// calls this: tests build the app off the main thread, where AppKit menus
/// must not be touched.
pub fn enable() {
    ENABLED.store(true, Ordering::Relaxed);
}

/// The input egui-winit produces for an Edit key, so text fields and the
/// terminal can't tell the menu ran it.
pub fn edit_events(e: Edit) -> Vec<egui::Event> {
    let cmd = egui::Modifiers {
        mac_cmd: cfg!(target_os = "macos"),
        command: true,
        ..Default::default()
    };
    let key = |key: egui::Key, modifiers: egui::Modifiers| {
        [true, false]
            .into_iter()
            .map(|pressed| egui::Event::Key {
                key,
                physical_key: Some(key),
                pressed,
                repeat: false,
                modifiers,
            })
            .collect()
    };
    match e {
        Edit::Undo => key(egui::Key::Z, cmd),
        Edit::Redo => key(egui::Key::Z, cmd | egui::Modifiers::SHIFT),
        Edit::SelectAll => key(egui::Key::A, cmd),
        Edit::Cut => vec![egui::Event::Cut],
        Edit::Copy => vec![egui::Event::Copy],
        // Like egui-winit: only text becomes a paste (an image is picked up
        // by the composer from the key press itself).
        Edit::Paste => arboard::Clipboard::new()
            .and_then(|mut c| c.get_text())
            .map(|t| t.replace("\r\n", "\n"))
            .ok()
            .filter(|t| !t.is_empty())
            .map(|t| vec![egui::Event::Paste(t)])
            .unwrap_or_default(),
    }
}

#[cfg(target_os = "macos")]
pub use mac::MenuBar;

#[cfg(not(target_os = "macos"))]
pub struct MenuBar;

#[cfg(not(target_os = "macos"))]
impl MenuBar {
    pub fn install(_: &egui::Context, _: &[(&'static str, KeyboardShortcut)]) -> Option<Self> {
        None
    }
    pub fn take_picked(&self) -> Vec<Picked> {
        vec![]
    }
    pub fn set_shortcuts(&self, _: &[(&'static str, KeyboardShortcut)]) {}
    pub fn set_label(&mut self, _: &str, _: &str) {}
    pub fn set_enabled(&mut self, _: bool, _: bool) {}
}

#[cfg(target_os = "macos")]
mod mac {
    use super::*;
    use muda::accelerator::{Accelerator, Code, Modifiers};
    use muda::{AboutMetadata, Menu, MenuEvent, MenuItem, PredefinedMenuItem, Submenu};
    use parking_lot::Mutex;
    use std::collections::HashMap;
    use std::sync::Arc;

    pub struct MenuBar {
        // Kept alive for as long as the menu bar shows it.
        _menu: Menu,
        /// Action items by action name.
        actions: HashMap<&'static str, MenuItem>,
        edits: Vec<MenuItem>,
        labels: HashMap<&'static str, String>,
        enabled: (bool, bool),
        picked: Arc<Mutex<Vec<String>>>,
    }

    impl MenuBar {
        /// Build the menu bar and make it the app's. Main thread only.
        pub fn install(
            ctx: &egui::Context,
            shortcuts: &[(&'static str, KeyboardShortcut)],
        ) -> Option<Self> {
            if !ENABLED.load(Ordering::Relaxed) {
                return None;
            }
            let picked = Arc::new(Mutex::new(Vec::new()));
            {
                let (picked, ctx) = (picked.clone(), ctx.clone());
                MenuEvent::set_event_handler(Some(Arc::new(move |e: MenuEvent| {
                    picked.lock().push(e.id.0);
                    ctx.request_repaint();
                })));
            }
            let menu = Menu::new();
            let mut actions = HashMap::new();
            let mut labels = HashMap::new();
            let mut edits = vec![];
            for (title, entries) in LAYOUT {
                let sub = Submenu::new(*title, true);
                for e in *entries {
                    let _ = match e {
                        Entry::Action(name, label) => {
                            let item = MenuItem::with_id(
                                format!("action:{name}"),
                                *label,
                                true,
                                shortcut_for(shortcuts, name).and_then(accelerator),
                            );
                            let r = sub.append(&item);
                            actions.insert(*name, item);
                            labels.insert(*name, label.to_string());
                            r
                        }
                        Entry::Edit(edit, label) => {
                            let item = MenuItem::with_id(
                                format!("edit:{edit:?}"),
                                *label,
                                true,
                                Some(edit_accelerator(*edit)),
                            );
                            let r = sub.append(&item);
                            edits.push(item);
                            r
                        }
                        Entry::Command(id, label) => {
                            sub.append(&MenuItem::with_id(format!("cmd:{id}"), *label, true, None))
                        }
                        Entry::Native(n) => sub.append(&native(*n)),
                        Entry::Separator => sub.append(&PredefinedMenuItem::separator()),
                    };
                }
                let _ = menu.append(&sub);
                match *title {
                    "Window" => sub.set_as_windows_menu_for_nsapp(),
                    "Help" => sub.set_as_help_menu_for_nsapp(),
                    _ => {}
                }
            }
            menu.init_for_nsapp();
            Some(Self {
                _menu: menu,
                actions,
                edits,
                labels,
                enabled: (true, true),
                picked,
            })
        }

        /// What was picked since the last call.
        pub fn take_picked(&self) -> Vec<Picked> {
            std::mem::take(&mut *self.picked.lock())
                .into_iter()
                .filter_map(|id| {
                    if let Some(name) = id.strip_prefix("action:") {
                        Some(Picked::Action(name.to_string()))
                    } else if let Some(cmd) = id.strip_prefix("cmd:") {
                        Some(Picked::Command(cmd.to_string()))
                    } else {
                        let e = id.strip_prefix("edit:")?;
                        [
                            Edit::Undo,
                            Edit::Redo,
                            Edit::Cut,
                            Edit::Copy,
                            Edit::Paste,
                            Edit::SelectAll,
                        ]
                        .into_iter()
                        .find(|x| format!("{x:?}") == e)
                        .map(Picked::Edit)
                    }
                })
                .collect()
        }

        /// Show (and take) the user's current shortcuts.
        pub fn set_shortcuts(&self, shortcuts: &[(&'static str, KeyboardShortcut)]) {
            for (name, item) in &self.actions {
                let _ = item.set_accelerator(shortcut_for(shortcuts, name).and_then(accelerator));
            }
        }

        /// Rename an item, e.g. "Show Review Pane" -> "Hide Review Pane".
        pub fn set_label(&mut self, action: &str, label: &str) {
            if let Some((name, item)) = self.actions.get_key_value(action)
                && self.labels.get(name).map(String::as_str) != Some(label)
            {
                item.set_text(label);
                self.labels.insert(name, label.to_string());
            }
        }

        /// Disabled items don't take their key equivalents, so the keys
        /// reach the window: used while a sheet is up (`actions`) and while
        /// Settings records a new shortcut (both).
        pub fn set_enabled(&mut self, actions: bool, edit: bool) {
            if self.enabled == (actions, edit) {
                return;
            }
            self.enabled = (actions, edit);
            for item in self.actions.values() {
                item.set_enabled(actions);
            }
            for item in &self.edits {
                item.set_enabled(edit);
            }
        }
    }

    fn shortcut_for<'a>(
        shortcuts: &'a [(&'static str, KeyboardShortcut)],
        name: &str,
    ) -> Option<&'a KeyboardShortcut> {
        shortcuts.iter().find(|(n, _)| *n == name).map(|(_, s)| s)
    }

    fn native(n: Native) -> PredefinedMenuItem {
        match n {
            Native::About => PredefinedMenuItem::about(
                Some("About Promptly"),
                Some(AboutMetadata {
                    name: Some("Promptly".into()),
                    version: Some(env!("CARGO_PKG_VERSION").into()),
                    copyright: Some("MIT License".into()),
                    ..Default::default()
                }),
            ),
            Native::Services => PredefinedMenuItem::services(None),
            Native::Hide => PredefinedMenuItem::hide(Some("Hide Promptly")),
            Native::HideOthers => PredefinedMenuItem::hide_others(None),
            Native::ShowAll => PredefinedMenuItem::show_all(None),
            Native::Quit => PredefinedMenuItem::quit(Some("Quit Promptly")),
            Native::Minimize => PredefinedMenuItem::minimize(None),
            Native::Zoom => PredefinedMenuItem::maximize(Some("Zoom")),
            Native::BringAllToFront => PredefinedMenuItem::bring_all_to_front(None),
        }
    }

    fn edit_accelerator(e: Edit) -> Accelerator {
        let (m, code) = match e {
            Edit::Undo => (Modifiers::META, Code::KeyZ),
            Edit::Redo => (Modifiers::META | Modifiers::SHIFT, Code::KeyZ),
            Edit::Cut => (Modifiers::META, Code::KeyX),
            Edit::Copy => (Modifiers::META, Code::KeyC),
            Edit::Paste => (Modifiers::META, Code::KeyV),
            Edit::SelectAll => (Modifiers::META, Code::KeyA),
        };
        Accelerator::new(m, code)
    }

    /// The menu's version of an egui shortcut; None for keys a menu can't show.
    fn accelerator(sc: &KeyboardShortcut) -> Option<Accelerator> {
        let mut m = Modifiers::empty();
        if sc.modifiers.mac_cmd || sc.modifiers.command {
            m |= Modifiers::META;
        }
        if sc.modifiers.ctrl {
            m |= Modifiers::CONTROL;
        }
        if sc.modifiers.alt {
            m |= Modifiers::ALT;
        }
        if sc.modifiers.shift {
            m |= Modifiers::SHIFT;
        }
        Some(Accelerator::new(m, code(sc.logical_key)?))
    }

    fn code(k: egui::Key) -> Option<Code> {
        use egui::Key as K;
        const LETTERS: [Code; 26] = [
            Code::KeyA,
            Code::KeyB,
            Code::KeyC,
            Code::KeyD,
            Code::KeyE,
            Code::KeyF,
            Code::KeyG,
            Code::KeyH,
            Code::KeyI,
            Code::KeyJ,
            Code::KeyK,
            Code::KeyL,
            Code::KeyM,
            Code::KeyN,
            Code::KeyO,
            Code::KeyP,
            Code::KeyQ,
            Code::KeyR,
            Code::KeyS,
            Code::KeyT,
            Code::KeyU,
            Code::KeyV,
            Code::KeyW,
            Code::KeyX,
            Code::KeyY,
            Code::KeyZ,
        ];
        const DIGITS: [Code; 10] = [
            Code::Digit0,
            Code::Digit1,
            Code::Digit2,
            Code::Digit3,
            Code::Digit4,
            Code::Digit5,
            Code::Digit6,
            Code::Digit7,
            Code::Digit8,
            Code::Digit9,
        ];
        const FKEYS: [Code; 12] = [
            Code::F1,
            Code::F2,
            Code::F3,
            Code::F4,
            Code::F5,
            Code::F6,
            Code::F7,
            Code::F8,
            Code::F9,
            Code::F10,
            Code::F11,
            Code::F12,
        ];
        // Letters, digits and F-keys by name ("N", "3", "F12").
        let name = k.name();
        let b = name.as_bytes();
        if b.len() == 1 && b[0].is_ascii_uppercase() {
            return Some(LETTERS[(b[0] - b'A') as usize]);
        }
        if b.len() == 1 && b[0].is_ascii_digit() {
            return Some(DIGITS[(b[0] - b'0') as usize]);
        }
        if let Some(n) = name.strip_prefix('F').and_then(|n| n.parse::<usize>().ok()) {
            return FKEYS.get(n.wrapping_sub(1)).copied();
        }
        Some(match k {
            K::Comma => Code::Comma,
            K::Period => Code::Period,
            K::Minus => Code::Minus,
            K::Equals | K::Plus => Code::Equal,
            K::OpenBracket => Code::BracketLeft,
            K::CloseBracket => Code::BracketRight,
            K::Slash => Code::Slash,
            K::Backslash => Code::Backslash,
            K::Semicolon => Code::Semicolon,
            K::Quote => Code::Quote,
            K::Backtick => Code::Backquote,
            K::Enter => Code::Enter,
            K::Tab => Code::Tab,
            K::Space => Code::Space,
            K::Escape => Code::Escape,
            K::Backspace => Code::Backspace,
            K::Delete => Code::Delete,
            K::ArrowUp => Code::ArrowUp,
            K::ArrowDown => Code::ArrowDown,
            K::ArrowLeft => Code::ArrowLeft,
            K::ArrowRight => Code::ArrowRight,
            K::Home => Code::Home,
            K::End => Code::End,
            K::PageUp => Code::PageUp,
            K::PageDown => Code::PageDown,
            _ => return None,
        })
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn keys_map_to_codes() {
            assert_eq!(code(egui::Key::N), Some(Code::KeyN));
            assert_eq!(code(egui::Key::Z), Some(Code::KeyZ));
            assert_eq!(code(egui::Key::Num3), Some(Code::Digit3));
            assert_eq!(code(egui::Key::F12), Some(Code::F12));
            assert_eq!(code(egui::Key::Equals), Some(Code::Equal));
            assert_eq!(code(egui::Key::CloseBracket), Some(Code::BracketRight));
        }
    }
}
