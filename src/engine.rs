//! Agent run loop, control plane, and recovery.
//!
//! The engine keeps only a per-run model view in memory. Every fact that must
//! survive a crash is first appended to the TaskLine (and fsynced); raw tool
//! output is stored in the DetailBook and referenced from the journal.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use thiserror::Error;
use tokio::sync::mpsc;
use tokio::sync::mpsc::error::TryRecvError;
use uuid::Uuid;

use crate::event::{Decision, Event, EventEnvelope, RunStatus};
use crate::model::{ContentBlock, ImageSource, Message, ModelClient, ModelReply};
use crate::taskmemo::detailbook::{DetailBook, DetailError, DetailKind, DetailRef, FsDetailBook};
use crate::taskmemo::envelope::{export_taskmemo, load_taskmemo, Envelope, EnvelopeError};
use crate::taskmemo::taskline::{
    FsTaskLine, Journaled, TaskEvent, TaskLine, TaskLineError, TaskLineWarning, TaskView,
};
use crate::taskmemo::{ImageError, LoadError, TaskInput};
use crate::tools::{ToolConfig, ToolOutput, ToolRegistry, ToolSpec};

/// Maximum amount of a tool result placed in the model view. The full result
/// remains in the DetailBook (D3).
pub const MAX_INLINE_BYTES: usize = 256 * 1024;

/// Configuration for one engine/task directory.
#[derive(Debug, Clone)]
pub struct EngineConfig {
    pub taskdir: PathBuf,
    pub workspace_root: PathBuf,
    pub max_turns: u32,
    pub system_prompt: String,
    pub model_timeout: Duration,
    pub tool_timeout: Duration,
    pub max_output_bytes: usize,
    /// How long the engine waits for a host confirmation before marking the
    /// run `Interrupted`.
    pub decision_timeout: Duration,
}

impl EngineConfig {
    pub fn new(taskdir: impl Into<PathBuf>) -> Self {
        let taskdir = taskdir.into();
        Self {
            workspace_root: taskdir.join("workspace"),
            taskdir,
            max_turns: 20,
            system_prompt: "You are a helpful agent operating on a task workspace. Use tools when they are needed, and stop with a final answer when the task is complete.".into(),
            model_timeout: Duration::from_secs(120),
            tool_timeout: Duration::from_secs(30),
            max_output_bytes: 8 * 1024 * 1024,
            decision_timeout: Duration::from_secs(300),
        }
    }

    pub fn with_workspace_root(mut self, workspace_root: impl Into<PathBuf>) -> Self {
        self.workspace_root = workspace_root.into();
        self
    }

    pub fn tool_config(&self) -> ToolConfig {
        ToolConfig {
            workspace_root: self.workspace_root.clone(),
            timeout: self.tool_timeout,
            max_output_bytes: self.max_output_bytes,
        }
    }
}

#[derive(Debug, Error)]
pub enum EngineError {
    #[error("taskline error: {0}")]
    TaskLine(#[from] TaskLineError),

    #[error("detailbook error: {0}")]
    Detail(#[from] DetailError),

    #[error("envelope error: {0}")]
    Envelope(#[from] EnvelopeError),

    #[error("engine I/O error at {path:?}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("a run is already active: {0}")]
    RunAlreadyActive(String),

    #[error("task has an unfinished run {0}; call resume() instead")]
    UnfinishedRun(String),

    #[error("submit is only for the first run; use continue_task() for another goal")]
    TaskAlreadyStarted,

    #[error("task is not resumable in status {0:?}")]
    NotResumable(RunStatus),

    #[error("no run exists in the task journal")]
    NoRun,

    #[error("run control channel is closed")]
    RunClosed,

    #[error("goal must not be empty")]
    InvalidGoal,

    #[error("image error: {0}")]
    Image(#[from] ImageError),

    #[error("journal image error: {0}")]
    Load(#[from] LoadError),
}

/// Public engine handle. It is cheap to clone: all durable state is shared
/// through `EngineInner`.
#[derive(Clone)]
pub struct Engine {
    inner: Arc<EngineInner>,
}

struct EngineInner {
    config: EngineConfig,
    model: Arc<dyn ModelClient>,
    tools: ToolRegistry,
    taskline: Arc<Mutex<FsTaskLine>>,
    detailbook: Arc<Mutex<FsDetailBook>>,
    active_run: Mutex<Option<String>>,
}

/// Host-facing event stream.
pub struct EventStream {
    rx: mpsc::UnboundedReceiver<EventEnvelope>,
}

impl EventStream {
    pub async fn recv(&mut self) -> Option<EventEnvelope> {
        self.rx.recv().await
    }

    pub fn try_recv(&mut self) -> Result<EventEnvelope, mpsc::error::TryRecvError> {
        self.rx.try_recv()
    }

    pub fn close(&mut self) {
        self.rx.close();
    }
}

/// A control handle for one run.
#[derive(Clone)]
pub struct RunHandle {
    run_id: String,
    control: mpsc::UnboundedSender<ControlMessage>,
    status: Arc<Mutex<RunStatus>>,
    taskline: Arc<Mutex<FsTaskLine>>,
    detailbook: Arc<Mutex<FsDetailBook>>,
}

impl RunHandle {
    pub fn run_id(&self) -> &str {
        &self.run_id
    }

    pub async fn decide(&self, call_id: &str, decision: Decision) -> Result<(), EngineError> {
        self.control
            .send(ControlMessage::Decision {
                call_id: call_id.to_owned(),
                decision,
            })
            .map_err(|_| EngineError::RunClosed)
    }

    pub async fn cancel(&self) -> Result<(), EngineError> {
        self.control
            .send(ControlMessage::Cancel)
            .map_err(|_| EngineError::RunClosed)
    }

    pub fn status(&self) -> RunStatus {
        *lock(&self.status)
    }

    /// Export a stable snapshot. `upto_seq` is inclusive and refers to the
    /// journal sequence, not the host event sequence.
    pub async fn export(&self, upto_seq: Option<u64>) -> Result<Envelope, EngineError> {
        let taskline = lock(&self.taskline);
        let detailbook = lock(&self.detailbook);
        export_taskmemo(&taskline, &detailbook, upto_seq).map_err(EngineError::from)
    }
}

impl Engine {
    /// Create or open a task directory. Existing journals are replayed on
    /// first use; call [`Engine::resume`] to continue an unfinished run.
    pub fn new(
        config: EngineConfig,
        model: Arc<dyn ModelClient>,
        tools: ToolRegistry,
    ) -> Result<Self, EngineError> {
        prepare_workspace(&config.workspace_root)?;
        std::fs::create_dir_all(&config.taskdir).map_err(|source| EngineError::Io {
            path: config.taskdir.clone(),
            source,
        })?;
        let taskline = FsTaskLine::new(&config.taskdir)?;
        let detailbook = FsDetailBook::new(&config.taskdir)?;
        Ok(Self::from_parts(config, model, tools, taskline, detailbook))
    }

    /// Load a TaskMemo envelope into an empty task directory and construct an
    /// engine ready to continue it. The target directory must be empty (D6).
    pub fn load(
        config: EngineConfig,
        model: Arc<dyn ModelClient>,
        tools: ToolRegistry,
        envelope: &Envelope,
    ) -> Result<Self, EngineError> {
        let loaded = load_taskmemo(config.taskdir.clone(), envelope)?;
        // The default workspace lives under taskdir. Create it only after the
        // envelope has been loaded, otherwise the "empty target" check sees it.
        prepare_workspace(&config.workspace_root)?;
        Ok(Self::from_parts(
            config,
            model,
            tools,
            loaded.taskline,
            loaded.detailbook,
        ))
    }

    pub fn load_json(
        config: EngineConfig,
        model: Arc<dyn ModelClient>,
        tools: ToolRegistry,
        raw: &str,
    ) -> Result<Self, EngineError> {
        let envelope = Envelope::from_json(raw)?;
        Self::load(config, model, tools, &envelope)
    }

    fn from_parts(
        config: EngineConfig,
        model: Arc<dyn ModelClient>,
        tools: ToolRegistry,
        taskline: FsTaskLine,
        detailbook: FsDetailBook,
    ) -> Self {
        Self {
            inner: Arc::new(EngineInner {
                config,
                model,
                tools,
                taskline: Arc::new(Mutex::new(taskline)),
                detailbook: Arc::new(Mutex::new(detailbook)),
                active_run: Mutex::new(None),
            }),
        }
    }

    pub fn config(&self) -> &EngineConfig {
        &self.inner.config
    }

    pub fn taskdir(&self) -> &Path {
        &self.inner.config.taskdir
    }

    pub fn warnings(&self) -> Vec<TaskLineWarning> {
        lock(&self.inner.taskline).warnings().to_vec()
    }

    pub fn task_view(&self) -> Result<TaskView, EngineError> {
        let entries = lock(&self.inner.taskline).replay()?;
        Ok(TaskView::from_journal(&entries))
    }

    pub async fn export(&self, upto_seq: Option<u64>) -> Result<Envelope, EngineError> {
        let taskline = lock(&self.inner.taskline);
        let detailbook = lock(&self.inner.detailbook);
        export_taskmemo(&taskline, &detailbook, upto_seq).map_err(EngineError::from)
    }

    /// Start a new run. A task with an unfinished run must be resumed rather
    /// than submitted again, which keeps pending calls and turn budgets sane.
    pub async fn submit(&self, goal: String) -> Result<(RunHandle, EventStream), EngineError> {
        self.start_run(TaskInput::text(goal), StartMode::Submit)
            .await
    }

    /// Start a new run with text and optional images.
    ///
    /// Host images may be remote URLs or bare inline base64. Inline payloads
    /// are stored in the DetailBook and normalized to `Blob` references before
    /// the journal append, so base64 never reaches the TaskLine.
    pub async fn submit_input(
        &self,
        input: TaskInput,
    ) -> Result<(RunHandle, EventStream), EngineError> {
        self.start_run(input, StartMode::Submit).await
    }

    /// Append a new goal after the previous run has reached a terminal state.
    pub async fn continue_task(
        &self,
        goal: String,
    ) -> Result<(RunHandle, EventStream), EngineError> {
        self.start_run(TaskInput::text(goal), StartMode::Continue)
            .await
    }

    /// Continue with text and optional images, reusing the same TaskMemo.
    pub async fn continue_task_input(
        &self,
        input: TaskInput,
    ) -> Result<(RunHandle, EventStream), EngineError> {
        self.start_run(input, StartMode::Continue).await
    }

    async fn start_run(
        &self,
        input: TaskInput,
        mode: StartMode,
    ) -> Result<(RunHandle, EventStream), EngineError> {
        if input.goal.trim().is_empty() {
            return Err(EngineError::InvalidGoal);
        }

        let mut active = lock(&self.inner.active_run);
        if let Some(run_id) = active.as_ref() {
            return Err(EngineError::RunAlreadyActive(run_id.clone()));
        }

        let entries = lock(&self.inner.taskline).replay()?;
        let view = TaskView::from_journal(&entries);
        match mode {
            StartMode::Submit => {
                if view.status == RunStatus::Running {
                    let unfinished = latest_run_id(&entries).unwrap_or_default();
                    return Err(EngineError::UnfinishedRun(unfinished));
                }
                if !entries.is_empty() {
                    return Err(EngineError::TaskAlreadyStarted);
                }
            }
            StartMode::Continue => {
                if entries.is_empty() {
                    return Err(EngineError::NoRun);
                }
                if view.status == RunStatus::Running {
                    let unfinished = latest_run_id(&entries).unwrap_or_default();
                    return Err(EngineError::UnfinishedRun(unfinished));
                }
                if !view.status.is_terminal() {
                    return Err(EngineError::NoRun);
                }
                hydrate(&self.inner, &entries, &HashSet::new())?;
            }
        }

        let run_id = Uuid::new_v4().to_string();
        let run_number = entries
            .iter()
            .filter(|entry| matches!(&entry.event, TaskEvent::RunStarted { .. }))
            .count() as u32
            + 1;
        let images = self.inner.normalize_host_images(input.images)?;
        let mut taskline = lock(&self.inner.taskline);
        taskline.append(TaskEvent::RunStarted {
            run_id: run_id.clone(),
            goal: input.goal,
            images,
            run_number,
        })?;
        drop(taskline);
        *active = Some(run_id.clone());
        drop(active);

        Ok(spawn_run(self.inner.clone(), run_id, false))
    }

    /// Continue the unfinished run found in the task journal. Recovery is
    /// driven by the last journal event; see design §3.1.
    pub async fn resume(&self) -> Result<(RunHandle, EventStream), EngineError> {
        let mut active = lock(&self.inner.active_run);
        if let Some(run_id) = active.as_ref() {
            return Err(EngineError::RunAlreadyActive(run_id.clone()));
        }

        let entries = lock(&self.inner.taskline).replay()?;
        let view = TaskView::from_journal(&entries);
        if view.status != RunStatus::Running {
            return Err(EngineError::NotResumable(view.status));
        }
        let run_id = latest_run_id(&entries).ok_or(EngineError::NoRun)?;
        *active = Some(run_id.clone());
        drop(active);
        Ok(spawn_run(self.inner.clone(), run_id, true))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ControlMessage {
    Decision { call_id: String, decision: Decision },
    Cancel,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StartMode {
    Submit,
    Continue,
}

struct ControlInbox {
    rx: mpsc::UnboundedReceiver<ControlMessage>,
    decisions: HashMap<String, Decision>,
    cancelled: bool,
    rx_open: bool,
}

impl ControlInbox {
    fn new(rx: mpsc::UnboundedReceiver<ControlMessage>) -> Self {
        Self {
            rx,
            decisions: HashMap::new(),
            cancelled: false,
            rx_open: true,
        }
    }

    /// Consume all already-queued control messages. Returns true after the
    /// host requested cancellation.
    fn take_cancelled(&mut self) -> bool {
        while self.rx_open {
            match self.rx.try_recv() {
                Ok(ControlMessage::Cancel) => {
                    self.cancelled = true;
                    break;
                }
                Ok(ControlMessage::Decision { call_id, decision }) => {
                    self.decisions.insert(call_id, decision);
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    self.rx_open = false;
                    break;
                }
            }
        }
        self.cancelled
    }

    fn take_decision(&mut self, call_id: &str) -> Option<Decision> {
        self.decisions.remove(call_id)
    }

    async fn wait_decision(&mut self, call_id: &str, timeout: Duration) -> DecisionWait {
        if self.take_cancelled() {
            return DecisionWait::Cancelled;
        }
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            if let Some(decision) = self.take_decision(call_id) {
                return DecisionWait::Decision(decision);
            }
            if self.cancelled {
                return DecisionWait::Cancelled;
            }
            if !self.rx_open {
                return DecisionWait::Interrupted("host control channel closed".into());
            }
            let now = tokio::time::Instant::now();
            if now >= deadline {
                return DecisionWait::Timeout;
            }
            let rx_open = self.rx_open;
            tokio::select! {
                _ = tokio::time::sleep(deadline - now) => return DecisionWait::Timeout,
                msg = self.rx.recv(), if rx_open => {
                    match msg {
                        Some(ControlMessage::Decision { call_id: got, decision }) => {
                            self.decisions.insert(got, decision);
                        }
                        Some(ControlMessage::Cancel) => {
                            self.cancelled = true;
                            return DecisionWait::Cancelled;
                        }
                        None => self.rx_open = false,
                    }
                }
            }
        }
    }

    async fn chat(
        &mut self,
        model: &dyn ModelClient,
        messages: &[Message],
        tools: &[ToolSpec],
        timeout: Duration,
    ) -> ChatOutcome {
        if self.take_cancelled() {
            return ChatOutcome::Cancelled;
        }

        let future = model.chat(messages, tools);
        tokio::pin!(future);
        let mut timer = Box::pin(tokio::time::sleep(timeout));
        loop {
            let rx_open = self.rx_open;
            tokio::select! {
                result = &mut future => {
                    return match result {
                        Ok(reply) => ChatOutcome::Reply(reply),
                        Err(err) => ChatOutcome::Failed(err.to_string()),
                    };
                }
                _ = &mut timer => return ChatOutcome::Timeout,
                msg = self.rx.recv(), if rx_open => {
                    match msg {
                        Some(ControlMessage::Decision { call_id, decision }) => {
                            self.decisions.insert(call_id, decision);
                        }
                        Some(ControlMessage::Cancel) => {
                            self.cancelled = true;
                            return ChatOutcome::Cancelled;
                        }
                        None => self.rx_open = false,
                    }
                }
            }
        }
    }
}

enum DecisionWait {
    Decision(Decision),
    Cancelled,
    Timeout,
    Interrupted(String),
}

enum ChatOutcome {
    Reply(ModelReply),
    Cancelled,
    Timeout,
    Failed(String),
}

enum BatchOutcome {
    Continue,
    Cancelled,
    Interrupted(String),
}

enum LoopOutcome {
    Done {
        answer: String,
        turns: u32,
        final_recorded: bool,
    },
    Cancelled {
        reason: Option<String>,
    },
    BudgetExceeded {
        reason: String,
    },
    Interrupted {
        reason: String,
    },
    Failed {
        reason: String,
    },
    AlreadyTerminal(RunStatus),
}

#[derive(Clone)]
struct Batch {
    turn_id: u32,
    text: Option<String>,
    calls_empty: bool,
    pending: Vec<crate::model::ToolCall>,
}

struct EventEmitter {
    run_id: String,
    seq: u64,
    tx: mpsc::UnboundedSender<EventEnvelope>,
}

impl EventEmitter {
    fn new(run_id: String, tx: mpsc::UnboundedSender<EventEnvelope>) -> Self {
        Self { run_id, seq: 0, tx }
    }

    fn emit(&mut self, event: Event) {
        self.seq += 1;
        let envelope = EventEnvelope {
            run_id: self.run_id.clone(),
            seq: self.seq,
            event,
        };
        // A disconnected host does not stop the run; it only misses events.
        let _ = self.tx.send(envelope);
    }
}

fn spawn_run(inner: Arc<EngineInner>, run_id: String, resume: bool) -> (RunHandle, EventStream) {
    let (event_tx, event_rx) = mpsc::unbounded_channel();
    let (control_tx, control_rx) = mpsc::unbounded_channel();
    let status = Arc::new(Mutex::new(RunStatus::Running));
    let emitter = EventEmitter::new(run_id.clone(), event_tx);
    let handle = RunHandle {
        run_id: run_id.clone(),
        control: control_tx,
        status: status.clone(),
        taskline: inner.taskline.clone(),
        detailbook: inner.detailbook.clone(),
    };
    tokio::spawn(async move {
        run_task(
            inner,
            run_id,
            status,
            ControlInbox::new(control_rx),
            emitter,
            resume,
        )
        .await;
    });
    (handle, EventStream { rx: event_rx })
}

async fn run_task(
    inner: Arc<EngineInner>,
    run_id: String,
    status: Arc<Mutex<RunStatus>>,
    mut inbox: ControlInbox,
    mut emitter: EventEmitter,
    resume: bool,
) {
    let outcome = match run_loop(&inner, &mut inbox, &mut emitter, resume).await {
        Ok(outcome) => outcome,
        Err(err) => LoopOutcome::Failed {
            reason: err.to_string(),
        },
    };
    finalize(inner, run_id, status, emitter, outcome).await;
}

async fn run_loop(
    inner: &EngineInner,
    inbox: &mut ControlInbox,
    emitter: &mut EventEmitter,
    resume: bool,
) -> Result<LoopOutcome, EngineError> {
    let entries = inner.replay()?;
    let view = TaskView::from_journal(&entries);
    if view.status != RunStatus::Running {
        return Ok(LoopOutcome::AlreadyTerminal(view.status));
    }

    let exempt = if resume {
        pending_call_keys(&entries)
    } else {
        HashSet::new()
    };
    let mut messages = hydrate(inner, &entries, &exempt)?;
    let mut turn_count = current_run_turns(&entries);
    let mut next_turn = max_turn_id(&entries).saturating_add(1);
    let mut open_turn = open_turn_id(&entries);

    if let Some(mut batch) = latest_batch(&entries) {
        // A Reject that was journaled immediately before the crash is already
        // a final decision. Materialize its tool result instead of asking the
        // host a second time.
        if let Some(call_id) = last_rejected_call(&entries) {
            if batch
                .pending
                .iter()
                .any(|call| call.call_id.as_str() == call_id)
            {
                let detail = inner.put_detail(DetailKind::Rejected, b"user rejected")?;
                inner.append(TaskEvent::ToolResulted {
                    turn_id: batch.turn_id,
                    call_id: call_id.to_owned(),
                    detail: detail.clone(),
                    is_error: true,
                })?;
                messages.push(Message::tool(call_id, "用户拒绝执行"));
                emitter.emit(Event::ActionResult {
                    call_id: call_id.to_owned(),
                    detail_ref: detail,
                    summary: "rejected".into(),
                    is_error: true,
                });
                batch
                    .pending
                    .retain(|call| call.call_id.as_str() != call_id);
            }
        }
        if batch.calls_empty {
            return Ok(match batch.text {
                Some(answer) => LoopOutcome::Done {
                    answer,
                    turns: turn_count,
                    final_recorded: false,
                },
                None => LoopOutcome::Failed {
                    reason: "model returned neither text nor tool calls".into(),
                },
            });
        }
        if !batch.pending.is_empty() {
            match execute_batch(inner, &batch, &mut messages, inbox, emitter).await? {
                BatchOutcome::Continue => {}
                BatchOutcome::Cancelled => {
                    return Ok(LoopOutcome::Cancelled { reason: None });
                }
                BatchOutcome::Interrupted(reason) => {
                    return Ok(LoopOutcome::Interrupted { reason });
                }
            }
        }
    }

    loop {
        if inbox.take_cancelled() {
            return Ok(LoopOutcome::Cancelled { reason: None });
        }

        let turn_id = if let Some(turn_id) = open_turn.take() {
            if turn_count > inner.config.max_turns {
                return Ok(LoopOutcome::BudgetExceeded {
                    reason: "max turns".into(),
                });
            }
            turn_id
        } else {
            if turn_count >= inner.config.max_turns {
                return Ok(LoopOutcome::BudgetExceeded {
                    reason: "max turns".into(),
                });
            }
            let turn_id = next_turn;
            next_turn = next_turn.saturating_add(1);
            inner.append(TaskEvent::TurnStarted { turn_id })?;
            turn_count += 1;
            turn_id
        };

        let tool_specs = inner.tools.specs();
        let reply = match inbox
            .chat(
                inner.model.as_ref(),
                &messages,
                &tool_specs,
                inner.config.model_timeout,
            )
            .await
        {
            ChatOutcome::Reply(reply) => reply,
            ChatOutcome::Cancelled => {
                return Ok(LoopOutcome::Cancelled { reason: None });
            }
            ChatOutcome::Timeout => {
                return Ok(LoopOutcome::Failed {
                    reason: "model request timed out".into(),
                });
            }
            ChatOutcome::Failed(reason) => {
                return Ok(LoopOutcome::Failed { reason });
            }
        };

        let calls = reply.tool_calls.clone();
        inner.append(TaskEvent::AssistantAction {
            turn_id,
            text: reply.text.clone(),
            tool_calls: calls.clone(),
        })?;
        if let Some(text) = &reply.text {
            emitter.emit(Event::Text { text: text.clone() });
        }

        if calls.is_empty() {
            return Ok(match reply.text {
                Some(answer) => LoopOutcome::Done {
                    answer,
                    turns: turn_count,
                    final_recorded: false,
                },
                None => LoopOutcome::Failed {
                    reason: "model returned neither text nor tool calls".into(),
                },
            });
        }

        let batch = Batch {
            turn_id,
            text: reply.text,
            calls_empty: false,
            pending: calls,
        };
        match execute_batch(inner, &batch, &mut messages, inbox, emitter).await? {
            BatchOutcome::Continue => {}
            BatchOutcome::Cancelled => {
                return Ok(LoopOutcome::Cancelled { reason: None });
            }
            BatchOutcome::Interrupted(reason) => {
                return Ok(LoopOutcome::Interrupted { reason });
            }
        }
    }
}

async fn execute_batch(
    inner: &EngineInner,
    batch: &Batch,
    messages: &mut Vec<Message>,
    inbox: &mut ControlInbox,
    emitter: &mut EventEmitter,
) -> Result<BatchOutcome, EngineError> {
    for call in &batch.pending {
        if inbox.take_cancelled() {
            return Ok(BatchOutcome::Cancelled);
        }

        emitter.emit(Event::ActionRequest {
            call_id: call.call_id.clone(),
            tool: call.name.clone(),
            args: call.args.clone(),
        });

        let tool = inner.tools.get(&call.name);
        let mut approved = true;
        if let Some(tool_ref) = &tool {
            if tool_ref.needs_confirm(&call.args) {
                emitter.emit(Event::NeedConfirm {
                    call_id: call.call_id.clone(),
                    tool: call.name.clone(),
                    args: call.args.clone(),
                });
                match inbox
                    .wait_decision(&call.call_id, inner.config.decision_timeout)
                    .await
                {
                    DecisionWait::Decision(Decision::Approve) => {
                        inner.append(TaskEvent::ConfirmationDecision {
                            turn_id: batch.turn_id,
                            call_id: call.call_id.clone(),
                            decision: Decision::Approve,
                        })?;
                    }
                    DecisionWait::Decision(Decision::Reject) => {
                        inner.append(TaskEvent::ConfirmationDecision {
                            turn_id: batch.turn_id,
                            call_id: call.call_id.clone(),
                            decision: Decision::Reject,
                        })?;
                        approved = false;
                    }
                    DecisionWait::Timeout => {
                        return Ok(BatchOutcome::Interrupted("confirmation timeout".into()));
                    }
                    DecisionWait::Cancelled => {
                        return Ok(BatchOutcome::Cancelled);
                    }
                    DecisionWait::Interrupted(reason) => {
                        return Ok(BatchOutcome::Interrupted(reason));
                    }
                }
            }
        }

        if !approved {
            let detail = inner.put_detail(DetailKind::Rejected, b"user rejected")?;
            inner.append(TaskEvent::ToolResulted {
                turn_id: batch.turn_id,
                call_id: call.call_id.clone(),
                detail: detail.clone(),
                is_error: true,
            })?;
            messages.push(Message::tool(call.call_id.clone(), "用户拒绝执行"));
            emitter.emit(Event::ActionResult {
                call_id: call.call_id.clone(),
                detail_ref: detail,
                summary: "rejected".into(),
                is_error: true,
            });
            continue;
        }

        let output = match tool {
            Some(tool_ref) => {
                let result = tokio::time::timeout(
                    inner.config.tool_timeout,
                    tool_ref.execute(call.args.clone()),
                )
                .await;
                match result {
                    Ok(Ok(output)) => output,
                    Ok(Err(err)) => ToolOutput::error(DetailKind::ToolError, err.to_string()),
                    Err(_) => {
                        tool_ref.cancel();
                        ToolOutput::error(
                            DetailKind::ToolError,
                            format!("tool `{}` timed out", call.name),
                        )
                    }
                }
            }
            None => ToolOutput::error(
                DetailKind::ToolError,
                format!("unknown tool `{}`", call.name),
            ),
        };

        let detail = inner.put_detail(output.kind, &output.content)?;
        inner.append(TaskEvent::ToolResulted {
            turn_id: batch.turn_id,
            call_id: call.call_id.clone(),
            detail: detail.clone(),
            is_error: output.is_error,
        })?;
        let injected = render_detail(&output.content, &detail);
        messages.push(Message::tool(call.call_id.clone(), injected));
        emitter.emit(Event::ActionResult {
            call_id: call.call_id.clone(),
            detail_ref: detail,
            summary: output.summary,
            is_error: output.is_error,
        });

        // A cancellation may have arrived while the tool was executing. The
        // result above is journaled first, so a restart sees the completed
        // action rather than replaying it.
        if inbox.take_cancelled() {
            return Ok(BatchOutcome::Cancelled);
        }
    }

    Ok(BatchOutcome::Continue)
}

fn hydrate(
    inner: &EngineInner,
    entries: &[Journaled],
    exempt: &HashSet<(u32, String)>,
) -> Result<Vec<Message>, EngineError> {
    let mut messages = Vec::new();
    if !inner.config.system_prompt.trim().is_empty() {
        messages.push(Message::system(inner.config.system_prompt.clone()));
    }

    let mut index = 0;
    while index < entries.len() {
        match &entries[index].event {
            TaskEvent::RunStarted { goal, images, .. } => {
                messages.push(run_started_message(inner, goal, images)?);
                index += 1;
            }
            TaskEvent::AssistantAction {
                turn_id,
                text,
                tool_calls,
            } => {
                if text.is_none() && tool_calls.is_empty() {
                    index += 1;
                    continue;
                }

                messages.push(Message::assistant(text.clone(), tool_calls.clone()));
                if tool_calls.is_empty() {
                    index += 1;
                    continue;
                }

                let end = batch_end(entries, index + 1);
                let results =
                    collect_batch_tool_results(inner, &entries[index + 1..end], *turn_id)?;
                let rejected = collect_batch_rejections(&entries[index + 1..end], *turn_id);
                for call in tool_calls {
                    let key = (*turn_id, call.call_id.clone());
                    if let Some((detail, content)) = results.get(&key) {
                        messages.push(Message::tool(
                            call.call_id.clone(),
                            render_detail(content, detail),
                        ));
                    } else if !exempt.contains(&key) {
                        let content = if rejected.contains(&key) {
                            "user rejected"
                        } else {
                            "run ended before execution"
                        };
                        messages.push(Message::tool(call.call_id.clone(), content));
                    }
                }
                index = end;
            }
            TaskEvent::ToolResulted {
                call_id, detail, ..
            } => {
                let content = lock(&inner.detailbook).get(&detail.key)?;
                messages.push(Message::tool(
                    call_id.clone(),
                    render_detail(&content, detail),
                ));
                index += 1;
            }
            TaskEvent::FinalAnswer { text } => {
                if !last_message_is_same_answer(&messages, text) {
                    messages.push(Message::assistant(Some(text.clone()), Vec::new()));
                }
                index += 1;
            }
            TaskEvent::TurnStarted { .. }
            | TaskEvent::ConfirmationDecision { .. }
            | TaskEvent::RunFinished { .. } => index += 1,
        }
    }
    Ok(messages)
}

fn batch_end(entries: &[Journaled], start: usize) -> usize {
    let mut end = start;
    while end < entries.len()
        && matches!(
            entries[end].event,
            TaskEvent::ToolResulted { .. } | TaskEvent::ConfirmationDecision { .. }
        )
    {
        end += 1;
    }
    end
}

type CallKey = (u32, String);

fn collect_batch_tool_results(
    inner: &EngineInner,
    entries: &[Journaled],
    turn_id: u32,
) -> Result<HashMap<CallKey, (DetailRef, Vec<u8>)>, EngineError> {
    let mut results = HashMap::new();
    for entry in entries {
        if let TaskEvent::ToolResulted {
            turn_id: result_turn,
            call_id,
            detail,
            ..
        } = &entry.event
        {
            if *result_turn == turn_id {
                let content = lock(&inner.detailbook).get(&detail.key)?;
                results
                    .entry((turn_id, call_id.clone()))
                    .or_insert_with(|| (detail.clone(), content));
            }
        }
    }
    Ok(results)
}

fn collect_batch_rejections(entries: &[Journaled], turn_id: u32) -> HashSet<CallKey> {
    entries
        .iter()
        .filter_map(|entry| match &entry.event {
            TaskEvent::ConfirmationDecision {
                turn_id: decision_turn,
                call_id,
                decision: Decision::Reject,
            } if *decision_turn == turn_id => Some((turn_id, call_id.clone())),
            _ => None,
        })
        .collect()
}

fn last_message_is_same_answer(messages: &[Message], text: &str) -> bool {
    messages.last().is_some_and(|message| {
        message.role == "assistant"
            && message.tool_calls.is_empty()
            && message.text_content().as_deref() == Some(text)
    })
}

fn render_detail(content: &[u8], detail: &DetailRef) -> String {
    if content.len() <= MAX_INLINE_BYTES {
        return String::from_utf8_lossy(content).into_owned();
    }
    let preview = String::from_utf8_lossy(&content[..MAX_INLINE_BYTES]);
    format!(
        "{preview}\n\n[truncated: full result is {} bytes in DetailBook; key={}; kind={:?}]",
        detail.bytes, detail.key, detail.kind
    )
}

fn latest_batch(entries: &[Journaled]) -> Option<Batch> {
    let mut batch: Option<Batch> = None;
    for entry in entries {
        match &entry.event {
            TaskEvent::RunStarted { .. } | TaskEvent::TurnStarted { .. } => batch = None,
            TaskEvent::AssistantAction {
                turn_id,
                text,
                tool_calls,
            } => {
                batch = Some(Batch {
                    turn_id: *turn_id,
                    text: text.clone(),
                    calls_empty: tool_calls.is_empty(),
                    pending: tool_calls.clone(),
                });
            }
            TaskEvent::ToolResulted {
                turn_id, call_id, ..
            } => {
                if let Some(batch) = &mut batch {
                    if *turn_id == batch.turn_id {
                        batch
                            .pending
                            .retain(|call| call.call_id.as_str() != call_id.as_str());
                    }
                }
            }
            TaskEvent::FinalAnswer { .. } | TaskEvent::RunFinished { .. } => batch = None,
            TaskEvent::ConfirmationDecision { .. } => {}
        }
    }
    batch
}

fn pending_call_keys(entries: &[Journaled]) -> HashSet<(u32, String)> {
    latest_batch(entries)
        .map(|batch| {
            batch
                .pending
                .into_iter()
                .map(|call| (batch.turn_id, call.call_id))
                .collect()
        })
        .unwrap_or_default()
}

fn latest_run_id(entries: &[Journaled]) -> Option<String> {
    entries.iter().rev().find_map(|entry| match &entry.event {
        TaskEvent::RunStarted { run_id, .. } => Some(run_id.clone()),
        _ => None,
    })
}

fn last_rejected_call(entries: &[Journaled]) -> Option<&str> {
    match entries.last().map(|entry| &entry.event) {
        Some(TaskEvent::ConfirmationDecision {
            call_id,
            decision: Decision::Reject,
            ..
        }) => Some(call_id.as_str()),
        _ => None,
    }
}

fn current_run_turns(entries: &[Journaled]) -> u32 {
    let mut count = 0;
    for entry in entries {
        match &entry.event {
            TaskEvent::RunStarted { .. } => count = 0,
            TaskEvent::TurnStarted { .. } => count += 1,
            _ => {}
        }
    }
    count
}

fn max_turn_id(entries: &[Journaled]) -> u32 {
    entries
        .iter()
        .filter_map(|entry| match &entry.event {
            TaskEvent::TurnStarted { turn_id } => Some(*turn_id),
            _ => None,
        })
        .max()
        .unwrap_or(0)
}

fn open_turn_id(entries: &[Journaled]) -> Option<u32> {
    match entries.last().map(|entry| &entry.event) {
        Some(TaskEvent::TurnStarted { turn_id }) => Some(*turn_id),
        _ => None,
    }
}

impl EngineInner {
    fn replay(&self) -> Result<Vec<Journaled>, EngineError> {
        Ok(lock(&self.taskline).replay()?)
    }

    fn append(&self, event: TaskEvent) -> Result<u64, EngineError> {
        Ok(lock(&self.taskline).append(event)?)
    }

    fn put_detail(&self, kind: DetailKind, content: &[u8]) -> Result<DetailRef, EngineError> {
        Ok(lock(&self.detailbook).put(kind, content)?)
    }

    fn normalize_host_images(
        &self,
        images: Vec<ImageSource>,
    ) -> Result<Vec<ImageSource>, EngineError> {
        let mut normalized = Vec::with_capacity(images.len());
        for image in images {
            if matches!(image, ImageSource::Blob { .. }) {
                return Err(ImageError::BlobNotAcceptedFromHost.into());
            }
            image.validate()?;
            match image {
                ImageSource::Inline { mime, base64 } => {
                    let content = STANDARD
                        .decode(&base64)
                        .map_err(|err| ImageError::BadInlineBase64(err.to_string()))?;
                    let detail = self.put_detail(DetailKind::Image, &content)?;
                    normalized.push(ImageSource::Blob { mime, detail });
                }
                image => normalized.push(image),
            }
        }
        Ok(normalized)
    }
}

fn run_started_message(
    inner: &EngineInner,
    goal: &str,
    images: &[ImageSource],
) -> Result<Message, EngineError> {
    if images.is_empty() {
        return Ok(Message::user(goal.to_owned()));
    }

    let mut blocks = vec![ContentBlock::Text(goal.to_owned())];
    for image in images {
        match image {
            ImageSource::Inline { .. } => return Err(LoadError::InlineInJournal.into()),
            ImageSource::Url(url) => {
                image.validate()?;
                blocks.push(ContentBlock::Image(ImageSource::Url(url.clone())));
            }
            ImageSource::Blob { mime, detail } => {
                image.validate()?;
                let content = match lock(&inner.detailbook).get(&detail.key) {
                    Ok(content) => content,
                    Err(DetailError::NotFound(_)) => {
                        return Err(LoadError::MissingImageBlob(detail.key.clone()).into())
                    }
                    Err(err) => return Err(EngineError::Detail(err)),
                };
                let data_url = format!("data:{mime};base64,{}", STANDARD.encode(content));
                blocks.push(ContentBlock::Image(ImageSource::Url(data_url)));
            }
        }
    }
    Ok(Message::user_with_content(blocks))
}

async fn finalize(
    inner: Arc<EngineInner>,
    run_id: String,
    status: Arc<Mutex<RunStatus>>,
    mut emitter: EventEmitter,
    outcome: LoopOutcome,
) {
    // Lock order is always active_run -> taskline. This avoids a deadlock with
    // submit(), which holds the active slot while appending RunStarted.
    let mut active = lock(&inner.active_run);
    let mut terminal_status;
    let host_event: Option<Event>;

    match outcome {
        LoopOutcome::Done {
            answer,
            turns,
            final_recorded,
        } => {
            terminal_status = RunStatus::Done;
            host_event = Some(Event::Done {
                answer: answer.clone(),
                turns,
            });
            let result = (|| -> Result<(), EngineError> {
                if !final_recorded {
                    inner.append(TaskEvent::FinalAnswer { text: answer })?;
                }
                inner.append(TaskEvent::RunFinished {
                    status: RunStatus::Done,
                    reason: None,
                })?;
                Ok(())
            })();
            if let Err(err) = result {
                terminal_status = RunStatus::Failed;
                let message = format!("failed to finalize run: {err}");
                *lock(&status) = terminal_status;
                clear_active(&mut active, &run_id);
                drop(active);
                emitter.emit(Event::Error { message });
                return;
            }
        }
        LoopOutcome::Cancelled { reason } => {
            terminal_status = RunStatus::Cancelled;
            host_event = Some(Event::Error {
                message: reason.clone().unwrap_or_else(|| "run cancelled".into()),
            });
            let _ = close_terminal_pending_calls(&inner);
            let _ = inner.append(TaskEvent::RunFinished {
                status: RunStatus::Cancelled,
                reason,
            });
        }
        LoopOutcome::BudgetExceeded { reason } => {
            terminal_status = RunStatus::BudgetExceeded;
            host_event = Some(Event::Error {
                message: format!("budget exceeded: {reason}"),
            });
            let _ = close_terminal_pending_calls(&inner);
            let _ = inner.append(TaskEvent::RunFinished {
                status: RunStatus::BudgetExceeded,
                reason: Some(reason),
            });
        }
        LoopOutcome::Interrupted { reason } => {
            terminal_status = RunStatus::Interrupted;
            host_event = Some(Event::Error {
                message: format!("run interrupted: {reason}"),
            });
            let _ = close_terminal_pending_calls(&inner);
            let _ = inner.append(TaskEvent::RunFinished {
                status: RunStatus::Interrupted,
                reason: Some(reason),
            });
        }
        LoopOutcome::Failed { reason } => {
            terminal_status = RunStatus::Failed;
            host_event = Some(Event::Error {
                message: format!("run failed: {reason}"),
            });
            let _ = close_terminal_pending_calls(&inner);
            let _ = inner.append(TaskEvent::RunFinished {
                status: RunStatus::Failed,
                reason: Some(reason),
            });
        }
        LoopOutcome::AlreadyTerminal(existing) => {
            terminal_status = existing;
            host_event = None;
        }
    }

    *lock(&status) = terminal_status;
    clear_active(&mut active, &run_id);
    drop(active);
    if let Some(event) = host_event {
        emitter.emit(event);
    }
}

fn clear_active(active: &mut MutexGuard<'_, Option<String>>, run_id: &str) {
    if active.as_deref() == Some(run_id) {
        **active = None;
    }
}

fn close_terminal_pending_calls(inner: &EngineInner) -> Result<(), EngineError> {
    let entries = inner.replay()?;
    let Some(batch) = latest_batch(&entries) else {
        return Ok(());
    };
    if batch.calls_empty || batch.pending.is_empty() {
        return Ok(());
    }

    let rejected = collect_batch_rejections(&entries, batch.turn_id);
    for call in batch.pending {
        let key = (batch.turn_id, call.call_id.clone());
        let (kind, content): (DetailKind, &[u8]) = if rejected.contains(&key) {
            (DetailKind::Rejected, b"user rejected")
        } else {
            (DetailKind::ToolError, b"run ended before execution")
        };
        let detail = inner.put_detail(kind, content)?;
        inner.append(TaskEvent::ToolResulted {
            turn_id: batch.turn_id,
            call_id: call.call_id,
            detail,
            is_error: true,
        })?;
    }
    Ok(())
}

fn prepare_workspace(path: &Path) -> Result<(), EngineError> {
    std::fs::create_dir_all(path).map_err(|source| EngineError::Io {
        path: path.to_path_buf(),
        source,
    })
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use tempfile::tempdir;

    struct TextModel;

    #[async_trait]
    impl ModelClient for TextModel {
        async fn chat(
            &self,
            _messages: &[Message],
            _tools: &[ToolSpec],
        ) -> Result<ModelReply, crate::model::ModelError> {
            Ok(ModelReply::text("done"))
        }
    }

    fn test_engine(taskdir: &Path) -> Engine {
        let config = EngineConfig::new(taskdir);
        Engine::new(config, Arc::new(TextModel), ToolRegistry::new()).unwrap()
    }

    #[tokio::test]
    async fn a_text_reply_finishes_and_is_journaled() {
        let dir = tempdir().unwrap();
        let engine = test_engine(dir.path());
        let (handle, mut events) = engine.submit("hello".into()).await.unwrap();

        let mut saw_done = false;
        while let Some(envelope) = events.recv().await {
            if let Event::Done { answer, .. } = envelope.event {
                assert_eq!(answer, "done");
                saw_done = true;
                break;
            }
        }
        assert!(saw_done);
        assert_eq!(handle.status(), RunStatus::Done);
        let view = engine.task_view().unwrap();
        assert_eq!(view.status, RunStatus::Done);
        assert_eq!(view.done.as_deref(), Some("done"));
    }

    #[tokio::test]
    async fn export_contains_the_finished_run() {
        let dir = tempdir().unwrap();
        let engine = test_engine(dir.path());
        let (handle, mut events) = engine.submit("hello".into()).await.unwrap();
        while let Some(envelope) = events.recv().await {
            if matches!(envelope.event, Event::Done { .. }) {
                break;
            }
        }
        let envelope = handle.export(None).await.unwrap();
        assert!(envelope.payload.taskline.len() >= 4);
    }
}
