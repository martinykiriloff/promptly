//! Flows on screen: the "New flow" sheet, a flow's page, and its cards.

use super::*;
use promptly_core::flow::{Flow, Options, PauseKind, Role, Stage};
use theme::tokens as t;

pub(super) struct Sheet {
    task: String,
    repo: String,
    opts: Options,
    /// The repository the options are for; `None` if `repo` isn't one.
    root: Option<PathBuf>,
    /// The checkout has changes the flow won't see.
    dirty: bool,
    error: Option<String>,
}

const MODELS: [(&str, &str); 4] = [
    ("", "Default"),
    ("opus", "Opus"),
    ("sonnet", "Sonnet"),
    ("haiku", "Haiku"),
];

#[derive(Clone, Copy, PartialEq)]
enum Mark {
    Todo,
    Now,
    You,
    Ok,
    Bad,
}

/// The steps as shown, with how each one stands.
fn strip(f: &Flow) -> Vec<(&'static str, Mark)> {
    // Position of the current stage among the shown steps.
    let at = match f.stage {
        Stage::Plan | Stage::PlanCheck => 0,
        Stage::Setup | Stage::Build | Stage::Commit => 1,
        Stage::Test => 2,
        Stage::Review => 3,
        Stage::Approve => 4,
        Stage::Ship => 5,
        Stage::Done => 6,
        // Where it was stopped isn't kept; show what there is.
        Stage::Cancelled => match (&f.commit, &f.plan) {
            (Some(_), _) => 2,
            (None, Some(_)) => 1,
            _ => 0,
        },
    };
    let mut steps = vec![
        (0, "Plan"),
        (1, "Build"),
        (2, "Test"),
        (3, "Review"),
        (4, "You"),
        (5, "Ship"),
    ];
    if f.opts.test.trim().is_empty() {
        steps.retain(|s| s.0 != 2);
    }
    steps
        .into_iter()
        .map(|(i, name)| {
            let mark = if i == at && f.stage != Stage::Cancelled {
                if f.needs_you() { Mark::You } else { Mark::Now }
            } else if i >= at {
                Mark::Todo
            } else if (i == 2 && f.test.as_ref().is_some_and(|t| t.code != Some(0)))
                || (i == 3 && !f.approved_by_review)
            {
                Mark::Bad
            } else {
                Mark::Ok
            };
            (name, mark)
        })
        .collect()
}

fn mark_color(m: Mark) -> Color32 {
    match m {
        Mark::Todo => t::TEXT_3(),
        Mark::Now => theme::BLUE(),
        Mark::You => theme::AMBER(),
        Mark::Ok => theme::GREEN(),
        Mark::Bad => theme::RED(),
    }
}

pub(super) fn color(f: &Flow) -> Color32 {
    if f.needs_you() {
        theme::AMBER()
    } else {
        match f.stage {
            Stage::Done => theme::GREEN(),
            Stage::Cancelled => theme::MUTED(),
            _ => theme::BLUE(),
        }
    }
}

fn strip_ui(ui: &mut egui::Ui, f: &Flow, size: f32) {
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = 6.0;
        for (i, (name, mark)) in strip(f).into_iter().enumerate() {
            if i > 0 {
                ui.label(RichText::new("›").size(size).color(t::TEXT_3()));
            }
            let (r, _) = ui.allocate_exact_size(egui::vec2(size, size), egui::Sense::hover());
            let c = mark_color(mark);
            match mark {
                Mark::Ok => kit::paint_icon(ui, r, Icon::Check, c),
                Mark::Bad => kit::paint_icon(ui, r, Icon::Close, c),
                Mark::Todo => {
                    ui.painter()
                        .circle_stroke(r.center(), 3.0, egui::Stroke::new(1.0, c));
                }
                Mark::Now | Mark::You => {
                    ui.painter().circle_filled(r.center(), 3.5, c);
                }
            }
            let text = match mark {
                Mark::Todo => t::TEXT_3(),
                _ => t::TEXT_1(),
            };
            ui.label(RichText::new(name).size(size).color(text));
        }
    });
}

fn card<R>(ui: &mut egui::Ui, stroke: Color32, add: impl FnOnce(&mut egui::Ui) -> R) -> R {
    egui::Frame::new()
        .fill(t::BG_ELEVATED())
        .stroke(egui::Stroke::new(1.0, stroke))
        .corner_radius(egui::CornerRadius::same(10))
        .inner_margin(egui::Margin::same(16))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            add(ui)
        })
        .inner
}

fn small(ui: &mut egui::Ui, text: impl Into<String>) {
    ui.label(RichText::new(text).size(12.0).color(t::TEXT_3()));
}

/// Longer text in its own scroll area.
fn text_block(ui: &mut egui::Ui, id: &str, text: &str, mono: bool, height: f32) {
    egui::ScrollArea::vertical()
        .id_salt(id)
        .max_height(height)
        .auto_shrink([false, true])
        .show(ui, |ui| {
            let r = RichText::new(text).size(12.5).color(t::TEXT_1());
            let r = if mono { r.monospace().size(11.5) } else { r };
            ui.add(egui::Label::new(r).wrap().selectable(true));
        });
}

enum Do {
    ApprovePlan,
    Approve,
    SendBack,
    Resume,
    AsIs,
    Cancel,
    Remove,
    Open(Role),
    Changes,
    Url(String),
}

impl App {
    pub(super) fn open_flow_sheet(&mut self) {
        let mut s = Sheet {
            task: String::new(),
            repo: self.default_cwd().to_string_lossy().into(),
            opts: Options::default(),
            root: None,
            dirty: false,
            error: None,
        };
        // In a flow's worktree, the next flow belongs to its repository.
        let cwd = PathBuf::from(&s.repo);
        if let Some(f) = self
            .flows
            .store
            .flows
            .iter()
            .find(|f| cwd.starts_with(&f.worktree))
        {
            s.repo = f.repo.to_string_lossy().into();
        }
        self.check_sheet_repo(&mut s);
        self.flows.sheet = Some(s);
    }

    fn check_sheet_repo(&self, s: &mut Sheet) {
        let dir = config::expand_tilde(Path::new(s.repo.trim()));
        let root = dir.is_dir().then(|| git::repo_root(&dir)).flatten();
        if root != s.root {
            if let Some(r) = &root {
                s.opts = self.flows.store.options_for(r);
            }
            s.dirty = root.as_deref().and_then(git::is_dirty) == Some(true);
            s.root = root;
        }
    }

    pub(super) fn flow_sheet_ui(&mut self, ctx: &egui::Context) {
        let Some(mut s) = self.flows.sheet.take() else {
            return;
        };
        let unavailable = self.flows_unavailable();
        let (mut start, mut close, mut repo_changed) = (false, false, false);
        let modal = egui::Modal::new(egui::Id::new("new-flow"))
            .frame(kit::floating_frame())
            .show(ctx, |ui| {
                ui.set_width(580.0);
                ui.label(RichText::new("New flow").size(16.0).color(t::TEXT()));
                ui.label(
                    RichText::new(
                        "Claude plans, builds, tests and reviews the task on its own branch. \
                         Nothing is pushed until you approve it.",
                    )
                    .color(t::TEXT_2()),
                );
                ui.add_space(8.0);
                let field = |ui: &mut egui::Ui, label: &str, text: &mut String, hint: &str| {
                    let l = ui.label(RichText::new(label).size(12.0).color(t::TEXT_2()));
                    let r = ui
                        .add(
                            egui::TextEdit::singleline(text)
                                .desired_width(f32::INFINITY)
                                .margin(egui::Margin::symmetric(10, 6))
                                .hint_text(hint),
                        )
                        .labelled_by(l.id);
                    ui.add_space(6.0);
                    r
                };
                let task = ui.add(
                    egui::TextEdit::multiline(&mut s.task)
                        .desired_rows(5)
                        .desired_width(f32::INFINITY)
                        .margin(egui::Margin::same(10))
                        .hint_text("What should be different when this is done?"),
                );
                if s.task.is_empty() && ui.memory(|m| m.focused().is_none()) {
                    task.request_focus();
                }
                ui.add_space(6.0);
                repo_changed = field(ui, "Repository", &mut s.repo, "~/code/app").changed();
                field(
                    ui,
                    "Test command",
                    &mut s.opts.test,
                    "Leave empty to skip the test step",
                );
                field(
                    ui,
                    "Setup command, run once in the new worktree",
                    &mut s.opts.setup,
                    "Leave empty if there's nothing to install",
                );
                ui.horizontal(|ui| {
                    for role in Role::ALL {
                        let cur = s.opts.models.get(&role).cloned().unwrap_or_default();
                        let name = MODELS
                            .iter()
                            .find(|m| m.0 == cur)
                            .map_or(cur.as_str(), |m| m.1);
                        ui.label(RichText::new(role.label()).size(12.0).color(t::TEXT_2()));
                        egui::ComboBox::from_id_salt(("flow-model", role.label()))
                            .selected_text(name)
                            .width(96.0)
                            .show_ui(ui, |ui| {
                                for (value, name) in MODELS {
                                    if ui.selectable_label(cur == value, name).clicked() {
                                        if value.is_empty() {
                                            s.opts.models.remove(&role);
                                        } else {
                                            s.opts.models.insert(role, value.into());
                                        }
                                    }
                                }
                            });
                        ui.add_space(8.0);
                    }
                });
                ui.add_space(6.0);
                ui.checkbox(&mut s.opts.check_plan, "Show me the plan before building");
                ui.checkbox(
                    &mut s.opts.accept_edits,
                    "Let Build edit files in its worktree without asking",
                );
                let note = match (&s.error, unavailable, &s.root) {
                    (Some(e), ..) => Some((e.as_str(), theme::RED())),
                    (_, Some(why), _) => Some((why, theme::AMBER())),
                    (_, _, None) => Some(("Choose a folder in a git repository", theme::AMBER())),
                    _ if s.dirty => Some((
                        "Uncommitted changes in this folder won't be part of the flow",
                        theme::AMBER(),
                    )),
                    _ => None,
                };
                if let Some((n, c)) = note {
                    ui.add_space(6.0);
                    ui.label(RichText::new(n).size(12.0).color(c));
                }
                ui.add_space(10.0);
                ui.horizontal(|ui| {
                    if kit::secondary_button(ui, None, "Cancel").clicked()
                        || ui.input(|i| i.key_pressed(Key::Escape))
                    {
                        close = true;
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let ready =
                            !s.task.trim().is_empty() && s.root.is_some() && unavailable.is_none();
                        ui.add_enabled_ui(ready, |ui| {
                            start |= kit::primary_button(
                                ui,
                                Some(Icon::Fork),
                                "Start flow",
                                None,
                                false,
                            )
                            .clicked();
                        });
                    });
                });
            });
        if repo_changed {
            s.error = None;
            self.check_sheet_repo(&mut s);
        }
        if start && let Some(root) = s.root.clone() {
            match self.start_flow(&s.task, &root, s.opts.clone()) {
                Ok(id) => {
                    self.show_flow(&id);
                    return;
                }
                Err(e) => s.error = Some(e),
            }
        }
        if !close && !modal.should_close() {
            self.flows.sheet = Some(s);
        }
    }

    /// Sidebar rows for these flows; returns the one clicked.
    pub(super) fn flow_rows<'a>(
        &self,
        ui: &mut egui::Ui,
        flows: impl Iterator<Item = &'a Flow>,
        accent: bool,
    ) -> Option<String> {
        let mut clicked = None;
        for f in flows {
            let c = color(f);
            let cost = f.cost();
            let r = kit::row(
                ui,
                kit::RowSpec {
                    title: &f.title(),
                    subtitle: &f.status(),
                    dot: c,
                    icon: (!accent).then_some(Icon::Fork),
                    trailing: (cost > 0.0).then(|| format!("${cost:.2}")).as_deref(),
                    active: !accent
                        && !self.grid_mode
                        && !self.usage_mode
                        && self.flows.open.as_deref() == Some(&f.id),
                    accent: accent.then_some(c),
                },
            );
            if r.clicked() {
                clicked = Some(f.id.clone());
            }
        }
        clicked
    }

    /// Unfinished flows, above the board's columns.
    pub(super) fn flow_cards(&mut self, ui: &mut egui::Ui) {
        let mut open = None;
        let flows: Vec<&Flow> = self
            .flows
            .store
            .flows
            .iter()
            .filter(|f| !f.stage.is_final())
            .collect();
        if flows.is_empty() {
            return;
        }
        egui::ScrollArea::horizontal()
            .id_salt("flow-cards")
            .auto_shrink([false, true])
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.add_space(20.0);
                    for f in flows {
                        let r = ui.scope_builder(
                            egui::UiBuilder::new()
                                .id_salt(("flow-card", &f.id))
                                .sense(egui::Sense::click()),
                            |ui| {
                                egui::Frame::new()
                                    .fill(t::BG_SIDEBAR())
                                    .stroke(egui::Stroke::new(
                                        1.0,
                                        if f.needs_you() {
                                            theme::AMBER()
                                        } else {
                                            t::BORDER()
                                        },
                                    ))
                                    .corner_radius(egui::CornerRadius::same(10))
                                    .inner_margin(egui::Margin::same(12))
                                    .show(ui, |ui| {
                                        ui.vertical(|ui| {
                                            ui.set_width(340.0);
                                            for (text, size, col) in [
                                                (f.title(), 13.0, t::TEXT()),
                                                (f.status(), 11.5, t::TEXT_2()),
                                            ] {
                                                let g = kit::elide(
                                                    ui,
                                                    &text,
                                                    FontId::proportional(size),
                                                    col,
                                                    336.0,
                                                );
                                                ui.label(g);
                                            }
                                            ui.add_space(2.0);
                                            strip_ui(ui, f, 11.0);
                                        });
                                    });
                            },
                        );
                        if r.response.clicked() {
                            open = Some(f.id.clone());
                        }
                        ui.add_space(4.0);
                    }
                });
            });
        ui.add_space(12.0);
        if let Some(id) = open {
            self.show_flow(&id);
        }
    }

    pub(super) fn flow_page(&mut self, ui: &mut egui::Ui) {
        let Some(f) = self
            .flows
            .open
            .as_deref()
            .and_then(|id| self.flows.store.get(id))
            .cloned()
        else {
            self.flows.open = None;
            return;
        };
        let rect = ui.available_rect_before_wrap();
        window_drag_zone(
            ui,
            egui::Rect::from_min_size(rect.min, egui::vec2(rect.width(), 40.0)),
            "flow-drag",
        );
        let mut act = None;
        egui::ScrollArea::vertical()
            .id_salt(("flow-page", &f.id))
            .auto_shrink([false, false])
            .show(ui, |ui| {
                let w = (ui.available_width() - 48.0).min(860.0);
                ui.add_space(16.0);
                ui.horizontal(|ui| {
                    ui.add_space(24.0);
                    ui.vertical(|ui| {
                        ui.set_width(w);
                        self.flow_page_body(ui, &f, &mut act);
                        ui.add_space(24.0);
                    });
                });
            });
        let id = f.id.as_str();
        match act {
            None => {}
            Some(Do::ApprovePlan) => {
                self.flows.comment.clear();
                self.step_flow(id, Flow::approve_plan);
            }
            Some(Do::Approve) => {
                self.flows.comment.clear();
                self.step_flow(id, Flow::approve);
            }
            Some(Do::SendBack) => {
                let c = std::mem::take(&mut self.flows.comment);
                self.step_flow(id, |f| f.send_back(&c));
            }
            Some(Do::Resume) => self.resume_flow(id),
            Some(Do::AsIs) => self.step_flow(id, |f| {
                f.accept_as_is();
                None
            }),
            Some(Do::Cancel) => self.cancel_flow(id),
            Some(Do::Remove) => {
                self.flows.store.flows.retain(|x| x.id != f.id);
                self.flows.open = None;
                if let Err(e) = self.flows.store.save() {
                    self.toast(format!("Couldn't save flows: {e}"));
                }
            }
            Some(Do::Open(role)) => {
                self.open_flow_session(id, role);
            }
            Some(Do::Changes) => {
                if self.open_flow_session(id, Role::Build) {
                    self.review_open = true;
                    self.review_full = true;
                }
            }
            Some(Do::Url(u)) => open_external(&u),
        }
    }

    fn flow_page_body(&mut self, ui: &mut egui::Ui, f: &Flow, act: &mut Option<Do>) {
        ui.horizontal(|ui| {
            let g = kit::elide(
                ui,
                &f.title(),
                FontId::proportional(17.0),
                t::TEXT(),
                ui.available_width() - 140.0,
            );
            ui.label(g);
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if f.stage.is_final() {
                    if kit::secondary_button(ui, None, "Remove")
                        .on_hover_text("Take it off the list. The branch and worktree stay.")
                        .clicked()
                    {
                        *act = Some(Do::Remove);
                    }
                } else if kit::secondary_button(ui, Some(Icon::Close), "Stop flow")
                    .on_hover_text("The sessions, the branch and the worktree stay.")
                    .clicked()
                {
                    *act = Some(Do::Cancel);
                }
            });
        });
        let mut facts = vec![short_path(&f.repo.to_string_lossy()), f.branch.clone()];
        if f.cost() > 0.0 {
            facts.push(format!("${:.2}", f.cost()));
        }
        small(ui, facts.join("  ·  "));
        ui.add_space(12.0);
        strip_ui(ui, f, 13.0);
        ui.add_space(14.0);

        let edge = if f.needs_you() {
            theme::AMBER()
        } else {
            t::BORDER()
        };
        card(ui, edge, |ui| {
            kit::dot_label(ui, &f.status(), color(f), t::TEXT());
            ui.add_space(8.0);
            match (&f.pause, f.stage) {
                (Some(p), stage) => {
                    ui.horizontal(|ui| {
                        let label = match p.kind {
                            PauseKind::Limit => "Try again",
                            _ => "Continue",
                        };
                        if kit::primary_button(ui, None, label, None, false).clicked() {
                            *act = Some(Do::Resume);
                        }
                        if f.can_accept_as_is()
                            && kit::secondary_button(ui, None, "Take it to approval as it is")
                                .clicked()
                        {
                            *act = Some(Do::AsIs);
                        }
                        if let Some(r) = stage.role().filter(|r| f.sessions.contains_key(r))
                            && kit::secondary_button(
                                ui,
                                Some(Icon::Terminal),
                                &format!("Open {}", r.label()),
                            )
                            .clicked()
                        {
                            *act = Some(Do::Open(r));
                        }
                    });
                }
                (None, Stage::PlanCheck) => {
                    text_block(ui, "plan", f.plan.as_deref().unwrap_or(""), false, 420.0);
                    self.gate_ui(ui, "Approve plan", Do::ApprovePlan, act);
                }
                (None, Stage::Approve) => {
                    self.evidence(ui, f, act);
                    let label = if git_has_origin(ui, f) {
                        "Approve and open pull request"
                    } else {
                        "Approve"
                    };
                    self.gate_ui(ui, label, Do::Approve, act);
                }
                (None, Stage::Done) => {
                    if let Some(u) = &f.pr_url
                        && kit::primary_button(
                            ui,
                            Some(Icon::PullRequest),
                            "Open pull request page",
                            None,
                            false,
                        )
                        .clicked()
                    {
                        *act = Some(Do::Url(u.clone()));
                    }
                }
                (None, stage) => {
                    if let Some(r) = stage.role()
                        && kit::secondary_button(
                            ui,
                            Some(Icon::Terminal),
                            &format!("Open {}", r.label()),
                        )
                        .on_hover_text("Watch it work. If you type there, the flow waits for you.")
                        .clicked()
                    {
                        *act = Some(Do::Open(r));
                    }
                }
            }
        });
        ui.add_space(14.0);

        ui.label(RichText::new("Task").size(12.0).color(t::TEXT_3()));
        ui.add(
            egui::Label::new(RichText::new(&f.task).size(13.0).color(t::TEXT_1()))
                .wrap()
                .selectable(true),
        );
        ui.add_space(12.0);
        if !f.sessions.is_empty() {
            ui.label(RichText::new("Sessions").size(12.0).color(t::TEXT_3()));
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                for (r, s) in &f.sessions {
                    let label = if s.cost > 0.0 {
                        format!("{} · ${:.2}", r.label(), s.cost)
                    } else {
                        r.label().to_string()
                    };
                    if kit::secondary_button(ui, Some(Icon::Terminal), &label).clicked() {
                        *act = Some(Do::Open(*r));
                    }
                }
            });
            ui.add_space(12.0);
        }
        // At a gate these are already in the card.
        if f.stage != Stage::PlanCheck
            && let Some(p) = &f.plan
        {
            section(ui, "Plan", |ui| text_block(ui, "plan-2", p, false, 320.0));
        }
        if f.stage != Stage::Approve || f.pause.is_some() {
            if let Some(r) = &f.test {
                section(ui, "Test output", |ui| {
                    text_block(ui, "test-2", &r.output, true, 320.0)
                });
            }
            if let Some(r) = f.review.as_deref().filter(|r| !r.is_empty()) {
                section(ui, "Review", |ui| {
                    text_block(ui, "review-2", r, false, 320.0)
                });
            }
        }
    }

    /// What the approval rests on.
    fn evidence(&self, ui: &mut egui::Ui, f: &Flow, act: &mut Option<Do>) {
        let (tests, c) = match &f.test {
            None => ("Tests: not run".into(), theme::AMBER()),
            Some(r) if r.code == Some(0) => {
                (format!("Tests passed: {}", f.opts.test), theme::GREEN())
            }
            Some(_) => (format!("Tests failed: {}", f.opts.test), theme::RED()),
        };
        kit::dot_label(ui, &tests, c, t::TEXT_1());
        let (review, c) = match (&f.review, f.approved_by_review) {
            (_, true) => ("The reviewer approved", theme::GREEN()),
            (Some(_), false) => ("The reviewer asked for changes", theme::RED()),
            (None, false) => ("Review: not run", theme::AMBER()),
        };
        kit::dot_label(ui, review, c, t::TEXT_1());
        ui.add_space(6.0);
        if let Some(c) = &f.commit {
            let files = if c.files == 1 { "file" } else { "files" };
            if kit::secondary_button(
                ui,
                Some(Icon::Eye),
                &format!(
                    "Review changes · {} {files}  +{} −{}",
                    c.files, c.added, c.removed
                ),
            )
            .clicked()
            {
                *act = Some(Do::Changes);
            }
        }
        ui.add_space(4.0);
        if let Some(r) = f.review.as_deref().filter(|r| !r.is_empty()) {
            section(ui, "Reviewer's notes", |ui| {
                text_block(ui, "review", r, false, 260.0)
            });
        }
        if let Some(r) = &f.test {
            section(ui, "Test output", |ui| {
                text_block(ui, "test", &r.output, true, 260.0)
            });
        }
    }

    fn gate_ui(&mut self, ui: &mut egui::Ui, approve: &str, yes: Do, act: &mut Option<Do>) {
        ui.add_space(10.0);
        ui.add(
            egui::TextEdit::multiline(&mut self.flows.comment)
                .desired_rows(2)
                .desired_width(f32::INFINITY)
                .margin(egui::Margin::same(10))
                .hint_text("What should change?"),
        );
        ui.add_space(8.0);
        let commented = !self.flows.comment.trim().is_empty();
        ui.horizontal(|ui| {
            // A written comment would be lost by approving.
            ui.add_enabled_ui(!commented, |ui| {
                if kit::primary_button(ui, Some(Icon::Check), approve, None, false)
                    .on_disabled_hover_text("Send your comment back, or clear it, first")
                    .clicked()
                {
                    *act = Some(yes);
                }
            });
            ui.add_enabled_ui(commented, |ui| {
                if kit::secondary_button(ui, Some(Icon::Undo), "Send back").clicked() {
                    *act = Some(Do::SendBack);
                }
            });
        });
    }
}

/// Whether approving will push, asked once per flow rather than each frame.
fn git_has_origin(ui: &egui::Ui, f: &Flow) -> bool {
    let id = egui::Id::new(("flow-origin", &f.id, f.epoch));
    if let Some(v) = ui.data(|d| d.get_temp(id)) {
        return v;
    }
    let v = git::has_origin(&f.worktree);
    ui.data_mut(|d| d.insert_temp(id, v));
    v
}

fn section(ui: &mut egui::Ui, title: &str, add: impl FnOnce(&mut egui::Ui)) {
    egui::CollapsingHeader::new(RichText::new(title).size(12.5).color(t::TEXT_2()))
        .id_salt(title)
        .show(ui, add);
}
