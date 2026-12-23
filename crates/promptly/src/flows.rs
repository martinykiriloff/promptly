//! Drives flows (`promptly_core::flow`): starts their sessions, feeds them
//! what those sessions do, and runs their commands in the background.

use super::*;
use crate::session::FlowEvent;
use promptly_core::flow::{
    self, Ask, Cmd, Flow, JobResult, Options, PauseKind, Role, Stage, Store,
};
use std::sync::atomic::{AtomicBool, Ordering};

/// A session that hasn't taken its prompt after this long is waiting for
/// something, usually for the user to trust the folder.
const STALL: Duration = Duration::from_secs(30);
/// How long the transcript may trail a finished turn.
const TRANSCRIPT_LAG: Duration = Duration::from_millis(1500);
/// Sessions that only read: planning mode would end in its own approval.
const READ_ONLY: &str = "Edit,Write,NotebookEdit,EnterPlanMode,ExitPlanMode";

#[derive(Default)]
pub(super) struct Flows {
    pub store: Store,
    /// The flow on screen.
    pub open: Option<String>,
    pub sheet: Option<super::flow_view::Sheet>,
    /// The comment being written on the open flow.
    pub comment: String,
    /// Prompts sent and not taken yet.
    sent: HashMap<PaneId, Instant>,
    /// Turns whose last message has to come from the transcript.
    ended: Vec<(PaneId, Instant)>,
    /// Stops a flow's running command.
    stop: HashMap<String, Arc<AtomicBool>>,
}

impl Flows {
    pub fn load() -> Self {
        let mut f = Self::default();
        f.store = Store::load();
        f
    }

    pub fn waiting(&self) -> impl Iterator<Item = &Flow> {
        self.store.flows.iter().filter(|f| f.needs_you())
    }
}

impl Drop for Flows {
    fn drop(&mut self) {
        for s in self.stop.values() {
            s.store(true, Ordering::Relaxed);
        }
        let commands = |f: &Flow| matches!(f.stage, Stage::Setup | Stage::Test);
        if self.store.flows.iter().any(|f| f.running() && commands(f)) {
            // Let the threads stop their commands before the app is gone.
            std::thread::sleep(Duration::from_millis(200));
        }
    }
}

impl App {
    /// Why flows can't run here, if they can't.
    pub(super) fn flows_unavailable(&self) -> Option<&'static str> {
        (self.ctl_path.is_none() || self.hooks_locked || !self.cfg.claude.inject_hooks).then_some(
            "Flows follow Claude through hooks, and hooks are turned off or unavailable here.",
        )
    }

    /// Create the worktree and start planning. Never falls back to the
    /// user's own checkout.
    pub(super) fn start_flow(
        &mut self,
        task: &str,
        repo: &Path,
        opts: Options,
    ) -> Result<String, String> {
        if let Some(why) = self.flows_unavailable() {
            return Err(why.into());
        }
        let name = sanitize::one_line(task.trim().lines().next().unwrap_or(""), 40);
        let wt = git::create_worktree(repo, &name)?;
        let base = git::head(&wt.path).ok_or("The repository has no commits yet")?;
        let account = self.core.lock().active().id.clone();
        self.flows
            .store
            .projects
            .insert(wt.repo.clone(), opts.clone());
        let mut f = Flow::new(task, &wt, base, account, opts);
        let id = f.id.clone();
        let cmd = f.start();
        self.flows.store.flows.push(f);
        self.after_flow_step(&id, cmd, false);
        Ok(id)
    }

    /// Change a flow, then do what it asks for, save, and tell the user if it
    /// now needs them.
    pub(super) fn step_flow(&mut self, id: &str, f: impl FnOnce(&mut Flow) -> Option<Cmd>) {
        let Some(flow) = self.flows.store.get_mut(id) else {
            return;
        };
        let (before, needed) = (flow.clone(), flow.needs_you());
        let cmd = f(flow);
        if cmd.is_some() || *flow != before {
            self.after_flow_step(id, cmd, needed);
        }
    }

    fn after_flow_step(&mut self, id: &str, cmd: Option<Cmd>, needed: bool) {
        match cmd {
            Some(Cmd::Ask(ask)) => {
                if let Err((kind, note)) = self.ask_session(id, ask)
                    && let Some(f) = self.flows.store.get_mut(id)
                {
                    f.pause(kind, note);
                }
            }
            Some(job) => self.run_flow_job(id, job),
            None => {}
        }
        if let Err(e) = self.flows.store.save() {
            self.toast(format!("Couldn't save flows: {e}"));
        }
        let Some(f) = self.flows.store.get(id) else {
            return;
        };
        let watching = self.flows.open.as_deref() == Some(id)
            && self.ctx.input(|i| i.viewport().focused.unwrap_or(true));
        let done = f.stage == Stage::Done;
        if ((f.needs_you() && !needed) || done)
            && !watching
            && self.core.lock().notifications_enabled
        {
            crate::notify::send(
                f.title(),
                f.status(),
                None,
                self.tx.clone(),
                self.ctx.clone(),
            );
        }
        self.ctx.request_repaint();
    }

    /// The pane a flow's session runs in, if its process is alive.
    pub(super) fn flow_pane(&self, f: &Flow, role: Role) -> Option<PaneId> {
        let sid = &f.sessions.get(&role)?.id;
        self.core.lock().sessions.iter().find_map(|(id, m)| {
            let live = !matches!(m.state(), SessionState::Exited | SessionState::Error);
            matches!(&m.kind, PaneKind::Claude { session_id } if session_id == sid && live)
                .then_some(*id)
        })
    }

    fn pane_busy(&self, id: PaneId) -> bool {
        self.core.lock().sessions.get(&id).is_some_and(|m| {
            matches!(
                m.state(),
                SessionState::Starting | SessionState::Working | SessionState::WaitingPermission
            )
        })
    }

    fn ask_session(&mut self, id: &str, ask: Ask) -> Result<(), (PauseKind, String)> {
        let f = self
            .flows
            .store
            .get(id)
            .cloned()
            .ok_or((PauseKind::Session, "The flow is gone".to_string()))?;
        let role = ask.role;
        if let Some(pane) = self.flow_pane(&f, role) {
            // Enter in a session showing a permission prompt would answer it.
            if self.pane_busy(pane) {
                return Err((
                    PauseKind::Session,
                    format!(
                        "The {} session is busy. Continue when it's ready.",
                        role.label()
                    ),
                ));
            }
            self.send_prompt(pane, ask.followup.as_deref().unwrap_or(&ask.full));
            self.flows.sent.insert(pane, Instant::now());
            return Ok(());
        }
        let resume = f.sessions.get(&role).map(|s| s.id.clone()).filter(|sid| {
            let c = self.core.lock();
            c.account(&f.account)
                .is_some_and(|a| a.transcript_path_for(&f.worktree, sid).exists())
        });
        let text = match (&resume, ask.followup) {
            (Some(_), Some(t)) => t,
            _ => ask.full,
        };
        let pane = self
            .spawn_flow_session(&f, role, resume, Some(text))
            .map_err(|e| (PauseKind::Session, e))?;
        self.flows.sent.insert(pane, Instant::now());
        Ok(())
    }

    /// `claude` arguments that hold a session to its role.
    fn flow_session_args(&self, f: &Flow, role: Role, local: bool) -> Vec<String> {
        let planning = self
            .cfg
            .profile_for(&f.repo)
            .is_some_and(|p| p.permission_mode.as_deref() == Some("plan"));
        let mode = match role {
            Role::Build if f.opts.accept_edits => Some("acceptEdits"),
            _ if planning => Some("default"),
            _ => None,
        };
        let tools = match role {
            Role::Build => "EnterPlanMode",
            _ => READ_ONLY,
        };
        let mut args = vec![format!("--disallowedTools={tools}")];
        if let Some(m) = mode {
            args.extend(["--permission-mode".into(), m.into()]);
        }
        if let Some(m) = f.opts.models.get(&role).filter(|_| !local) {
            args.extend(["--model".into(), m.clone()]);
        }
        args
    }

    /// The same for a session being reopened, if it belongs to a flow.
    pub(super) fn args_for_session(&self, session_id: &str) -> Vec<String> {
        let found = self.flows.store.flows.iter().find_map(|f| {
            let (role, _) = f.sessions.iter().find(|(_, s)| s.id == session_id)?;
            (!f.stage.is_final()).then_some((f, *role))
        });
        let Some((f, role)) = found else {
            return vec![];
        };
        let local = {
            let c = self.core.lock();
            c.account(&f.account).is_some_and(|a| a.is_local())
        };
        self.flow_session_args(f, role, local)
    }

    /// Open a session in the flow's worktree, behind what's on screen.
    fn spawn_flow_session(
        &mut self,
        f: &Flow,
        role: Role,
        resume: Option<String>,
        prompt: Option<String>,
    ) -> Result<PaneId, String> {
        if !f.worktree.is_dir() {
            return Err(format!("{} no longer exists", f.worktree.display()));
        }
        let local = {
            let c = self.core.lock();
            // Another account would mean another login and other history.
            c.account(&f.account)
                .ok_or("The Claude account this flow started with is gone")?
                .is_local()
        };
        let args = self.flow_session_args(f, role, local);
        let before = self.toast_seq;
        let pane = self
            .spawn(NewSession {
                cwd: Some(f.repo.clone()),
                claude: true,
                resume,
                prompt,
                account: Some(f.account.clone()),
                in_worktree: Some(git::Worktree {
                    path: f.worktree.clone(),
                    branch: f.branch.clone(),
                    repo: f.repo.clone(),
                }),
                args,
                flow: Some(role.label()),
                ..Default::default()
            })
            .ok_or_else(|| {
                (self.toast_seq > before)
                    .then(|| self.last_toast())
                    .flatten()
                    .unwrap_or_else(|| "The session couldn't start".into())
            })?;
        let sid = {
            let c = self.core.lock();
            let m = c.sessions.get(&pane).ok_or("The session closed")?;
            match &m.kind {
                PaneKind::Claude { session_id } => session_id.clone(),
                PaneKind::Shell => return Err("The session isn't a Claude session".into()),
            }
        };
        if let Some(f) = self.flows.store.get_mut(&f.id) {
            let cost = f.sessions.get(&role).map_or(0.0, |s| s.cost);
            f.sessions.insert(role, flow::SessionRef { id: sid, cost });
        }
        Ok(pane)
    }

    /// Show a step's session, reopening it if it was closed.
    pub(super) fn open_flow_session(&mut self, id: &str, role: Role) -> bool {
        let Some(f) = self.flows.store.get(id).cloned() else {
            return false;
        };
        let pane = match (self.flow_pane(&f, role), f.sessions.get(&role)) {
            (Some(p), _) => Ok(p),
            (None, Some(s)) => self.spawn_flow_session(&f, role, Some(s.id.clone()), None),
            (None, None) => Err(format!("{} hasn't started yet", role.label())),
        };
        match pane {
            Ok(p) => {
                self.open_session(p);
                true
            }
            Err(e) => {
                self.toast(e);
                false
            }
        }
    }

    fn run_flow_job(&mut self, id: &str, job: Cmd) {
        let Some(f) = self.flows.store.get(id).cloned() else {
            return;
        };
        let stop = Arc::new(AtomicBool::new(false));
        self.flows.stop.insert(f.id.clone(), stop.clone());
        let shell = shell_integration::user_shell(self.cfg.shell.as_deref());
        let env = self
            .cfg
            .profile_for(&f.repo)
            .map(|p| p.env.clone())
            .unwrap_or_default();
        let (tx, ctx) = (self.tx.clone(), self.ctx.clone());
        std::thread::spawn(move || {
            let run = |cmd: &str| {
                // The login shell sets up PATH, then makes way for `sh`, so
                // stopping the group stops the command.
                let mut c = std::process::Command::new(&shell);
                c.args(login_shell_exec(
                    &shell,
                    "/bin/sh".into(),
                    vec!["-c".into(), cmd.into()],
                ))
                .current_dir(&f.worktree)
                .envs(&env)
                .env("CI", "1");
                flow::run_command(c, flow::COMMAND_TIMEOUT, &stop)
            };
            let result = match job {
                Cmd::Setup => JobResult::Setup(run(&f.opts.setup)),
                Cmd::Test => JobResult::Test(run(&f.opts.test)),
                Cmd::Commit => JobResult::Commit(flow::commit(&f)),
                Cmd::Ship => JobResult::Ship(flow::ship(&f)),
                Cmd::Ask(_) => return,
            };
            let _ = tx.send(AppEvent::FlowJob(f.id, f.epoch, result));
            ctx.request_repaint();
        });
    }

    pub(super) fn on_flow_job(&mut self, id: &str, epoch: u64, result: JobResult) {
        self.step_flow(id, |f| f.job_done(epoch, result));
        if let Some(f) = self.flows.store.get(id)
            && f.stage == Stage::Done
            && let Some(url) = &f.pr_url
        {
            open_external(url);
        }
    }

    pub(super) fn cancel_flow(&mut self, id: &str) {
        if let Some(s) = self.flows.stop.remove(id) {
            s.store(true, Ordering::Relaxed);
        }
        self.step_flow(id, |f| {
            f.cancel();
            None
        });
    }

    pub(super) fn resume_flow(&mut self, id: &str) {
        let Some(f) = self.flows.store.get(id) else {
            return;
        };
        let busy = f
            .stage
            .role()
            .and_then(|r| self.flow_pane(f, r))
            .is_some_and(|p| {
                // Give a slow start another while before saying so again.
                if let Some(t) = self.flows.sent.get_mut(&p) {
                    *t = Instant::now();
                }
                self.pane_busy(p)
            });
        self.step_flow(id, |f| f.resume(busy));
    }

    pub(super) fn show_flow(&mut self, id: &str) {
        if self.flows.open.as_deref() != Some(id) {
            self.flows.comment.clear();
        }
        self.flows.open = Some(id.to_string());
        self.grid_mode = false;
        self.usage_mode = false;
    }

    /// Claude Code's one-time question about a new folder is on screen.
    fn asks_for_trust(&self, id: PaneId) -> bool {
        let starting = self
            .core
            .lock()
            .sessions
            .get(&id)
            .is_some_and(|m| m.state() == SessionState::Starting);
        starting
            && self.panes.get(&id).is_some_and(|e| {
                term_view::screen_text(&e.pane, 80)
                    .iter()
                    .any(|l| l.contains("trust this folder"))
            })
    }

    /// Once per frame, also while the window is hidden.
    pub(super) fn tick_flows(&mut self, ctx: &egui::Context) {
        let events = std::mem::take(&mut self.core.lock().flow_events);
        if self.flows.store.flows.iter().all(|f| f.stage.is_final()) && events.is_empty() {
            return;
        }
        // Which flow and role each pane works for.
        let mut panes: HashMap<PaneId, (String, Role)> = HashMap::new();
        let mut closed = vec![];
        for f in &self.flows.store.flows {
            for role in Role::ALL {
                match self.flow_pane(f, role) {
                    Some(p) => {
                        panes.insert(p, (f.id.clone(), role));
                    }
                    None if f.pause.is_none() && f.stage.role() == Some(role) => {
                        closed.push((f.id.clone(), role));
                    }
                    None => {}
                }
            }
        }
        {
            let mut c = self.core.lock();
            for (p, (id, role)) in &panes {
                if let Some(m) = c.sessions.get_mut(p)
                    && let Some(f) = self.flows.store.get_mut(id)
                {
                    m.flow = (!f.stage.is_final()).then_some(role.label());
                    if let (Some(cost), Some(s)) = (m.status.cost_usd, f.sessions.get_mut(role)) {
                        s.cost = s.cost.max(cost);
                    }
                }
            }
        }
        let mut turns = vec![];
        for (p, e) in events {
            match e {
                FlowEvent::Prompt(text) => {
                    let ours = self.flows.sent.remove(&p).is_some() || flow::is_flow_prompt(&text);
                    // Claude Code also submits notes of its own (a background
                    // task finished); nobody typed those.
                    let typed = promptly_core::transcript::clean_prompt(&text).is_some();
                    if (ours || typed)
                        && let Some((id, role)) = panes.get(&p)
                    {
                        self.step_flow(id, |f| {
                            f.prompt_started(*role, ours);
                            None
                        });
                    }
                }
                FlowEvent::Turn(Some(reply)) => turns.push((p, reply)),
                FlowEvent::Turn(None) => self.flows.ended.push((p, Instant::now())),
            }
        }
        let (due, later) = std::mem::take(&mut self.flows.ended)
            .into_iter()
            .partition(|(_, t)| t.elapsed() > TRANSCRIPT_LAG);
        self.flows.ended = later;
        for (p, _) in due {
            let reply = self.core.lock().sessions.get(&p).and_then(|m| {
                m.steps
                    .iter()
                    .rev()
                    .take_while(|s| s.kind != StepKind::Prompt)
                    .find(|s| s.kind == StepKind::Reply)
                    .map(|s| s.text.clone())
            });
            turns.push((p, reply.unwrap_or_default()));
        }
        for (p, reply) in turns {
            if let Some((id, role)) = panes.get(&p) {
                self.step_flow(id, |f| f.turn_ended(*role, &reply));
            }
        }
        for (id, role) in closed {
            self.step_flow(&id, |f| {
                if f.stage.role() == Some(role) && f.pause.is_none() {
                    f.pause(
                        PauseKind::Session,
                        format!(
                            "The {} session closed. Continue to reopen it.",
                            role.label()
                        ),
                    );
                }
                None
            });
        }
        let stalled: Vec<PaneId> = self
            .flows
            .sent
            .iter()
            .filter(|(p, t)| t.elapsed() > STALL || self.asks_for_trust(**p))
            .map(|(p, _)| *p)
            .collect();
        for p in stalled {
            let Some((id, role)) = panes.get(&p) else {
                self.flows.sent.remove(&p);
                continue;
            };
            let note = if self.asks_for_trust(p) {
                "Claude asks whether you trust this folder. Open the session to answer.".into()
            } else {
                format!(
                    "{} hasn't started. Open its session to see why.",
                    role.label()
                )
            };
            self.step_flow(id, |f| {
                if f.stage.role() == Some(*role) && f.pause.is_none() {
                    f.pause(PauseKind::Stalled, note);
                }
                None
            });
        }
        if self.flows.store.flows.iter().any(Flow::running) {
            ctx.request_repaint_after(Duration::from_secs(1));
        }
    }
}
