//! Flows: one task taken from plan to pull request by several Claude
//! sessions sharing a worktree, with a person approving what ships.
//!
//! [`Flow`] is a state machine without I/O. The app tells it what happened
//! (a turn ended, tests finished, a button was clicked) and does what the
//! returned [`Cmd`] says. Anything unclear pauses the flow; nothing here
//! guesses that a step went well.

use crate::sanitize;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// How often failed tests, or a reviewer's requests, go back to Build before
/// a person decides.
pub const MAX_LOOPS: u32 = 2;
/// Longest a setup or test command may run.
pub const COMMAND_TIMEOUT: Duration = Duration::from_secs(30 * 60);
/// In every prompt a flow sends, to tell them from ones a person types.
const TAG: &str = "[Promptly flow";
/// How much command output is kept, and sent to Claude.
const OUTPUT_TAIL: usize = 6000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Role {
    Plan,
    Build,
    Review,
}

impl Role {
    pub const ALL: [Role; 3] = [Role::Plan, Role::Build, Role::Review];

    pub fn label(self) -> &'static str {
        match self {
            Role::Plan => "Plan",
            Role::Build => "Build",
            Role::Review => "Review",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Stage {
    Plan,
    /// Waiting for a person to agree the plan.
    PlanCheck,
    Setup,
    Build,
    Commit,
    Test,
    Review,
    /// Waiting for a person to approve the result.
    Approve,
    Ship,
    Done,
    Cancelled,
}

impl Stage {
    /// The session working in this stage.
    pub fn role(self) -> Option<Role> {
        match self {
            Stage::Plan => Some(Role::Plan),
            Stage::Build => Some(Role::Build),
            Stage::Review => Some(Role::Review),
            _ => None,
        }
    }

    pub fn is_gate(self) -> bool {
        matches!(self, Stage::PlanCheck | Stage::Approve)
    }

    pub fn is_final(self) -> bool {
        matches!(self, Stage::Done | Stage::Cancelled)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PauseKind {
    /// The turn ended without a result line, or Claude said it is blocked.
    /// Continues by itself once a later turn has a result.
    NoResult,
    /// A person typed into the step's session.
    SteppedIn,
    /// The session hasn't taken the prompt. Continues once it does.
    Stalled,
    /// The session was closed, or can't take a prompt now.
    Session,
    /// Out of automatic attempts.
    Limit,
    /// A command, commit or push failed.
    Failed,
    /// The branch isn't what was reviewed.
    Changed,
    /// Promptly was closed while the flow ran.
    Restarted,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pause {
    pub kind: PauseKind,
    pub note: String,
}

/// What the user picks when starting a flow; remembered per repository.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Options {
    /// Empty: no test step.
    pub test: String,
    /// Run once in the new worktree, before Build. Empty: nothing to set up.
    pub setup: String,
    pub check_plan: bool,
    /// Build may edit files without asking (Claude Code's acceptEdits).
    pub accept_edits: bool,
    /// Model per role; a missing role uses the session default.
    pub models: BTreeMap<Role, String>,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            test: String::new(),
            setup: String::new(),
            check_plan: true,
            accept_edits: false,
            models: BTreeMap::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionRef {
    /// Claude session id: outlives the pane it runs in.
    pub id: String,
    pub cost: f64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandResult {
    /// `None` when it was stopped (time limit, or a signal).
    pub code: Option<i32>,
    /// The end of stdout and stderr.
    pub output: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Committed {
    pub head: String,
    pub files: u32,
    pub added: u32,
    pub removed: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShipError {
    /// The branch or its files changed since the result was reviewed.
    Changed,
    Failed(String),
}

/// How a background job ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JobResult {
    Setup(Result<CommandResult, String>),
    Commit(Result<Committed, String>),
    Test(Result<CommandResult, String>),
    /// The page that opens the pull request; `None` when `origin` is missing
    /// (nothing is pushed) or isn't on a web host.
    Ship(Result<Option<String>, ShipError>),
}

/// What the app has to do next.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Cmd {
    Ask(Ask),
    Setup,
    Commit,
    Test,
    Ship,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ask {
    pub role: Role,
    /// Everything a new session needs.
    pub full: String,
    /// Shorter text for a session that already has the context.
    pub followup: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Flow {
    pub id: String,
    pub task: String,
    pub repo: PathBuf,
    pub worktree: PathBuf,
    pub branch: String,
    /// The commit the branch started from.
    pub base: String,
    pub account: String,
    pub opts: Options,
    pub stage: Stage,
    pub pause: Option<Pause>,
    pub sessions: BTreeMap<Role, SessionRef>,
    pub plan: Option<String>,
    pub commit: Option<Committed>,
    /// Results for the current commit; `None` = not run.
    pub test: Option<CommandResult>,
    pub review: Option<String>,
    pub approved_by_review: bool,
    /// Grows with every stage change, so a late job result is ignored.
    pub epoch: u64,
    pub pr_url: Option<String>,
    setup_done: bool,
    test_loops: u32,
    review_loops: u32,
    /// What Build has to fix.
    feedback: Option<String>,
    /// A prompt no session has taken yet.
    undelivered: Option<Ask>,
    /// The step's last reply while paused.
    reply: Option<String>,
}

impl Flow {
    pub fn new(
        task: &str,
        wt: &crate::git::Worktree,
        base: String,
        account: String,
        opts: Options,
    ) -> Self {
        Self {
            id: crate::util::new_uuid(),
            task: task.trim().to_string(),
            repo: wt.repo.clone(),
            worktree: wt.path.clone(),
            branch: wt.branch.clone(),
            base,
            account,
            opts,
            stage: Stage::Plan,
            pause: None,
            sessions: BTreeMap::new(),
            plan: None,
            commit: None,
            test: None,
            review: None,
            approved_by_review: false,
            epoch: 0,
            pr_url: None,
            setup_done: false,
            test_loops: 0,
            review_loops: 0,
            feedback: None,
            undelivered: None,
            reply: None,
        }
    }

    pub fn title(&self) -> String {
        sanitize::one_line(self.task.lines().next().unwrap_or(""), 72)
    }

    pub fn cost(&self) -> f64 {
        self.sessions.values().map(|s| s.cost).sum()
    }

    /// Blocked on a person.
    pub fn needs_you(&self) -> bool {
        !self.stage.is_final() && (self.pause.is_some() || self.stage.is_gate())
    }

    pub fn running(&self) -> bool {
        !self.stage.is_final() && !self.needs_you()
    }

    /// One line on where the flow is.
    pub fn status(&self) -> String {
        if let Some(p) = &self.pause {
            return p.note.clone();
        }
        match self.stage {
            Stage::Plan => "Writing the plan".into(),
            Stage::PlanCheck => "The plan is ready for you".into(),
            Stage::Setup => "Setting up the worktree".into(),
            Stage::Build => "Building".into(),
            Stage::Commit => "Committing the changes".into(),
            Stage::Test => "Running the tests".into(),
            Stage::Review => "Reviewing the changes".into(),
            Stage::Approve => "Ready for your approval".into(),
            Stage::Ship => "Pushing the branch".into(),
            Stage::Done if self.pr_url.is_some() => "Pushed".into(),
            Stage::Done => "Finished. This repository has no pull request page.".into(),
            Stage::Cancelled => "Stopped".into(),
        }
    }

    // ------------------------------------------------------------ moves

    fn enter(&mut self, stage: Stage) {
        self.stage = stage;
        self.epoch += 1;
        self.pause = None;
        self.reply = None;
        self.undelivered = None;
    }

    pub fn pause(&mut self, kind: PauseKind, note: impl Into<String>) {
        if !self.stage.is_final() {
            self.pause = Some(Pause {
                kind,
                note: note.into(),
            });
        }
    }

    fn ask(&mut self, role: Role, full: String, followup: Option<String>) -> Option<Cmd> {
        self.reply = None;
        let tag = format!("\n\n{TAG}: {}]", role.label().to_lowercase());
        let ask = Ask {
            role,
            full: full + &tag,
            followup: followup.map(|f| f + &tag),
        };
        self.undelivered = Some(ask.clone());
        Some(Cmd::Ask(ask))
    }

    pub fn start(&mut self) -> Option<Cmd> {
        self.enter(Stage::Plan);
        let p = self.plan_prompt(None);
        self.ask(Role::Plan, p, None)
    }

    fn after_plan(&mut self) -> Option<Cmd> {
        if !self.setup_done && !self.opts.setup.trim().is_empty() {
            self.enter(Stage::Setup);
            return Some(Cmd::Setup);
        }
        self.build()
    }

    fn build(&mut self) -> Option<Cmd> {
        self.enter(Stage::Build);
        // Evidence about the previous commit says nothing about the next.
        self.test = None;
        self.review = None;
        self.approved_by_review = false;
        let full = self.build_prompt();
        let followup = self
            .feedback
            .as_ref()
            .map(|f| format!("{f}\n\n{BUILD_RULES}"));
        self.ask(Role::Build, full, followup)
    }

    fn start_commit(&mut self) -> Option<Cmd> {
        self.enter(Stage::Commit);
        Some(Cmd::Commit)
    }

    fn start_review(&mut self) -> Option<Cmd> {
        self.enter(Stage::Review);
        let full = self.review_prompt();
        let followup = format!(
            "The branch was updated. Review all of it again with `git diff {}..HEAD`, and check \
             that your earlier requests were addressed.\n\n{REVIEW_RULES}",
            self.base
        );
        self.ask(Role::Review, full, Some(followup))
    }

    /// A fresh allowance of automatic attempts, granted by a person.
    fn reset_loops(&mut self) {
        self.test_loops = 0;
        self.review_loops = 0;
    }

    // ------------------------------------------------------------ sessions

    /// A session took a prompt. `ours`: the flow sent it.
    pub fn prompt_started(&mut self, role: Role, ours: bool) {
        if self.stage.role() != Some(role) {
            return;
        }
        let kind = self.pause.as_ref().map(|p| p.kind);
        if ours {
            self.undelivered = None;
            if kind == Some(PauseKind::Stalled) {
                self.pause = None;
            }
        } else if kind.is_none() {
            self.pause(
                PauseKind::SteppedIn,
                format!(
                    "You stepped in to {}. Continue when you're done.",
                    role.label()
                ),
            );
        }
    }

    /// Claude finished a turn in the step's session.
    pub fn turn_ended(&mut self, role: Role, reply: &str) -> Option<Cmd> {
        if self.stage.role() != Some(role) {
            return None;
        }
        match self.pause.as_ref().map(|p| p.kind) {
            None => self.judge(role, reply),
            Some(PauseKind::NoResult) if Outcome::of(role, reply).is_some() => {
                self.pause = None;
                self.judge(role, reply)
            }
            Some(_) => {
                self.reply = Some(reply.to_string());
                None
            }
        }
    }

    fn judge(&mut self, role: Role, reply: &str) -> Option<Cmd> {
        match (role, Outcome::of(role, reply)) {
            (_, None) => {
                self.pause(
                    PauseKind::NoResult,
                    format!(
                        "{} stopped without a result. It may have a question.",
                        role.label()
                    ),
                );
                None
            }
            (_, Some(Outcome::Blocked)) => {
                self.pause(
                    PauseKind::NoResult,
                    format!("{} is blocked and needs your help", role.label()),
                );
                None
            }
            (Role::Plan, Some(Outcome::Done(plan))) => {
                self.plan = Some(plan);
                if self.opts.check_plan {
                    self.enter(Stage::PlanCheck);
                    None
                } else {
                    self.after_plan()
                }
            }
            (Role::Review, Some(Outcome::Done(text))) => {
                self.review = Some(text);
                self.approved_by_review = true;
                self.enter(Stage::Approve);
                None
            }
            (Role::Review, Some(Outcome::Changes(text))) => {
                self.feedback = Some(format!(
                    "A reviewer looked at the branch and asked for changes. Address every \
                     point; if one is wrong, say why.\n\n{text}"
                ));
                self.review = Some(text);
                self.review_loops += 1;
                self.loop_back(
                    self.review_loops,
                    "The reviewer still asks for changes after",
                )
            }
            (Role::Build, Some(_)) => self.start_commit(),
            (Role::Plan, Some(Outcome::Changes(_))) => None, // not a plan outcome
        }
    }

    fn loop_back(&mut self, loops: u32, what: &str) -> Option<Cmd> {
        if loops > MAX_LOOPS {
            self.pause(PauseKind::Limit, format!("{what} {MAX_LOOPS} fixes"));
            return None;
        }
        self.build()
    }

    // ------------------------------------------------------------ jobs

    /// A job finished. `epoch` is the flow's when the job started.
    pub fn job_done(&mut self, epoch: u64, result: JobResult) -> Option<Cmd> {
        if epoch != self.epoch || self.pause.is_some() {
            return None;
        }
        match (self.stage, result) {
            (Stage::Setup, JobResult::Setup(r)) => match r {
                Ok(CommandResult { code: Some(0), .. }) => {
                    self.setup_done = true;
                    self.build()
                }
                Ok(r) => self.fail(format!(
                    "Setup failed: {}",
                    last_words(&r.output).unwrap_or_else(|| exit_text(r.code))
                )),
                Err(e) => self.fail(format!("Setup couldn't run: {e}")),
            },
            (Stage::Commit, JobResult::Commit(r)) => match r {
                Ok(c) if c.head == self.base || c.files == 0 => {
                    self.fail("Build finished, but nothing changed on the branch")
                }
                Ok(c) => {
                    self.commit = Some(c);
                    if self.opts.test.trim().is_empty() {
                        return self.start_review();
                    }
                    self.enter(Stage::Test);
                    Some(Cmd::Test)
                }
                Err(e) => self.fail(format!("Commit failed: {e}")),
            },
            (Stage::Test, JobResult::Test(r)) => match r {
                Ok(r) => {
                    self.test = Some(r.clone());
                    match r.code {
                        Some(0) => self.start_review(),
                        // The shell's "not runnable" and "not found": Claude
                        // can't fix the command you typed.
                        Some(126 | 127) => self.fail(format!(
                            "The test command couldn't run: {}",
                            last_words(&r.output).unwrap_or_else(|| exit_text(r.code))
                        )),
                        None => self.fail("The tests were stopped before they finished"),
                        Some(_) => {
                            self.feedback = Some(format!(
                                "The tests failed. Fix the cause; don't weaken or skip \
                                 tests to make them pass.\n\nCommand: {}\nEnd of its output:\n\
                                 ~~~~\n{}\n~~~~",
                                self.opts.test, r.output
                            ));
                            self.test_loops += 1;
                            self.loop_back(self.test_loops, "The tests still fail after")
                        }
                    }
                }
                Err(e) => self.fail(format!("The test command couldn't run: {e}")),
            },
            (Stage::Ship, JobResult::Ship(r)) => match r {
                Ok(url) => {
                    self.enter(Stage::Done);
                    self.pr_url = url;
                    None
                }
                Err(ShipError::Changed) => {
                    self.pause(
                        PauseKind::Changed,
                        "The branch changed since it was reviewed. Continue to test and \
                         review it again.",
                    );
                    None
                }
                Err(ShipError::Failed(e)) => self.fail(format!("Push failed: {e}")),
            },
            _ => None,
        }
    }

    fn fail(&mut self, note: impl Into<String>) -> Option<Cmd> {
        self.pause(PauseKind::Failed, note);
        None
    }

    // ------------------------------------------------------------ people

    pub fn approve_plan(&mut self) -> Option<Cmd> {
        if self.stage != Stage::PlanCheck {
            return None;
        }
        self.after_plan()
    }

    /// Approve the result: the only way to [`Cmd::Ship`].
    pub fn approve(&mut self) -> Option<Cmd> {
        if self.stage != Stage::Approve {
            return None;
        }
        self.enter(Stage::Ship);
        Some(Cmd::Ship)
    }

    /// Send the plan, or the result, back with a comment.
    pub fn send_back(&mut self, comment: &str) -> Option<Cmd> {
        let comment = comment.trim();
        if comment.is_empty() {
            return None;
        }
        match self.stage {
            Stage::PlanCheck => {
                let full = self.plan_prompt(Some(comment));
                self.enter(Stage::Plan);
                self.ask(
                    Role::Plan,
                    full,
                    Some(format!("Change the plan:\n\n{comment}\n\n{PLAN_RULES}")),
                )
            }
            Stage::Approve => {
                self.reset_loops();
                self.feedback = Some(format!(
                    "The person who approves this work asked for changes:\n\n{comment}"
                ));
                self.build()
            }
            _ => None,
        }
    }

    /// Continue a paused flow. `busy`: the step's session is mid-turn.
    pub fn resume(&mut self, busy: bool) -> Option<Cmd> {
        let kind = self.pause.take()?.kind;
        match (kind, self.stage) {
            (PauseKind::Limit, _) => {
                self.reset_loops();
                self.build()
            }
            (PauseKind::Changed, _) => {
                self.reset_loops();
                self.start_commit()
            }
            (_, Stage::Setup) => {
                self.enter(Stage::Setup);
                Some(Cmd::Setup)
            }
            (_, Stage::Commit) => self.start_commit(),
            (_, Stage::Test) => {
                self.enter(Stage::Test);
                Some(Cmd::Test)
            }
            (_, Stage::Ship) => {
                self.enter(Stage::Ship);
                Some(Cmd::Ship)
            }
            (_, stage) => {
                let role = stage.role()?;
                if busy {
                    return None;
                }
                if let Some(ask) = self.undelivered.clone() {
                    return Some(Cmd::Ask(ask));
                }
                if let Some(r) = self.reply.take()
                    && Outcome::of(role, &r).is_some()
                {
                    return self.judge(role, &r);
                }
                let (full, rules) = match role {
                    Role::Plan => (self.plan_prompt(None), PLAN_RULES),
                    Role::Build => (self.build_prompt(), BUILD_RULES),
                    Role::Review => (self.review_prompt(), REVIEW_RULES),
                };
                self.ask(
                    role,
                    full,
                    Some(format!("Carry on with this step.\n\n{rules}")),
                )
            }
        }
    }

    /// Out of attempts: take the result to approval as it is.
    pub fn accept_as_is(&mut self) {
        if self.can_accept_as_is() {
            self.enter(Stage::Approve);
        }
    }

    pub fn can_accept_as_is(&self) -> bool {
        self.pause
            .as_ref()
            .is_some_and(|p| p.kind == PauseKind::Limit)
    }

    pub fn cancel(&mut self) {
        if !self.stage.is_final() {
            self.enter(Stage::Cancelled);
        }
    }

    /// After a restart, wait for a person before running anything.
    pub fn restored(&mut self) {
        if self.running() {
            self.pause(
                PauseKind::Restarted,
                "Promptly was closed while this ran. Continue to pick it up.",
            );
        }
    }

    // ------------------------------------------------------------ prompts

    fn plan_prompt(&self, comment: Option<&str>) -> String {
        let mut s = format!(
            "Plan this task. Someone else will build it from your plan alone, in this \
             repository.\n\nTask:\n{}\n",
            self.task
        );
        if let (Some(c), Some(p)) = (comment, &self.plan) {
            s.push_str(&format!(
                "\nAn earlier plan:\n{p}\n\nChange it as asked:\n{c}\n"
            ));
        }
        s.push_str(&format!(
            "\nRead the code first. Cover the files to change, edge cases, risks, and how to \
             verify the result.\n\n{PLAN_RULES}"
        ));
        s
    }

    fn build_prompt(&self) -> String {
        let mut s = format!("Build this task.\n\nTask:\n{}\n", self.task);
        if let Some(p) = &self.plan {
            s.push_str(&format!("\nThe agreed plan:\n{p}\n"));
        }
        if let Some(f) = &self.feedback {
            s.push_str(&format!(
                "\nThe branch already has earlier work on this.\n{f}\n"
            ));
        }
        s.push_str(&format!("\n{BUILD_RULES}"));
        s
    }

    fn review_prompt(&self) -> String {
        let mut s = format!(
            "Review a colleague's branch before it ships.\n\nTask they were given:\n{}\n",
            self.task
        );
        if let Some(p) = &self.plan {
            s.push_str(&format!("\nThe agreed plan:\n{p}\n"));
        }
        s.push_str(&format!(
            "\nThe changes: `git diff {}..HEAD`. Read the code around them too. Look for bugs, \
             missed parts of the task, missing tests and security problems. Ask only for \
             changes that matter, and give the file and line for each.\n\n{REVIEW_RULES}",
            self.base
        ));
        s
    }
}

const PLAN_RULES: &str = "Don't change any files. If you need a decision from me, ask. \
When the plan is ready, put all of it in your last message and end that message with this \
line by itself:\nRESULT: DONE";

const BUILD_RULES: &str = "Stay on this branch and in this folder. Don't commit or push: \
Promptly commits when you finish. When the work is complete, end your last message with this \
line by itself:\nRESULT: DONE\nIf you can't go on without me, say what you need and end with \
this line instead:\nRESULT: BLOCKED";

const REVIEW_RULES: &str = "Don't change any files. Put your whole review in your last \
message and end it with one of these lines by itself:\nVERDICT: APPROVE\nVERDICT: \
CHANGES_REQUESTED";

/// Whether a prompt was written by a flow.
pub fn is_flow_prompt(prompt: &str) -> bool {
    prompt.contains(TAG)
}

/// What a step's last message says about how it went.
#[derive(Debug, PartialEq, Eq)]
enum Outcome {
    /// Finished, or approved; with the message above the result line.
    Done(String),
    Changes(String),
    Blocked,
}

impl Outcome {
    /// Only the last line counts, and only as an exact match, so a result
    /// line quoted from a diff or a question can't move the flow.
    fn of(role: Role, reply: &str) -> Option<Self> {
        let reply = reply.trim_end();
        let (body, last) = reply.rsplit_once('\n').unwrap_or(("", reply));
        let last = last.trim_matches(|c: char| c.is_whitespace() || "*`_".contains(c));
        let body = body.trim().to_string();
        match (role, last) {
            // A plan has to be in the message: Build gets nothing else.
            (Role::Plan, "RESULT: DONE") => (!body.is_empty()).then_some(Self::Done(body)),
            (Role::Build, "RESULT: DONE") => Some(Self::Done(body)),
            (Role::Plan | Role::Build, "RESULT: BLOCKED") => Some(Self::Blocked),
            (Role::Review, "VERDICT: APPROVE") => Some(Self::Done(body)),
            (Role::Review, "VERDICT: CHANGES_REQUESTED") => {
                (!body.is_empty()).then_some(Self::Changes(body))
            }
            _ => None,
        }
    }
}

fn last_words(output: &str) -> Option<String> {
    output
        .lines()
        .rev()
        .find(|l| !l.trim().is_empty())
        .map(|l| sanitize::one_line(l, 160))
}

fn exit_text(code: Option<i32>) -> String {
    match code {
        Some(c) => format!("exit code {c}"),
        None => "it was stopped".into(),
    }
}

// ---------------------------------------------------------------- jobs

/// Commit whatever Build left, and describe the branch.
pub fn commit(flow: &Flow) -> Result<Committed, String> {
    use crate::git;
    let dir = &flow.worktree;
    on_branch(flow)?;
    if git::is_dirty(dir) == Some(true) {
        git::commit_all(dir, &flow.title())?;
    }
    let head = git::head(dir).ok_or("couldn't read the branch")?;
    let (files, added, removed) = git::shortstat(dir, &flow.base, &head).unwrap_or_default();
    Ok(Committed {
        head,
        files,
        added,
        removed,
    })
}

/// Push the approved commit, if the branch is still exactly that.
pub fn ship(flow: &Flow) -> Result<Option<String>, ShipError> {
    use crate::git;
    let dir = &flow.worktree;
    on_branch(flow).map_err(ShipError::Failed)?;
    let approved = flow.commit.as_ref().map(|c| c.head.as_str());
    if approved.is_none()
        || git::head(dir).as_deref() != approved
        || git::tracked_changes(dir) != Some(false)
    {
        return Err(ShipError::Changed);
    }
    if !git::has_origin(dir) {
        return Ok(None);
    }
    git::push(dir).map_err(ShipError::Failed)?;
    Ok(git::pull_request_url(dir))
}

fn on_branch(flow: &Flow) -> Result<(), String> {
    match crate::git::current_branch(&flow.worktree) {
        Some(b) if b == flow.branch => Ok(()),
        Some(b) => Err(format!("the worktree is on {b}, not {}", flow.branch)),
        None => Err("the worktree is missing".into()),
    }
}

/// Run a command to its end in its own process group, without a terminal.
/// Setting `cancel` stops it and everything it started.
pub fn run_command(
    mut cmd: Command,
    timeout: Duration,
    cancel: &AtomicBool,
) -> Result<CommandResult, String> {
    use std::io::{Read, Seek, SeekFrom};
    use std::os::unix::fs::OpenOptionsExt;
    use std::os::unix::process::CommandExt;
    // A file, not a pipe: something left running in the background can't
    // keep this waiting for the end of the output.
    let path = std::env::temp_dir().join(format!("promptly-{}.log", crate::util::new_uuid()));
    let io = |e: std::io::Error| e.to_string();
    let mut log = std::fs::OpenOptions::new()
        .read(true)
        .append(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)
        .map_err(io)?;
    // Only the open handles are needed from here on.
    let _ = std::fs::remove_file(&path);
    cmd.stdin(Stdio::null())
        .stdout(log.try_clone().map_err(io)?)
        .stderr(log.try_clone().map_err(io)?);
    // SAFETY: setsid is async-signal-safe.
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = cmd.spawn().map_err(io)?;
    let started = Instant::now();
    let code = loop {
        if let Some(s) = child.try_wait().map_err(io)? {
            break s.code();
        }
        if cancel.load(Ordering::Relaxed) || started.elapsed() > timeout {
            // SAFETY: the child is not reaped yet, so its group id is its own.
            unsafe { libc::killpg(child.id() as i32, libc::SIGKILL) };
            let _ = child.wait();
            break None;
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    let len = log.seek(SeekFrom::End(0)).map_err(io)?;
    // Extra room for escape codes, which are dropped below.
    log.seek(SeekFrom::Start(len.saturating_sub(4 * OUTPUT_TAIL as u64)))
        .map_err(io)?;
    let mut bytes = vec![];
    log.take(4 * OUTPUT_TAIL as u64)
        .read_to_end(&mut bytes)
        .map_err(io)?;
    let text = plain_text(&String::from_utf8_lossy(&bytes));
    let skip = text.chars().count().saturating_sub(OUTPUT_TAIL);
    Ok(CommandResult {
        code,
        output: text.chars().skip(skip).collect::<String>().trim().into(),
    })
}

/// Terminal output without escape codes and other control characters.
fn plain_text(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut it = s.chars().peekable();
    while let Some(c) = it.next() {
        match c {
            '\x1b' => match it.next() {
                Some('[') => while it.next().is_some_and(|c| !('@'..='~').contains(&c)) {},
                Some(']') => {
                    while let Some(c) = it.next() {
                        if c == '\x07' || (c == '\x1b' && it.next_if_eq(&'\\').is_some()) {
                            break;
                        }
                    }
                }
                _ => {}
            },
            '\n' | '\t' => out.push(c),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

/// Likely setup and test commands for a repository: `(setup, test)`.
pub fn detect_commands(repo: &Path) -> (String, String) {
    let has = |f: &str| repo.join(f).exists();
    let own = |a: &str, b: &str| (a.to_string(), b.to_string());
    if has("Cargo.toml") {
        return own("", "cargo test");
    }
    if let Ok(s) = std::fs::read_to_string(repo.join("package.json")) {
        let (setup, test) = if has("pnpm-lock.yaml") {
            ("pnpm install --frozen-lockfile", "pnpm test")
        } else if has("yarn.lock") {
            ("yarn install", "yarn test")
        } else if has("bun.lock") || has("bun.lockb") {
            ("bun install", "bun run test")
        } else if has("package-lock.json") {
            ("npm ci", "npm test")
        } else {
            ("npm install", "npm test")
        };
        let tests = serde_json::from_str::<serde_json::Value>(&s)
            .ok()
            .and_then(|v| v["scripts"]["test"].as_str().map(str::to_owned))
            // What `npm init` writes; it always fails.
            .is_some_and(|t| !t.contains("no test specified"));
        return own(setup, if tests { test } else { "" });
    }
    if has("go.mod") {
        return own("", "go test ./...");
    }
    if has("pytest.ini") || has("pyproject.toml") {
        return own("", "pytest");
    }
    own("", "")
}

// ---------------------------------------------------------------- storage

/// Flows and the last options used in each repository.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Store {
    pub flows: Vec<Flow>,
    pub projects: BTreeMap<PathBuf, Options>,
}

impl Store {
    fn path() -> PathBuf {
        crate::paths::data_dir().join("flows.json")
    }

    /// Flows that were running come back paused.
    pub fn load() -> Self {
        Self::load_from(&Self::path())
    }

    fn load_from(p: &Path) -> Self {
        let Ok(bytes) = std::fs::read(p) else {
            return Self::default();
        };
        let mut s: Self = match serde_json::from_slice(&bytes) {
            Ok(s) => s,
            Err(_) => {
                // Keep what we can't read; the next save would replace it.
                let _ = std::fs::rename(p, p.with_extension("json.bad"));
                return Self::default();
            }
        };
        for f in &mut s.flows {
            f.restored();
        }
        s
    }

    pub fn save(&self) -> std::io::Result<()> {
        self.save_to(&Self::path())
    }

    fn save_to(&self, p: &Path) -> std::io::Result<()> {
        if let Some(d) = p.parent() {
            std::fs::create_dir_all(d)?;
        }
        crate::util::write_private(p, &serde_json::to_vec_pretty(self)?)
    }

    pub fn get(&self, id: &str) -> Option<&Flow> {
        self.flows.iter().find(|f| f.id == id)
    }

    pub fn get_mut(&mut self, id: &str) -> Option<&mut Flow> {
        self.flows.iter_mut().find(|f| f.id == id)
    }

    /// The unfinished flow working in this folder.
    pub fn using(&self, worktree: &Path) -> Option<&Flow> {
        self.flows
            .iter()
            .find(|f| !f.stage.is_final() && f.worktree == worktree)
    }

    pub fn options_for(&self, repo: &Path) -> Options {
        self.projects.get(repo).cloned().unwrap_or_else(|| {
            let (setup, test) = detect_commands(repo);
            Options {
                setup,
                test,
                ..Default::default()
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn flow(opts: Options) -> Flow {
        let wt = crate::git::Worktree {
            path: "/wt".into(),
            branch: "promptly/x".into(),
            repo: "/repo".into(),
        };
        Flow::new("Add a thing", &wt, "base".into(), "a".into(), opts)
    }

    fn opts() -> Options {
        Options {
            test: "make test".into(),
            ..Default::default()
        }
    }

    fn ran(code: i32) -> JobResult {
        JobResult::Test(Ok(CommandResult {
            code: Some(code),
            output: "boom at line 3".into(),
        }))
    }

    fn committed(head: &str) -> JobResult {
        JobResult::Commit(Ok(Committed {
            head: head.into(),
            files: 1,
            added: 2,
            removed: 0,
        }))
    }

    fn job(f: &mut Flow, r: JobResult) -> Option<Cmd> {
        f.job_done(f.epoch, r)
    }

    fn asked(c: Option<Cmd>) -> Ask {
        match c {
            Some(Cmd::Ask(a)) => a,
            c => panic!("expected a prompt, got {c:?}"),
        }
    }

    /// Up to Build having been asked.
    fn to_build(o: Options) -> Flow {
        let mut f = flow(o);
        assert_eq!(asked(f.start()).role, Role::Plan);
        f.prompt_started(Role::Plan, true);
        assert_eq!(f.turn_ended(Role::Plan, "1. do it\n\nRESULT: DONE"), None);
        assert_eq!(f.stage, Stage::PlanCheck);
        let a = asked(f.approve_plan());
        assert_eq!(a.role, Role::Build);
        assert!(a.full.contains("1. do it"));
        f.prompt_started(Role::Build, true);
        f
    }

    fn built_and_tested(f: &mut Flow, code: i32) -> Option<Cmd> {
        assert_eq!(
            f.turn_ended(Role::Build, "ok\nRESULT: DONE"),
            Some(Cmd::Commit)
        );
        assert_eq!(job(f, committed("h1")), Some(Cmd::Test));
        job(f, ran(code))
    }

    #[test]
    fn happy_path_ships_only_after_approval() {
        let mut f = to_build(opts());
        assert_eq!(f.approve(), None, "nothing to approve yet");
        assert_eq!(asked(built_and_tested(&mut f, 0)).role, Role::Review);
        assert_eq!(f.turn_ended(Role::Review, "Fine.\nVERDICT: APPROVE"), None);
        assert_eq!(f.stage, Stage::Approve);
        assert!(f.needs_you() && f.approved_by_review);
        assert_eq!(f.approve(), Some(Cmd::Ship));
        assert_eq!(f.approve(), None, "only once");
        job(&mut f, JobResult::Ship(Ok(Some("https://pr".into()))));
        assert_eq!(f.stage, Stage::Done);
        assert_eq!(f.pr_url.as_deref(), Some("https://pr"));
    }

    #[test]
    fn failed_tests_go_back_to_build_then_to_a_person() {
        let mut f = to_build(opts());
        for _ in 0..MAX_LOOPS {
            let a = asked(built_and_tested(&mut f, 1));
            assert_eq!(a.role, Role::Build);
            assert!(a.followup.unwrap().contains("boom at line 3"));
        }
        assert_eq!(built_and_tested(&mut f, 1), None);
        assert!(f.can_accept_as_is());
        let mut as_is = f.clone();
        as_is.accept_as_is();
        assert_eq!(as_is.stage, Stage::Approve);
        assert_eq!(
            as_is.test.as_ref().unwrap().code,
            Some(1),
            "shown as failed"
        );
        assert!(!as_is.approved_by_review);
        // Continuing grants new attempts, and still carries the failure.
        assert!(asked(f.resume(false)).followup.unwrap().contains("boom"));
        assert_eq!(asked(built_and_tested(&mut f, 1)).role, Role::Build);
    }

    #[test]
    fn review_requests_loop_and_old_evidence_is_dropped() {
        let mut f = to_build(opts());
        built_and_tested(&mut f, 0);
        let a = asked(f.turn_ended(Role::Review, "a.rs:1 bug\n**VERDICT: CHANGES_REQUESTED**"));
        assert!(a.followup.unwrap().contains("a.rs:1 bug"));
        assert_eq!((f.stage, &f.test, &f.review), (Stage::Build, &None, &None));
    }

    #[test]
    fn unclear_endings_pause() {
        for reply in [
            "Which database should I use?",
            "I will end with\nRESULT: DONE\nwhen finished",
            "RESULT: DONE?",
            "",
            "VERDICT: APPROVE",
        ] {
            let mut f = to_build(opts());
            assert_eq!(f.turn_ended(Role::Build, reply), None, "{reply}");
            assert_eq!(f.pause.as_ref().unwrap().kind, PauseKind::NoResult);
            // Answering the question lets it go on by itself.
            f.prompt_started(Role::Build, false);
            assert_eq!(f.turn_ended(Role::Build, "RESULT: DONE"), Some(Cmd::Commit));
        }
        // A plan that isn't in the message, a request without a reason.
        assert_eq!(Outcome::of(Role::Plan, "RESULT: DONE"), None);
        assert_eq!(
            Outcome::of(Role::Review, "VERDICT: CHANGES_REQUESTED"),
            None
        );
    }

    #[test]
    fn stepping_in_holds_the_flow_until_resumed() {
        let mut f = to_build(opts());
        f.prompt_started(Role::Build, false);
        assert_eq!(f.pause.as_ref().unwrap().kind, PauseKind::SteppedIn);
        assert_eq!(f.turn_ended(Role::Build, "did it\nRESULT: DONE"), None);
        assert_eq!(f.resume(false), Some(Cmd::Commit), "uses that reply");

        let mut f = to_build(opts());
        f.prompt_started(Role::Build, false);
        assert_eq!(f.resume(true), None, "still working: just wait");
        assert!(f.running());
    }

    #[test]
    fn undelivered_prompts_are_sent_again() {
        let mut f = to_build(opts());
        let fix = asked(built_and_tested(&mut f, 1));
        f.pause(PauseKind::Session, "busy");
        assert_eq!(asked(f.resume(false)), fix);
        f.pause(PauseKind::Stalled, "not started");
        f.prompt_started(Role::Build, true);
        assert!(f.running(), "starting late clears the pause");
        f.pause(PauseKind::Session, "closed");
        assert!(
            asked(f.resume(false))
                .followup
                .unwrap()
                .starts_with("Carry on")
        );
    }

    #[test]
    fn late_and_foreign_events_are_ignored() {
        let mut f = to_build(opts());
        assert_eq!(f.turn_ended(Role::Plan, "x\nRESULT: DONE"), None);
        f.turn_ended(Role::Build, "RESULT: DONE");
        let old = f.epoch;
        job(&mut f, committed("h1"));
        assert_eq!(f.job_done(old, committed("h2")), None);
        assert_eq!(f.commit.as_ref().unwrap().head, "h1");
        f.cancel();
        assert_eq!(f.job_done(f.epoch, ran(0)), None);
        assert_eq!(f.stage, Stage::Cancelled);
    }

    #[test]
    fn a_changed_branch_is_tested_and_reviewed_again() {
        let mut f = to_build(opts());
        built_and_tested(&mut f, 0);
        f.turn_ended(Role::Review, "VERDICT: APPROVE");
        f.approve();
        assert_eq!(job(&mut f, JobResult::Ship(Err(ShipError::Changed))), None);
        assert_eq!(f.resume(false), Some(Cmd::Commit));
        assert_eq!(job(&mut f, committed("h2")), Some(Cmd::Test));
        assert_eq!(asked(job(&mut f, ran(0))).role, Role::Review);
    }

    #[test]
    fn commands_that_cannot_run_and_empty_builds_do_not_loop() {
        let mut f = to_build(opts());
        assert_eq!(built_and_tested(&mut f, 127), None);
        assert_eq!(f.pause.as_ref().unwrap().kind, PauseKind::Failed);
        assert_eq!(f.resume(false), Some(Cmd::Test));

        let mut f = to_build(opts());
        f.turn_ended(Role::Build, "RESULT: DONE");
        assert_eq!(job(&mut f, committed("base")), None);
        assert!(f.needs_you());
    }

    #[test]
    fn optional_steps() {
        let mut f = flow(Options {
            setup: "npm ci".into(),
            check_plan: false,
            ..Default::default()
        });
        f.start();
        assert_eq!(
            f.turn_ended(Role::Plan, "p\nRESULT: DONE"),
            Some(Cmd::Setup)
        );
        let ok = CommandResult {
            code: Some(0),
            output: String::new(),
        };
        assert_eq!(
            asked(job(&mut f, JobResult::Setup(Ok(ok)))).role,
            Role::Build
        );
        f.turn_ended(Role::Build, "RESULT: DONE");
        assert_eq!(asked(job(&mut f, committed("h"))).role, Role::Review);
    }

    #[test]
    fn comments_send_work_back() {
        let mut f = flow(opts());
        f.start();
        f.turn_ended(Role::Plan, "old plan\nRESULT: DONE");
        assert_eq!(f.send_back("  "), None);
        let a = asked(f.send_back("use sqlite"));
        assert!(a.full.contains("old plan") && a.full.contains("use sqlite"));
        assert!(is_flow_prompt(&a.full) && is_flow_prompt(&a.followup.unwrap()));

        let mut f = to_build(opts());
        built_and_tested(&mut f, 0);
        f.turn_ended(Role::Review, "VERDICT: APPROVE");
        let a = asked(f.send_back("rename it"));
        assert_eq!(a.role, Role::Build);
        assert!(a.followup.unwrap().contains("rename it"));
    }

    #[test]
    fn store_round_trips_and_pauses_what_was_running() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("flows.json");
        let mut gate = flow(opts());
        gate.start();
        gate.turn_ended(Role::Plan, "p\nRESULT: DONE");
        let s = Store {
            flows: vec![to_build(opts()), gate.clone()],
            projects: [("/repo".into(), opts())].into(),
        };
        s.save_to(&p).unwrap();
        let s = Store::load_from(&p);
        assert_eq!(
            s.flows[0].pause.as_ref().unwrap().kind,
            PauseKind::Restarted
        );
        assert_eq!(s.flows[1], gate, "a gate just keeps waiting");
        assert_eq!(s.options_for(Path::new("/repo")), opts());
        std::fs::write(&p, "{oops").unwrap();
        assert!(Store::load_from(&p).flows.is_empty());
        assert!(d.path().join("flows.json.bad").exists());
    }

    fn sh(s: &str) -> Command {
        let mut c = Command::new("/bin/sh");
        c.args(["-c", s]);
        c
    }

    #[test]
    fn commands_report_output_and_can_be_stopped() {
        let no = AtomicBool::new(false);
        let long = Duration::from_secs(20);
        let r = run_command(
            sh("printf '\\033[31mred\\033[0m\\n'; echo err >&2; exit 3"),
            long,
            &no,
        )
        .unwrap();
        assert_eq!((r.code, r.output.as_str()), (Some(3), "red\nerr"));
        // Children go too, and a background one doesn't hold it up.
        let t = Instant::now();
        let r = run_command(sh("sleep 30 & sleep 30"), Duration::from_millis(200), &no).unwrap();
        assert_eq!(r.code, None);
        assert_eq!(
            run_command(sh("sleep 5 & exit 0"), long, &no).unwrap().code,
            Some(0)
        );
        let yes = AtomicBool::new(true);
        assert_eq!(run_command(sh("sleep 30"), long, &yes).unwrap().code, None);
        assert!(t.elapsed() < Duration::from_secs(4));
    }

    #[test]
    fn commit_and_ship_in_a_real_repository() {
        let d = tempfile::tempdir().unwrap();
        let git = |dir: &Path, args: &[&str]| {
            let ok = Command::new("git")
                .arg("-C")
                .arg(dir)
                .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
                .args(args)
                .output()
                .unwrap();
            assert!(ok.status.success(), "{args:?}: {ok:?}");
        };
        let (repo, origin) = (d.path().join("repo"), d.path().join("origin.git"));
        std::fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        git(&repo, &["config", "user.name", "t"]);
        git(&repo, &["config", "user.email", "t@example.com"]);
        std::fs::write(repo.join("a"), "1\n").unwrap();
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-qm", "init"]);
        let mut f = flow(opts());
        f.worktree = repo.clone();
        f.base = crate::git::head(&repo).unwrap();
        assert!(commit(&f).is_err(), "wrong branch");
        git(&repo, &["checkout", "-qb", "promptly/x"]);
        assert_eq!(commit(&f).unwrap().files, 0);
        std::fs::write(repo.join("a"), "1\n2\n").unwrap();
        let c = commit(&f).unwrap();
        assert_eq!((c.files, c.added, c.removed), (1, 1, 0));
        f.commit = Some(c);
        assert_eq!(ship(&f), Ok(None), "no remote");
        git(d.path(), &["init", "-q", "--bare", "origin.git"]);
        git(
            &repo,
            &["remote", "add", "origin", &origin.to_string_lossy()],
        );
        // Edited, or committed to, after the approval: not pushed.
        std::fs::write(repo.join("a"), "3\n").unwrap();
        assert_eq!(ship(&f), Err(ShipError::Changed));
        git(&repo, &["commit", "-qam", "sneaky"]);
        assert_eq!(ship(&f), Err(ShipError::Changed));
        assert!(
            crate::git::head(&origin).is_none(),
            "nothing reached the remote"
        );
        f.commit = Some(commit(&f).unwrap());
        assert!(ship(&f).is_ok());
        let pushed = Command::new("git")
            .arg("-C")
            .arg(&origin)
            .args(["rev-parse", "refs/heads/promptly/x"])
            .output()
            .unwrap();
        assert_eq!(
            String::from_utf8_lossy(&pushed.stdout).trim(),
            f.commit.unwrap().head
        );
    }

    #[test]
    fn detects_commands() {
        let d = tempfile::tempdir().unwrap();
        let own = |a: &str, b: &str| (a.to_string(), b.to_string());
        assert_eq!(detect_commands(d.path()), own("", ""));
        std::fs::write(
            d.path().join("package.json"),
            r#"{"scripts":{"test":"vitest"}}"#,
        )
        .unwrap();
        std::fs::write(d.path().join("pnpm-lock.yaml"), "").unwrap();
        assert_eq!(
            detect_commands(d.path()),
            own("pnpm install --frozen-lockfile", "pnpm test")
        );
        std::fs::write(d.path().join("Cargo.toml"), "").unwrap();
        assert_eq!(detect_commands(d.path()), own("", "cargo test"));
    }
}
