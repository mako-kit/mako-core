//! Agent run loop, control plane, and recovery.
//!
//! The engine keeps only a per-run model view in memory. Every fact that must
//! survive a crash is first appended to the TaskLine (and fsynced); raw tool
//! output is stored in the DetailBook and referenced from the journal.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use serde_json::Value;
use sha2::{Digest, Sha256};
use thiserror::Error;
use tokio::sync::mpsc;
use tokio::sync::mpsc::error::TryRecvError;
use uuid::Uuid;

use crate::event::{Decision, ErrorReason, Event, EventEnvelope, RunStatus};
use crate::model::{
    ContentBlock, DeltaSink, ImageSource, Message, ModelClient, ModelError, ModelReply, ModelUsage,
    ModelUsageObserver, ResolvedRunOptions, RunOptions,
};
use crate::taskmemo::conversation::{
    project_conversation, ConversationPage, MAX_CONVERSATION_PAGE_ITEMS,
};
use crate::taskmemo::detailbook::{DetailBook, DetailError, DetailKind, DetailRef, FsDetailBook};
use crate::taskmemo::envelope::{export_taskmemo, load_taskmemo, Envelope, EnvelopeError};
use crate::taskmemo::taskline::{
    FsTaskLine, Journaled, ModelAttemptState, ModelRequestPurpose, ModelUsageSnapshot,
    PartialDetail, SeqRange, TaskDirLease, TaskEvent, TaskLine, TaskLineError, TaskLineWarning,
    TaskView,
};
use crate::taskmemo::usage::{
    latest_usage_snapshots, project_usage, totals_for_run, UsageProjectionError,
};
use crate::taskmemo::{ImageError, LoadError, TaskInput};
use crate::tools::{
    host::{parse_manifest, HostToolBroker, HostToolError, HostToolPoll},
    PolicyDecision, SimpleToolPolicy, Tool, ToolCallContext, ToolExecution, ToolOutput, ToolPolicy,
    ToolPolicyRequest, ToolRegistry, ToolSpec,
};

/// Maximum amount of a tool result placed in the model view. The full result
/// remains in the DetailBook (D3).
pub const MAX_INLINE_BYTES: usize = 64 * 1024;

const DETAIL_GET_TOOL: &str = "mako__core__detail_get";

/// Configuration for one engine/task directory.
#[derive(Debug, Clone)]
pub struct EngineConfig {
    pub taskdir: PathBuf,
    pub max_turns: u32,
    pub system_prompt: String,
    /// Sections appended after the (default or host-overridden) prompt. Used by
    /// scenario packs and v5 Skills; v7 only provides the slot.
    pub system_prompt_append: Vec<String>,
    /// Explicit opt-out: when true, no system message is sent at all.
    pub disable_system_prompt: bool,
    pub model_timeout: Duration,
    pub tool_timeout: Duration,
    pub max_output_bytes: usize,
    /// How long the engine waits for a host confirmation before marking the
    /// run `Interrupted`.
    pub decision_timeout: Duration,
}

impl EngineConfig {
    pub fn new(taskdir: impl Into<PathBuf>) -> Self {
        Self {
            taskdir: taskdir.into(),
            max_turns: 20,
            system_prompt: String::new(),
            system_prompt_append: Vec::new(),
            disable_system_prompt: false,
            model_timeout: Duration::from_secs(120),
            tool_timeout: Duration::from_secs(30),
            max_output_bytes: 8 * 1024 * 1024,
            decision_timeout: Duration::from_secs(300),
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

    #[error("model usage projection error: {0}")]
    Usage(#[from] UsageProjectionError),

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

    #[error("invalid engine configuration: {0}")]
    Config(String),

    #[error("invalid run options: {0}")]
    RunOptions(String),

    #[error("image error: {0}")]
    Image(#[from] ImageError),

    #[error("journal image error: {0}")]
    Load(#[from] LoadError),

    #[error("invalid host tools: {0}")]
    HostToolsInvalid(String),

    #[error("host tools state misuse: {0}")]
    HostToolsState(String),
}

/// Public engine handle. It is cheap to clone: all durable state is shared
/// through `EngineInner`. The auto-started-run receiver is shared behind a
/// mutex so clones observe the same stream of queue-drained runs.
#[derive(Clone)]
pub struct Engine {
    inner: Arc<EngineInner>,
    auto_run_rx: Arc<tokio::sync::Mutex<mpsc::UnboundedReceiver<(RunHandle, EventStream)>>>,
}

/// One entry waiting in the input queue, tagged with a stable id so the host
/// can cancel a specific pending item.
#[derive(Debug, Clone)]
pub struct QueuedInput {
    pub id: u64,
    pub goal: String,
    pub run_options: ResolvedRunOptions,
}

/// A per-task FIFO of host inputs submitted while a run was in flight.
///
/// It is in-memory and volatile by design (v6 design §2, 洞3): a queued item
/// is not yet a run and therefore not a fact, so it is never journaled and
/// does not survive a restart. Only runs recorded in the journal are
/// recovered; pending queue items are lost on crash. The host keeps its own
/// draft if it wants "remember what I hadn't sent".
#[derive(Default)]
struct InputQueue {
    items: VecDeque<(u64, TaskInput, ResolvedRunOptions)>,
    next_id: u64,
}

impl InputQueue {
    fn push(&mut self, input: TaskInput, run_options: ResolvedRunOptions) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        self.items.push_back((id, input, run_options));
        id
    }

    fn push_front(&mut self, id: u64, input: TaskInput, run_options: ResolvedRunOptions) {
        self.items.push_front((id, input, run_options));
    }

    fn pop_front(&mut self) -> Option<(u64, TaskInput, ResolvedRunOptions)> {
        self.items.pop_front()
    }

    /// Remove a not-yet-executed item by id. Returns true if it was present.
    fn cancel(&mut self, id: u64) -> bool {
        let before = self.items.len();
        self.items.retain(|(item_id, _, _)| *item_id != id);
        self.items.len() != before
    }

    fn snapshot(&self) -> Vec<QueuedInput> {
        self.items
            .iter()
            .map(|(id, input, run_options)| QueuedInput {
                id: *id,
                goal: input.goal.clone(),
                run_options: run_options.clone(),
            })
            .collect()
    }
}

struct EngineInner {
    config: EngineConfig,
    model: Arc<dyn ModelClient>,
    policy: Arc<dyn ToolPolicy>,
    tools: Mutex<ToolState>,
    host_tools: Arc<HostToolBroker>,
    taskline: Arc<Mutex<FsTaskLine>>,
    // Kept directly on EngineInner so detached run handles/tasks retain the
    // writer lease even after every public Engine handle is dropped.
    _taskdir_lease: Arc<TaskDirLease>,
    detailbook: Arc<Mutex<FsDetailBook>>,
    active_run: Mutex<Option<String>>,
    /// Per-task input queue (in-memory, volatile — see `InputQueue`). Shared
    /// with each `RunHandle` so a steer that arrives after the run has
    /// finished can self-downgrade into a queue item (v6 design §3 洞4).
    queue: Arc<Mutex<InputQueue>>,
    detail_page_in: Mutex<HashMap<String, u64>>,
    /// Sending end for runs the engine auto-starts by draining the queue after
    /// a previous run reached a terminal state. The host receives them via
    /// `Engine::next_run` (which owns the receiving end).
    auto_run_tx: mpsc::UnboundedSender<(RunHandle, EventStream)>,
}

struct ToolState {
    registry: ToolRegistry,
    frozen: bool,
    host_registered: bool,
}

impl EngineInner {
    fn resolve_run_options(&self, options: &RunOptions) -> Result<ResolvedRunOptions, EngineError> {
        let resolved = self
            .model
            .resolve_run_options(options)
            .map_err(|err| EngineError::RunOptions(err.to_string()))?;
        resolved
            .context_profile
            .validate()
            .map_err(|err| EngineError::RunOptions(err.to_string()))?;
        Ok(resolved)
    }

    /// Append a host input to the per-task queue. If no run is in flight, no
    /// terminal state will ever drain the queue, so drain it now — running the
    /// head item immediately is exactly what would have happened had a run
    /// just finished. A task with no journal at all has nothing to continue
    /// from; reject instead of leaving a permanently pending item behind.
    fn enqueue_input(
        self: &Arc<Self>,
        input: TaskInput,
        run_options: ResolvedRunOptions,
    ) -> Result<u64, EngineError> {
        self.ensure_healthy()?;
        if input.goal.trim().is_empty() {
            return Err(EngineError::InvalidGoal);
        }
        let id = lock(&self.queue).push(input, run_options);
        if lock(&self.active_run).is_none() {
            if let Err(err) = drain_queue(self) {
                if matches!(err, EngineError::NoRun) {
                    lock(&self.queue).cancel(id);
                    return Err(err);
                }
            }
        }
        Ok(id)
    }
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

/// Result of a steering attempt (v6 design §3 洞4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SteerOutcome {
    /// The message was injected into the still-running run and will be folded
    /// into the next advancement step.
    Injected,
    /// The run had already finished; the message was downgraded into an input
    /// queue item with the given id (equivalent to enqueueing the next run).
    Queued(u64),
}

/// A control handle for one run.
#[derive(Clone)]
pub struct RunHandle {
    run_id: String,
    control: mpsc::UnboundedSender<ControlMessage>,
    status: Arc<Mutex<RunStatus>>,
    /// The engine this run belongs to. Used to downgrade a steer that lost the
    /// terminal race into a queued input (v6 design §3 洞4) and to drain that
    /// queue immediately, so the downgraded input is not stranded.
    inner: Arc<EngineInner>,
    run_options: ResolvedRunOptions,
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

    /// Inject a steering message into the running run. It is folded into the
    /// next advancement step and journaled as that step's user input.
    ///
    /// Terminal race (v6 design §3 洞4): if the run has already finished (its
    /// control channel is closed), the steer cannot reach a next step. Rather
    /// than dropping it or erroring, it is downgraded into an input-queue item
    /// — equivalent to "send this as the next run". The returned
    /// [`SteerOutcome`] tells the host which path was taken so its UI can
    /// reflect that the message became a queued input instead of steering the
    /// (now finished) run.
    pub async fn steer(&self, text: &str) -> Result<SteerOutcome, EngineError> {
        if text.trim().is_empty() {
            return Err(EngineError::InvalidGoal);
        }
        match self.control.send(ControlMessage::Steer {
            text: text.to_owned(),
        }) {
            Ok(()) => Ok(SteerOutcome::Injected),
            Err(_) => {
                // Run already terminal: downgrade to a queued input. Because
                // no later run is guaranteed to exist, the enqueue drains the
                // queue itself when the engine is idle; otherwise the queue
                // item waits for the run that is still finishing to drain it.
                let id = self
                    .inner
                    .enqueue_input(TaskInput::text(text), self.run_options.clone())?;
                Ok(SteerOutcome::Queued(id))
            }
        }
    }

    pub fn status(&self) -> RunStatus {
        *lock(&self.status)
    }

    /// Export a stable snapshot. `upto_seq` is inclusive and refers to the
    /// journal sequence, not the host event sequence.
    pub async fn export(&self, upto_seq: Option<u64>) -> Result<Envelope, EngineError> {
        let taskline = lock(&self.inner.taskline);
        taskline.ensure_healthy()?;
        let detailbook = lock(&self.inner.detailbook);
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
        Self::new_with_policy(config, model, tools, Arc::new(SimpleToolPolicy::default()))
    }

    pub fn new_with_policy(
        config: EngineConfig,
        model: Arc<dyn ModelClient>,
        tools: ToolRegistry,
        policy: Arc<dyn ToolPolicy>,
    ) -> Result<Self, EngineError> {
        std::fs::create_dir_all(&config.taskdir).map_err(|source| EngineError::Io {
            path: config.taskdir.clone(),
            source,
        })?;
        let taskline = FsTaskLine::new(&config.taskdir)?;
        let detailbook = FsDetailBook::new(&config.taskdir)?;
        Ok(Self::from_parts(
            config, model, tools, policy, taskline, detailbook,
        ))
    }

    /// Load a TaskMemo envelope into an empty task directory and construct an
    /// engine ready to continue it. The target directory must be empty (D6).
    pub fn load(
        config: EngineConfig,
        model: Arc<dyn ModelClient>,
        tools: ToolRegistry,
        envelope: &Envelope,
    ) -> Result<Self, EngineError> {
        Self::load_with_policy(
            config,
            model,
            tools,
            envelope,
            Arc::new(SimpleToolPolicy::default()),
        )
    }

    pub fn load_with_policy(
        config: EngineConfig,
        model: Arc<dyn ModelClient>,
        tools: ToolRegistry,
        envelope: &Envelope,
        policy: Arc<dyn ToolPolicy>,
    ) -> Result<Self, EngineError> {
        let loaded = load_taskmemo(config.taskdir.clone(), envelope)?;
        Ok(Self::from_parts(
            config,
            model,
            tools,
            policy,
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

    pub fn load_json_with_policy(
        config: EngineConfig,
        model: Arc<dyn ModelClient>,
        tools: ToolRegistry,
        raw: &str,
        policy: Arc<dyn ToolPolicy>,
    ) -> Result<Self, EngineError> {
        let envelope = Envelope::from_json(raw)?;
        Self::load_with_policy(config, model, tools, &envelope, policy)
    }

    fn from_parts(
        config: EngineConfig,
        model: Arc<dyn ModelClient>,
        tools: ToolRegistry,
        policy: Arc<dyn ToolPolicy>,
        taskline: FsTaskLine,
        detailbook: FsDetailBook,
    ) -> Self {
        let (auto_run_tx, auto_run_rx) = mpsc::unbounded_channel();
        let host_tools = Arc::new(HostToolBroker::default());
        let taskdir_lease = taskline.lease();
        Self {
            inner: Arc::new(EngineInner {
                config,
                model,
                policy,
                tools: Mutex::new(ToolState {
                    registry: tools,
                    frozen: false,
                    host_registered: false,
                }),
                host_tools,
                taskline: Arc::new(Mutex::new(taskline)),
                _taskdir_lease: taskdir_lease,
                detailbook: Arc::new(Mutex::new(detailbook)),
                active_run: Mutex::new(None),
                queue: Arc::new(Mutex::new(InputQueue::default())),
                detail_page_in: Mutex::new(HashMap::new()),
                auto_run_tx,
            }),
            auto_run_rx: Arc::new(tokio::sync::Mutex::new(auto_run_rx)),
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

    /// Return a stable page derived from TaskLine facts. The cursor is an
    /// exclusive journal sequence and remains valid across process restarts.
    pub fn conversation(
        &self,
        after_cursor: u64,
        limit: usize,
    ) -> Result<ConversationPage, EngineError> {
        if !(1..=MAX_CONVERSATION_PAGE_ITEMS).contains(&limit) {
            return Err(EngineError::Config(format!(
                "conversation limit must be in 1..={MAX_CONVERSATION_PAGE_ITEMS}"
            )));
        }
        let entries = lock(&self.inner.taskline).replay()?;
        Ok(project_conversation(&entries, after_cursor, limit)?)
    }

    pub async fn export(&self, upto_seq: Option<u64>) -> Result<Envelope, EngineError> {
        let taskline = lock(&self.inner.taskline);
        taskline.ensure_healthy()?;
        let detailbook = lock(&self.inner.detailbook);
        export_taskmemo(&taskline, &detailbook, upto_seq).map_err(EngineError::from)
    }

    /// Atomically add the one host capability manifest before the first run.
    pub fn register_host_tools(&self, manifest_json: &str) -> Result<(), EngineError> {
        self.inner.ensure_host_tools_registerable()?;
        let tools = parse_manifest(manifest_json, self.inner.host_tools.clone())
            .map_err(|err| EngineError::HostToolsInvalid(err.to_string()))?;
        if tools
            .iter()
            .any(|tool| tool.spec().name.starts_with("mako__core__"))
        {
            return Err(EngineError::HostToolsInvalid(
                "host manifests cannot register the reserved mako__core__ namespace".into(),
            ));
        }
        let mut state = lock(&self.inner.tools);
        ensure_host_tools_registerable(&state)?;

        let mut registry = state.registry.clone();
        for tool in tools {
            registry
                .register(tool)
                .map_err(|err| EngineError::HostToolsInvalid(err.to_string()))?;
        }
        state.registry = registry;
        state.host_registered = true;
        Ok(())
    }

    pub fn poll_host_tool(&self, capacity: usize) -> HostToolPoll {
        self.inner.host_tools.poll(capacity)
    }

    pub fn complete_host_tool(
        &self,
        request_id: &str,
        result_json: &str,
    ) -> Result<(), EngineError> {
        self.inner
            .host_tools
            .complete(request_id, result_json)
            .map_err(|err| match err {
                HostToolError::InvalidResult(_) => EngineError::HostToolsInvalid(err.to_string()),
                HostToolError::UnknownRequest(_) | HostToolError::NotDelivered(_) => {
                    EngineError::HostToolsState(err.to_string())
                }
                _ => EngineError::HostToolsState(err.to_string()),
            })
    }

    pub fn close_host_tools(&self) {
        self.inner.host_tools.close();
    }

    /// Start a new run. A task with an unfinished run must be resumed rather
    /// than submitted again, which keeps pending calls and turn budgets sane.
    pub async fn submit(&self, goal: String) -> Result<(RunHandle, EventStream), EngineError> {
        self.start_run(
            TaskInput::text(goal),
            RunOptions::default(),
            StartMode::Submit,
        )
        .await
    }

    pub async fn submit_with_options(
        &self,
        goal: String,
        options: RunOptions,
    ) -> Result<(RunHandle, EventStream), EngineError> {
        self.start_run(TaskInput::text(goal), options, StartMode::Submit)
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
        self.start_run(input, RunOptions::default(), StartMode::Submit)
            .await
    }

    pub async fn submit_input_with_options(
        &self,
        input: TaskInput,
        options: RunOptions,
    ) -> Result<(RunHandle, EventStream), EngineError> {
        self.start_run(input, options, StartMode::Submit).await
    }

    /// Append a new goal after the previous run has reached a terminal state.
    pub async fn continue_task(
        &self,
        goal: String,
    ) -> Result<(RunHandle, EventStream), EngineError> {
        self.start_run(
            TaskInput::text(goal),
            RunOptions::default(),
            StartMode::Continue,
        )
        .await
    }

    pub async fn continue_task_with_options(
        &self,
        goal: String,
        options: RunOptions,
    ) -> Result<(RunHandle, EventStream), EngineError> {
        self.start_run(TaskInput::text(goal), options, StartMode::Continue)
            .await
    }

    /// Continue with text and optional images, reusing the same TaskMemo.
    pub async fn continue_task_input(
        &self,
        input: TaskInput,
    ) -> Result<(RunHandle, EventStream), EngineError> {
        self.start_run(input, RunOptions::default(), StartMode::Continue)
            .await
    }

    pub async fn continue_task_input_with_options(
        &self,
        input: TaskInput,
        options: RunOptions,
    ) -> Result<(RunHandle, EventStream), EngineError> {
        self.start_run(input, options, StartMode::Continue).await
    }

    async fn start_run(
        &self,
        input: TaskInput,
        requested_options: RunOptions,
        mode: StartMode,
    ) -> Result<(RunHandle, EventStream), EngineError> {
        if input.goal.trim().is_empty() {
            return Err(EngineError::InvalidGoal);
        }
        self.inner.ensure_healthy()?;

        let mut active = lock(&self.inner.active_run);
        if let Some(run_id) = active.as_ref() {
            return Err(EngineError::RunAlreadyActive(run_id.clone()));
        }
        let run_options = self.inner.resolve_run_options(&requested_options)?;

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
        self.inner.freeze_tools();
        let mut taskline = lock(&self.inner.taskline);
        taskline.append(TaskEvent::RunStarted {
            run_id: run_id.clone(),
            goal: input.goal,
            images,
            run_number,
            run_options: Some(run_options.clone()),
        })?;
        drop(taskline);
        *active = Some(run_id.clone());
        drop(active);

        Ok(spawn_run(self.inner.clone(), run_id, false, run_options))
    }

    /// Continue the unfinished run found in the task journal. Recovery is
    /// driven by the last journal event; see design §3.1.
    pub async fn resume(&self) -> Result<(RunHandle, EventStream), EngineError> {
        self.inner.ensure_healthy()?;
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
        let run_options = current_run_options(&self.inner, &entries)?;
        self.inner.freeze_tools();
        *active = Some(run_id.clone());
        drop(active);
        Ok(spawn_run(self.inner.clone(), run_id, true, run_options))
    }

    /// Enqueue a host input while a run may still be in flight. The input is
    /// not executed now; it joins a per-task FIFO and runs (via continue_task
    /// semantics) once the current run reaches a terminal state. Returns the
    /// queue item id, usable with [`Engine::cancel_queued`].
    ///
    /// The queue is in-memory and volatile (v6 design §2): queued items are
    /// never journaled and do not survive a restart.
    pub fn enqueue_input(&self, input: TaskInput) -> Result<u64, EngineError> {
        self.enqueue_input_with_options(input, RunOptions::default())
    }

    pub fn enqueue_input_with_options(
        &self,
        input: TaskInput,
        options: RunOptions,
    ) -> Result<u64, EngineError> {
        let options = self.inner.resolve_run_options(&options)?;
        self.inner.enqueue_input(input, options)
    }

    /// Enqueue a plain-text goal. Convenience over [`Engine::enqueue_input`].
    pub fn enqueue(&self, goal: impl Into<String>) -> Result<u64, EngineError> {
        self.enqueue_input(TaskInput::text(goal))
    }

    /// Remove a not-yet-executed queued input by id. Returns true if it was
    /// still pending (false if already executed or unknown).
    pub fn cancel_queued(&self, id: u64) -> bool {
        lock(&self.inner.queue).cancel(id)
    }

    /// A snapshot of the pending input queue, head first. This is the single
    /// source of truth: every host sees the same queue because core owns it.
    pub fn queued(&self) -> Vec<QueuedInput> {
        lock(&self.inner.queue).snapshot()
    }

    /// Receive the next run the engine auto-started by draining the input
    /// queue after a previous run finished. Returns `None` when the engine is
    /// dropped. The host polls this to obtain the handle + event stream of a
    /// queued input that has begun executing.
    pub async fn next_run(&self) -> Option<(RunHandle, EventStream)> {
        let mut rx = self.auto_run_rx.lock().await;
        rx.recv().await
    }

    /// Non-blocking variant of [`Engine::next_run`].
    pub fn try_next_run(&self) -> Option<(RunHandle, EventStream)> {
        match self.auto_run_rx.try_lock() {
            Ok(mut rx) => rx.try_recv().ok(),
            Err(_) => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ControlMessage {
    Decision {
        call_id: String,
        decision: Decision,
    },
    Cancel,
    /// A user message injected into the running run to steer the next
    /// advancement step. See v6 design §3.
    Steer {
        text: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StartMode {
    Submit,
    Continue,
}

struct ControlInbox {
    rx: mpsc::UnboundedReceiver<ControlMessage>,
    decisions: HashMap<String, Decision>,
    /// Steering messages received from the host, in arrival order, waiting to
    /// be folded into the next advancement step's messages. Drained by
    /// `take_steers`. See v6 design §3.
    steers: VecDeque<String>,
    cancelled: bool,
    rx_open: bool,
}

struct ModelCall<'a> {
    model: &'a dyn ModelClient,
    messages: &'a [Message],
    tools: &'a [ToolSpec],
    options: &'a ResolvedRunOptions,
    timeout: Duration,
}

impl ControlInbox {
    fn new(rx: mpsc::UnboundedReceiver<ControlMessage>) -> Self {
        Self {
            rx,
            decisions: HashMap::new(),
            steers: VecDeque::new(),
            cancelled: false,
            rx_open: true,
        }
    }

    /// Consume all already-queued control messages. Returns true after the
    /// host requested cancellation. Steering and decisions seen along the way
    /// are buffered (not dropped) for later consumption.
    fn take_cancelled(&mut self) -> bool {
        while self.rx_open {
            match self.rx.try_recv() {
                Ok(msg) => self.absorb(Some(msg)),
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    self.rx_open = false;
                    break;
                }
            }
            if self.cancelled {
                break;
            }
        }
        self.cancelled
    }

    /// Drain buffered steering messages in arrival order. Callers fold these
    /// into the next advancement step as user messages.
    fn take_steers(&mut self) -> Vec<String> {
        self.steers.drain(..).collect()
    }

    /// After the run loop has ended, move every steer that is still buffered
    /// or still sitting in the control channel into the engine input queue, in
    /// arrival order. This closes the terminal-race window where a steer was
    /// accepted by the channel but has no next step to consume it (v6 design
    /// §3 洞4). Decisions/cancels seen here are irrelevant to a finished run.
    fn drain_remaining_steers(
        &mut self,
        queue: &Arc<Mutex<InputQueue>>,
        run_options: &ResolvedRunOptions,
    ) {
        while self.rx_open {
            match self.rx.try_recv() {
                Ok(msg) => self.absorb(Some(msg)),
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    self.rx_open = false;
                    break;
                }
            }
        }
        if self.steers.is_empty() {
            return;
        }
        let mut q = lock(queue);
        for text in self.steers.drain(..) {
            q.push(TaskInput::text(text), run_options.clone());
        }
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
                    self.absorb(msg);
                    if self.cancelled {
                        return DecisionWait::Cancelled;
                    }
                }
            }
        }
    }

    async fn wait_cancelled(&mut self) {
        while self.rx_open {
            let msg = self.rx.recv().await;
            let closed = msg.is_none();
            self.absorb(msg);
            if self.cancelled {
                return;
            }
            if closed {
                break;
            }
        }
        // With no control channel left there can be no cancellation. Keep the
        // select branch dormant so it cannot spin while the worker finishes.
        std::future::pending::<()>().await;
    }

    async fn chat(
        &mut self,
        call: ModelCall<'_>,
        observer: &mut dyn ModelUsageObserver,
    ) -> ChatOutcome {
        if self.take_cancelled() {
            return ChatOutcome::Cancelled;
        }

        let future = call
            .model
            .chat_with_usage(call.messages, call.tools, call.options, observer);
        tokio::pin!(future);
        let mut timer = Box::pin(tokio::time::sleep(call.timeout));
        loop {
            let rx_open = self.rx_open;
            tokio::select! {
                result = &mut future => {
                    return match result {
                        Ok(reply) => ChatOutcome::Reply(reply),
                        Err(err) => ChatOutcome::Failed(err),
                    };
                }
                _ = &mut timer => return ChatOutcome::Timeout,
                msg = self.rx.recv(), if rx_open => {
                    self.absorb(msg);
                    if self.cancelled {
                        return ChatOutcome::Cancelled;
                    }
                }
            }
        }
    }

    /// Streaming counterpart to `chat`. Races the streaming model call against
    /// the control channel and timeout exactly like `chat`, while the client
    /// pushes text deltas into `sink` as the stream arrives. On any stream
    /// failure the caller falls back to non-streaming `chat`.
    async fn chat_stream(
        &mut self,
        call: ModelCall<'_>,
        sink: &mut dyn DeltaSink,
        observer: &mut dyn ModelUsageObserver,
    ) -> ChatOutcome {
        if self.take_cancelled() {
            return ChatOutcome::Cancelled;
        }

        let future = call.model.chat_stream_with_usage(
            call.messages,
            call.tools,
            sink,
            call.options,
            observer,
        );
        tokio::pin!(future);
        let mut timer = Box::pin(tokio::time::sleep(call.timeout));
        loop {
            let rx_open = self.rx_open;
            tokio::select! {
                result = &mut future => {
                    return match result {
                        Ok(reply) => ChatOutcome::Reply(reply),
                        Err(err) => ChatOutcome::Failed(err),
                    };
                }
                _ = &mut timer => return ChatOutcome::Timeout,
                msg = self.rx.recv(), if rx_open => {
                    self.absorb(msg);
                    if self.cancelled {
                        return ChatOutcome::Cancelled;
                    }
                }
            }
        }
    }

    /// Fold one received control message into inbox state. `Cancel` sets the
    /// cancelled flag; `Decision` is buffered; `Steer` is queued for the next
    /// advancement step; a closed channel flips `rx_open`.
    fn absorb(&mut self, msg: Option<ControlMessage>) {
        match msg {
            Some(ControlMessage::Decision { call_id, decision }) => {
                self.decisions.insert(call_id, decision);
            }
            Some(ControlMessage::Cancel) => {
                self.cancelled = true;
            }
            Some(ControlMessage::Steer { text }) => {
                self.steers.push_back(text);
            }
            None => self.rx_open = false,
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
    Failed(ModelError),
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
    Failed(Failure),
    AlreadyTerminal(RunStatus),
}

/// A terminal run failure with the machine-readable cause the host needs.
struct Failure {
    message: String,
    reason: ErrorReason,
    retryable: bool,
    http_status: Option<u16>,
}

impl Failure {
    fn internal(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            reason: ErrorReason::Internal,
            retryable: false,
            http_status: None,
        }
    }

    fn timeout(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            reason: ErrorReason::Timeout,
            retryable: true,
            http_status: None,
        }
    }

    fn context_budget(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            reason: ErrorReason::ContextBudgetExceeded,
            retryable: false,
            http_status: None,
        }
    }

    fn from_model(err: ModelError) -> Self {
        let reason = err.reason();
        Self {
            message: err.to_string(),
            reason,
            retryable: reason.retryable(),
            http_status: err.http_status(),
        }
    }
}

#[derive(Clone)]
struct Batch {
    turn_id: u32,
    text: Option<String>,
    calls_empty: bool,
    pending: Vec<crate::model::ToolCall>,
}

#[derive(Clone)]
struct EventEmitter {
    inner: Arc<Mutex<EventEmitterInner>>,
}

struct EventEmitterInner {
    run_id: String,
    seq: u64,
    tx: mpsc::UnboundedSender<EventEnvelope>,
}

impl EventEmitter {
    fn new(run_id: String, tx: mpsc::UnboundedSender<EventEnvelope>) -> Self {
        Self {
            inner: Arc::new(Mutex::new(EventEmitterInner { run_id, seq: 0, tx })),
        }
    }

    fn emit(&self, event: Event) {
        let mut inner = lock(&self.inner);
        inner.seq += 1;
        let envelope = EventEnvelope {
            run_id: inner.run_id.clone(),
            seq: inner.seq,
            event,
        };
        // A disconnected host does not stop the run; it only misses events.
        let _ = inner.tx.send(envelope);
    }

    fn run_id(&self) -> String {
        lock(&self.inner).run_id.clone()
    }
}

struct AttemptRecorder<'a> {
    inner: &'a EngineInner,
    emitter: EventEmitter,
    snapshot: ModelUsageSnapshot,
}

struct AttemptSpec<'a> {
    run_id: &'a str,
    turn_id: Option<u32>,
    request_id: &'a str,
    attempt_index: u32,
    purpose: ModelRequestPurpose,
    model: Option<String>,
}

impl<'a> AttemptRecorder<'a> {
    fn start(
        inner: &'a EngineInner,
        emitter: EventEmitter,
        spec: AttemptSpec<'_>,
    ) -> Result<Self, EngineError> {
        let snapshot = ModelUsageSnapshot {
            run_id: spec.run_id.to_owned(),
            turn_id: spec.turn_id,
            request_id: spec.request_id.to_owned(),
            attempt_id: Uuid::new_v4().to_string(),
            attempt_index: spec.attempt_index,
            purpose: spec.purpose,
            model: spec.model,
            state: ModelAttemptState::InProgress,
            revision: 1,
            provider_usage_final: false,
            usage: ModelUsage::default(),
        };
        let recorder = Self {
            inner,
            emitter,
            snapshot,
        };
        recorder.persist_and_emit(&recorder.snapshot, false)?;
        Ok(recorder)
    }

    fn finish(&mut self, state: ModelAttemptState) -> Result<(), EngineError> {
        let mut next = self.snapshot.clone();
        next.state = state;
        next.revision = next
            .revision
            .checked_add(1)
            .ok_or_else(|| EngineError::Config("model usage revision overflow".into()))?;
        self.persist_and_emit(&next, false)?;
        self.snapshot = next;
        Ok(())
    }

    fn persist_and_emit(
        &self,
        snapshot: &ModelUsageSnapshot,
        restored: bool,
    ) -> Result<(), EngineError> {
        // Validate the post-append projection before committing provider data,
        // so maliciously large counters cannot enter the journal and overflow.
        let mut entries = self.inner.replay()?;
        let seq = entries.last().map(|entry| entry.seq + 1).unwrap_or(1);
        entries.push(Journaled {
            seq,
            event: TaskEvent::ModelUsageSnapshot {
                snapshot: snapshot.clone(),
            },
        });
        project_usage(&entries)?;
        self.inner.append(TaskEvent::ModelUsageSnapshot {
            snapshot: snapshot.clone(),
        })?;
        let entries = self.inner.replay()?;
        let (run_total, task_total) = totals_for_run(&entries, &snapshot.run_id)?;
        self.emitter.emit(Event::ModelUsage {
            turn_id: snapshot.turn_id,
            request_id: snapshot.request_id.clone(),
            attempt_id: snapshot.attempt_id.clone(),
            attempt_index: snapshot.attempt_index,
            purpose: snapshot.purpose,
            model: snapshot.model.clone(),
            state: snapshot.state,
            revision: snapshot.revision,
            provider_usage_final: snapshot.provider_usage_final,
            restored,
            usage: snapshot.usage.clone(),
            run_total: Box::new(run_total),
            task_total: Box::new(task_total),
        });
        Ok(())
    }
}

impl ModelUsageObserver for AttemptRecorder<'_> {
    fn on_usage(
        &mut self,
        usage: ModelUsage,
        provider_usage_final: bool,
    ) -> Result<(), ModelError> {
        if self.snapshot.usage == usage
            && self.snapshot.provider_usage_final == provider_usage_final
        {
            return Ok(());
        }
        let mut next = self.snapshot.clone();
        next.usage = usage;
        next.provider_usage_final = provider_usage_final;
        next.revision = next
            .revision
            .checked_add(1)
            .ok_or_else(|| ModelError::Protocol("model usage revision overflow".into()))?;
        self.persist_and_emit(&next, false).map_err(|err| {
            ModelError::Protocol(format!("model usage persistence failed: {err}"))
        })?;
        self.snapshot = next;
        Ok(())
    }
}

fn emit_restored_usage(
    inner: &EngineInner,
    emitter: &EventEmitter,
    run_id: &str,
) -> Result<(), EngineError> {
    let entries = inner.replay()?;
    let (run_total, task_total) = totals_for_run(&entries, run_id)?;
    for (_, snapshot) in latest_usage_snapshots(&entries)
        .into_iter()
        .filter(|(_, snapshot)| snapshot.run_id == run_id)
    {
        emitter.emit(Event::ModelUsage {
            turn_id: snapshot.turn_id,
            request_id: snapshot.request_id,
            attempt_id: snapshot.attempt_id,
            attempt_index: snapshot.attempt_index,
            purpose: snapshot.purpose,
            model: snapshot.model,
            state: snapshot.state,
            revision: snapshot.revision,
            provider_usage_final: snapshot.provider_usage_final,
            restored: true,
            usage: snapshot.usage,
            run_total: Box::new(run_total.clone()),
            task_total: Box::new(task_total.clone()),
        });
    }
    Ok(())
}

/// A `DeltaSink` that forwards each streamed text slice to the host as an
/// `Event::TextDelta`, and remembers whether any delta was emitted this turn
/// (so a later fallback knows to send a `StreamReset`).
struct EmitSink<'a> {
    emitter: &'a mut EventEmitter,
    emitted_any: bool,
}

impl<'a> EmitSink<'a> {
    fn new(emitter: &'a mut EventEmitter) -> Self {
        Self {
            emitter,
            emitted_any: false,
        }
    }
}

impl DeltaSink for EmitSink<'_> {
    fn on_text(&mut self, delta: &str) {
        if delta.is_empty() {
            return;
        }
        self.emitted_any = true;
        self.emitter.emit(Event::TextDelta {
            text: delta.to_owned(),
        });
    }
}

fn spawn_run(
    inner: Arc<EngineInner>,
    run_id: String,
    resume: bool,
    run_options: ResolvedRunOptions,
) -> (RunHandle, EventStream) {
    let (event_tx, event_rx) = mpsc::unbounded_channel();
    let (control_tx, control_rx) = mpsc::unbounded_channel();
    let status = Arc::new(Mutex::new(RunStatus::Running));
    let emitter = EventEmitter::new(run_id.clone(), event_tx);
    let handle = RunHandle {
        run_id: run_id.clone(),
        control: control_tx,
        status: status.clone(),
        inner: inner.clone(),
        run_options: run_options.clone(),
    };
    tokio::spawn(async move {
        run_task(
            inner,
            run_id,
            status,
            ControlInbox::new(control_rx),
            emitter,
            resume,
            run_options,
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
    run_options: ResolvedRunOptions,
) {
    let outcome = match run_loop(&inner, &mut inbox, &mut emitter, resume, &run_options).await {
        Ok(outcome) => outcome,
        Err(err) => LoopOutcome::Failed(Failure::internal(err.to_string())),
    };
    // Terminal race (v6 design §3 洞4): the run has stopped advancing, so any
    // steer still buffered in the inbox — or that arrived after the loop
    // exited but before the control channel closes — has no next step to join.
    // Downgrade each into a queue item so it is neither lost nor erroring.
    inbox.drain_remaining_steers(&inner.queue, &run_options);
    let terminal_persisted = finalize(inner.clone(), run_id, status, emitter, outcome).await;
    // The run has reached a terminal state and released the active slot.
    // Drain the next queued input, if any, as a follow-up run (v6 design §2).
    if terminal_persisted {
        let _ = drain_queue(&inner);
    }
}

/// After a run finishes, start the next queued input (if any) via continue_task
/// semantics and hand its `(RunHandle, EventStream)` to the host through the
/// engine's auto-run channel. One item is drained per terminal run; the next
/// drains when this follow-up run itself finishes, preserving FIFO order with
/// one active run at a time.
fn drain_queue(inner: &Arc<EngineInner>) -> Result<(), EngineError> {
    inner.ensure_healthy()?;
    let (id, input, run_options) = {
        let mut queue = lock(&inner.queue);
        match queue.pop_front() {
            Some(entry) => entry,
            None => return Ok(()),
        }
    };

    match start_queued_run(inner, input.clone(), run_options.clone()) {
        Ok(started) => {
            // If the host dropped the engine (receiver gone), stop draining —
            // there is no one to receive follow-up runs.
            let _ = inner.auto_run_tx.send(started);
            Ok(())
        }
        Err(err) => {
            // Do not silently lose a host input. A transient race (for
            // example, a host-started continue_task winning the active slot)
            // is retried when that run later finishes and drains the queue.
            // A permanently invalid item stays visible and cancellable.
            lock(&inner.queue).push_front(id, input, run_options);
            Err(err)
        }
    }
}

/// Start a queued input as a continuation run. Mirrors `start_run`'s Continue
/// branch but sources the goal from the queue instead of a host call.
fn start_queued_run(
    inner: &Arc<EngineInner>,
    input: TaskInput,
    run_options: ResolvedRunOptions,
) -> Result<(RunHandle, EventStream), EngineError> {
    if input.goal.trim().is_empty() {
        return Err(EngineError::InvalidGoal);
    }

    let mut active = lock(&inner.active_run);
    if let Some(run_id) = active.as_ref() {
        return Err(EngineError::RunAlreadyActive(run_id.clone()));
    }

    let entries = inner.replay()?;
    let view = TaskView::from_journal(&entries);
    if entries.is_empty() {
        return Err(EngineError::NoRun);
    }
    if !view.status.is_terminal() {
        return Err(EngineError::UnfinishedRun(
            latest_run_id(&entries).unwrap_or_default(),
        ));
    }
    hydrate(inner, &entries, &HashSet::new())?;

    let run_id = Uuid::new_v4().to_string();
    let run_number = entries
        .iter()
        .filter(|entry| matches!(&entry.event, TaskEvent::RunStarted { .. }))
        .count() as u32
        + 1;
    let images = inner.normalize_host_images(input.images)?;
    inner.freeze_tools();
    let mut taskline = lock(&inner.taskline);
    taskline.append(TaskEvent::RunStarted {
        run_id: run_id.clone(),
        goal: input.goal,
        images,
        run_number,
        run_options: Some(run_options.clone()),
    })?;
    drop(taskline);
    *active = Some(run_id.clone());
    drop(active);

    Ok(spawn_run(inner.clone(), run_id, false, run_options))
}

async fn run_loop(
    inner: &EngineInner,
    inbox: &mut ControlInbox,
    emitter: &mut EventEmitter,
    resume: bool,
    run_options: &ResolvedRunOptions,
) -> Result<LoopOutcome, EngineError> {
    let entries = inner.replay()?;
    let current_run_id = latest_run_id(&entries).unwrap_or_default();
    let view = TaskView::from_journal(&entries);
    if view.status != RunStatus::Running {
        return Ok(LoopOutcome::AlreadyTerminal(view.status));
    }
    if resume {
        emit_restored_usage(inner, emitter, &current_run_id)?;
    }

    let exempt = if resume {
        pending_call_keys(&entries)
    } else {
        HashSet::new()
    };
    let mut messages = render_working_view(inner, &entries, &exempt, 6)?;
    let mut turn_count = current_run_turns(&entries);
    let mut next_turn = max_turn_id(&entries).saturating_add(1);
    let mut open_turn = open_turn_id(&entries);
    let mut approved_tools = HashSet::new();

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
                    partial: None,
                })?;
                messages.push(Message::tool(call_id, "用户拒绝执行"));
                emitter.emit(Event::ActionResult {
                    call_id: call_id.to_owned(),
                    detail_ref: detail,
                    summary: "rejected".into(),
                    is_error: true,
                    error_reason: None,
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
                None => LoopOutcome::Failed(Failure::internal(
                    "model returned neither text nor tool calls",
                )),
            });
        }
        if !batch.pending.is_empty() {
            match execute_batch(
                inner,
                &batch,
                &mut messages,
                inbox,
                emitter,
                &mut approved_tools,
            )
            .await?
            {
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

        // Fold any steering messages the host injected into this run as user
        // messages for this advancement step, and journal each one. A Steered
        // event sits between two batches (right after TurnStarted, before this
        // turn's AssistantAction) so batch_end/hydrate see it as the next
        // step's user input, not as something inside the previous batch. See
        // v6 design §3.
        for steer in inbox.take_steers() {
            inner.append(TaskEvent::Steered {
                turn_id,
                text: steer.clone(),
            })?;
            messages.push(Message::user(steer));
        }

        let tool_specs = inner.tool_specs();
        messages = prepare_working_view(
            inner,
            emitter,
            &current_run_id,
            turn_id,
            &exempt,
            &tool_specs,
            run_options,
        )
        .await?;
        inner.ensure_healthy()?;
        if let Err(failure) = check_request_budget(inner, &messages, &tool_specs, run_options) {
            return Ok(LoopOutcome::Failed(failure));
        }
        let source_upto_seq = lock(&inner.taskline).next_seq().saturating_sub(1);
        let request_id = Uuid::new_v4().to_string();
        inner.append(TaskEvent::RequestSnapshot {
            run_id: current_run_id.clone(),
            turn_id,
            request_id: request_id.clone(),
            source_upto_seq,
            request_sha256: request_sha256(&messages, &tool_specs, run_options),
            messages: snapshot_messages(&messages),
            tools: tool_specs.clone(),
            run_options: run_options.clone(),
        })?;
        let reply = match advance(
            inner,
            inbox,
            emitter,
            AdvanceRequest {
                run_id: &current_run_id,
                turn_id,
                request_id: &request_id,
                messages: &messages,
                tool_specs: &tool_specs,
                run_options,
            },
        )
        .await?
        {
            ChatOutcome::Reply(reply) => reply,
            ChatOutcome::Cancelled => {
                return Ok(LoopOutcome::Cancelled { reason: None });
            }
            ChatOutcome::Timeout => {
                return Ok(LoopOutcome::Failed(Failure::timeout(
                    "model request timed out",
                )));
            }
            ChatOutcome::Failed(err) => {
                return Ok(LoopOutcome::Failed(Failure::from_model(err)));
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
                None => LoopOutcome::Failed(Failure::internal(
                    "model returned neither text nor tool calls",
                )),
            });
        }

        let batch = Batch {
            turn_id,
            text: reply.text,
            calls_empty: false,
            pending: calls,
        };
        match execute_batch(
            inner,
            &batch,
            &mut messages,
            inbox,
            emitter,
            &mut approved_tools,
        )
        .await?
        {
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

fn snapshot_messages(messages: &[Message]) -> Vec<Message> {
    messages
        .iter()
        .cloned()
        .map(|mut message| {
            if message.role == "tool" {
                message.content = vec![ContentBlock::Text(
                    "[tool payload omitted from request snapshot; see TaskMemo DetailRef]".into(),
                )];
            }
            for block in &mut message.content {
                if matches!(block, ContentBlock::Image(ImageSource::Url(url)) if url.starts_with("data:"))
                {
                    *block = ContentBlock::Text(
                        "[image payload omitted from request snapshot; see TaskMemo image DetailRef]"
                            .into(),
                    );
                }
            }
            message
        })
        .collect()
}

fn request_sha256(
    messages: &[Message],
    tools: &[ToolSpec],
    options: &ResolvedRunOptions,
) -> String {
    let payload = serde_json::to_vec(&(messages, tools, options)).unwrap_or_default();
    hex::encode(Sha256::digest(payload))
}

async fn prepare_working_view(
    inner: &EngineInner,
    emitter: &EventEmitter,
    run_id: &str,
    turn_id: u32,
    exempt: &HashSet<(u32, String)>,
    tools: &[ToolSpec],
    run_options: &ResolvedRunOptions,
) -> Result<Vec<Message>, EngineError> {
    let entries = inner.replay()?;
    let profile = &run_options.context_profile;
    let hard = u64::from(profile.effective_context_tokens - profile.reserved_output_tokens);
    let soft = (u64::from(profile.effective_context_tokens) * 70 / 100).min(hard);
    if estimate_journal_upper(&entries, inner, tools, profile.safety_margin_tokens) < soft {
        let messages = hydrate(inner, &entries, exempt)?;
        if check_request_budget(inner, &messages, tools, run_options).is_ok() {
            return Ok(messages);
        }
    }

    // Detail pages are already a bounded replacement for older raw results.
    // Avoid an optional model compaction request while paging when the recent
    // protocol can fit directly; this also keeps page offsets contiguous.
    if current_run_uses_detail_get(&entries) {
        for keep_turns in (1..=6).rev() {
            if let Some(messages) =
                fitting_working_view(inner, &entries, exempt, keep_turns, tools, run_options)?
            {
                return Ok(messages);
            }
        }
    }

    let plan = working_view_plan(&entries, 6);
    if let Some(range) = plan.older_range {
        let covered = latest_compaction(&entries, range.end)
            .map(|(_, covered, _)| covered.end)
            .unwrap_or(0);
        if covered < range.end {
            let candidates: Vec<_> = entries
                .iter()
                .filter(|entry| entry.seq >= range.start && entry.seq <= range.end)
                .filter(|entry| {
                    !matches!(
                        entry.event,
                        TaskEvent::RequestSnapshot { .. }
                            | TaskEvent::ModelUsageSnapshot { .. }
                            | TaskEvent::ContextCompacted { .. }
                            | TaskEvent::ContextCompactionFailed { .. }
                            | TaskEvent::ToolExecutionStarted { .. }
                    )
                })
                .cloned()
                .collect();
            let source = serde_json::to_string(&candidates)
                .map_err(|err| EngineError::Config(format!("working view serialization: {err}")))?;
            let summary_messages = vec![
                Message::system(
                    "Summarize the task history faithfully. Preserve goals, decisions, tool names, outcomes, identifiers, and unresolved constraints. Do not invent facts.",
                ),
                Message::user(source),
            ];
            let summary_result = if check_request_budget(inner, &summary_messages, &[], run_options)
                .is_err()
            {
                Err("summary source exceeds the frozen context budget".to_owned())
            } else {
                let request_id = Uuid::new_v4().to_string();
                let mut recorder = AttemptRecorder::start(
                    inner,
                    emitter.clone(),
                    AttemptSpec {
                        run_id,
                        turn_id: Some(turn_id),
                        request_id: &request_id,
                        attempt_index: 1,
                        purpose: ModelRequestPurpose::Compaction,
                        model: run_options.model.clone(),
                    },
                )?;
                let result = tokio::time::timeout(
                    inner.config.model_timeout,
                    inner
                        .model
                        .chat_with_usage(&summary_messages, &[], run_options, &mut recorder),
                )
                .await;
                let state = match &result {
                    Ok(Ok(_)) => ModelAttemptState::Succeeded,
                    Ok(Err(_)) => ModelAttemptState::Failed,
                    Err(_) => ModelAttemptState::TimedOut,
                };
                recorder.finish(state)?;
                match result {
                    Ok(Ok(reply)) => reply
                        .text
                        .filter(|text| !text.trim().is_empty())
                        .ok_or_else(|| "summary model returned no text".to_owned()),
                    Ok(Err(err)) => Err(err.to_string()),
                    Err(_) => Err("summary request timed out".to_owned()),
                }
            };
            match summary_result {
                Ok(summary) => {
                    inner.append(TaskEvent::ContextCompacted {
                        version: 1,
                        compaction_id: Uuid::new_v4().to_string(),
                        for_run_id: run_id.to_owned(),
                        covered_seq: range,
                        summary,
                        source_detail_refs: detail_refs_in_range(&entries, range),
                        estimator_id: run_options.context_profile.estimator_id.clone(),
                        summary_generation: 1,
                    })?;
                }
                Err(reason) => {
                    inner.append(TaskEvent::ContextCompactionFailed {
                        for_run_id: run_id.to_owned(),
                        candidate_seq: range,
                        reason,
                        fallback: "reduced_recent_turns".into(),
                    })?;
                }
            }
        }
    }

    let entries = inner.replay()?;
    for keep_turns in (1..=6).rev() {
        if let Some(messages) =
            fitting_working_view(inner, &entries, exempt, keep_turns, tools, run_options)?
        {
            return Ok(messages);
        }
    }
    render_working_view(inner, &entries, exempt, 1)
}

fn current_run_uses_detail_get(entries: &[Journaled]) -> bool {
    let run_start = entries
        .iter()
        .rposition(|entry| matches!(entry.event, TaskEvent::RunStarted { .. }))
        .unwrap_or(0);
    entries[run_start..].iter().any(|entry| {
        matches!(
            &entry.event,
            TaskEvent::AssistantAction { tool_calls, .. }
                if tool_calls.iter().any(|call| call.name == DETAIL_GET_TOOL)
        )
    })
}

fn fitting_working_view(
    inner: &EngineInner,
    entries: &[Journaled],
    exempt: &HashSet<(u32, String)>,
    keep_turns: usize,
    tools: &[ToolSpec],
    run_options: &ResolvedRunOptions,
) -> Result<Option<Vec<Message>>, EngineError> {
    if let Some(messages) =
        fitting_working_view_variant(inner, entries, exempt, keep_turns, tools, run_options, true)?
    {
        return Ok(Some(messages));
    }

    // A persisted summary covers optional older history. Recent complete turns
    // rank ahead of it, so omit the summary before dropping another turn.
    fitting_working_view_variant(
        inner,
        entries,
        exempt,
        keep_turns,
        tools,
        run_options,
        false,
    )
}

fn fitting_working_view_variant(
    inner: &EngineInner,
    entries: &[Journaled],
    exempt: &HashSet<(u32, String)>,
    keep_turns: usize,
    tools: &[ToolSpec],
    run_options: &ResolvedRunOptions,
    include_summary: bool,
) -> Result<Option<Vec<Message>>, EngineError> {
    let full = render_working_view_with_detail_preview(
        inner,
        entries,
        exempt,
        keep_turns,
        MAX_INLINE_BYTES,
        include_summary,
    )?;
    if check_request_budget(inner, &full, tools, run_options).is_ok() {
        return Ok(Some(full));
    }

    // Preserve complete tool-call batches and shrink only their DetailBook
    // previews. A zero-byte preview still carries the durable detail ref.
    let minimal = render_working_view_with_detail_preview(
        inner,
        entries,
        exempt,
        keep_turns,
        0,
        include_summary,
    )?;
    if check_request_budget(inner, &minimal, tools, run_options).is_err() {
        return Ok(None);
    }

    let mut best = minimal;
    let mut low = 0usize;
    let mut high = MAX_INLINE_BYTES;
    while low < high {
        let candidate_limit = low + (high - low).div_ceil(2);
        let candidate = render_working_view_with_detail_preview(
            inner,
            entries,
            exempt,
            keep_turns,
            candidate_limit,
            include_summary,
        )?;
        if check_request_budget(inner, &candidate, tools, run_options).is_ok() {
            low = candidate_limit;
            best = candidate;
        } else {
            high = candidate_limit - 1;
        }
    }
    Ok(Some(best))
}

fn estimate_journal_upper(
    entries: &[Journaled],
    inner: &EngineInner,
    tools: &[ToolSpec],
    safety: u32,
) -> u64 {
    let mut bytes = serde_json::to_vec(entries).map_or(u64::MAX / 2, |value| value.len() as u64);
    bytes = bytes
        .saturating_add(serde_json::to_vec(tools).map_or(u64::MAX / 2, |value| value.len() as u64));
    bytes = bytes.saturating_add(inner.config.system_prompt.len() as u64);
    for entry in entries {
        match &entry.event {
            TaskEvent::ToolResulted { detail, .. } => {
                bytes = bytes.saturating_add(detail.bytes.min(MAX_INLINE_BYTES as u64));
            }
            TaskEvent::RunStarted { images, .. } => {
                bytes = bytes.saturating_add(images.len() as u64 * 4_096);
            }
            _ => {}
        }
    }
    bytes
        .saturating_add(bytes / 10)
        .saturating_add(u64::from(safety))
}

struct WorkingViewPlan {
    selected: Vec<Journaled>,
    older_range: Option<SeqRange>,
}

fn working_view_plan(entries: &[Journaled], keep_turns: usize) -> WorkingViewPlan {
    let mut turn_indexes: Vec<_> = entries
        .iter()
        .enumerate()
        .filter_map(|(index, entry)| {
            matches!(entry.event, TaskEvent::TurnStarted { .. }).then_some(index)
        })
        .collect();

    // The latest TurnStarted has no AssistantAction yet while its request is
    // being prepared. It is mandatory context, not one of the completed turns
    // governed by keep_turns.
    if turn_indexes.last().is_some_and(|turn_index| {
        !entries[*turn_index + 1..].iter().any(|entry| {
            matches!(
                entry.event,
                TaskEvent::AssistantAction { .. } | TaskEvent::RunFinished { .. }
            )
        })
    }) {
        turn_indexes.pop();
    }
    if turn_indexes.len() <= keep_turns {
        return WorkingViewPlan {
            selected: entries.to_vec(),
            older_range: None,
        };
    }
    let cutoff = turn_indexes[turn_indexes.len() - keep_turns];
    let current_run_start = entries[..cutoff]
        .iter()
        .rposition(|entry| matches!(entry.event, TaskEvent::RunStarted { .. }));
    let mut selected = Vec::new();
    if let Some(index) = current_run_start {
        selected.push(entries[index].clone());
    }
    selected.extend_from_slice(&entries[cutoff..]);
    WorkingViewPlan {
        selected,
        older_range: Some(SeqRange {
            start: entries.first().map(|entry| entry.seq).unwrap_or(1),
            end: entries[cutoff].seq.saturating_sub(1),
        }),
    }
}

fn render_working_view(
    inner: &EngineInner,
    entries: &[Journaled],
    exempt: &HashSet<(u32, String)>,
    keep_turns: usize,
) -> Result<Vec<Message>, EngineError> {
    render_working_view_with_detail_preview(
        inner,
        entries,
        exempt,
        keep_turns,
        MAX_INLINE_BYTES,
        true,
    )
}

fn render_working_view_with_detail_preview(
    inner: &EngineInner,
    entries: &[Journaled],
    exempt: &HashSet<(u32, String)>,
    keep_turns: usize,
    detail_preview_bytes: usize,
    include_summary: bool,
) -> Result<Vec<Message>, EngineError> {
    let plan = working_view_plan(entries, keep_turns);
    let summary = include_summary
        .then_some(plan.older_range)
        .flatten()
        .and_then(|range| latest_compaction(entries, range.end))
        .map(|(_, _, summary)| summary.to_owned());
    let mut messages =
        hydrate_with_detail_preview(inner, &plan.selected, exempt, detail_preview_bytes)?;
    if let Some(summary) = summary {
        let position = usize::from(
            messages
                .first()
                .is_some_and(|message| message.role == "system"),
        );
        messages.insert(
            position,
            Message::system(format!("Earlier task history summary:\n{summary}")),
        );
    }
    Ok(messages)
}

fn latest_compaction(entries: &[Journaled], max_end: u64) -> Option<(u64, SeqRange, &str)> {
    entries
        .iter()
        .filter_map(|entry| match &entry.event {
            TaskEvent::ContextCompacted {
                version: 1,
                covered_seq,
                summary,
                ..
            } if covered_seq.start <= covered_seq.end && covered_seq.end <= max_end => {
                Some((entry.seq, *covered_seq, summary.as_str()))
            }
            _ => None,
        })
        .max_by_key(|(journal_seq, covered, _)| (covered.end, *journal_seq))
}

fn detail_refs_in_range(entries: &[Journaled], range: SeqRange) -> Vec<DetailRef> {
    let mut seen = HashSet::new();
    let mut refs = Vec::new();
    for entry in entries
        .iter()
        .filter(|entry| entry.seq >= range.start && entry.seq <= range.end)
    {
        match &entry.event {
            TaskEvent::ToolResulted { detail, .. } => {
                if seen.insert(detail.key.clone()) {
                    refs.push(detail.clone());
                }
            }
            TaskEvent::RunStarted { images, .. } => {
                for image in images {
                    if let ImageSource::Blob { detail, .. } = image {
                        if seen.insert(detail.key.clone()) {
                            refs.push(detail.clone());
                        }
                    }
                }
            }
            _ => {}
        }
    }
    refs
}

fn check_request_budget(
    inner: &EngineInner,
    messages: &[Message],
    tools: &[ToolSpec],
    run_options: &ResolvedRunOptions,
) -> Result<(), Failure> {
    let profile = &run_options.context_profile;
    let estimate = inner
        .model
        .estimate_request(messages, tools, run_options)
        .map_err(Failure::from_model)?;
    let hard = u64::from(profile.effective_context_tokens - profile.reserved_output_tokens);
    let upper = estimate
        .estimated_tokens
        .saturating_add(estimate.uncertainty_tokens)
        .saturating_add(u64::from(profile.safety_margin_tokens));
    if upper > hard {
        let breakdown = request_budget_breakdown(messages, tools);
        return Err(Failure::context_budget(format!(
            "request estimate {upper} exceeds hard input budget {hard} (estimator={}; {breakdown})",
            profile.estimator_id,
        )));
    }
    Ok(())
}

fn request_budget_breakdown(messages: &[Message], tools: &[ToolSpec]) -> String {
    let mut bytes = [0u64; 5];
    let mut counts = [0u64; 5];
    for message in messages {
        let index = match message.role.as_str() {
            "system" => 0,
            "user" => 1,
            "assistant" => 2,
            "tool" => 3,
            _ => 4,
        };
        counts[index] += 1;
        bytes[index] = bytes[index].saturating_add(
            serde_json::to_vec(message).map_or(u64::MAX / 2, |value| value.len() as u64),
        );
    }
    let tool_schema_bytes =
        serde_json::to_vec(tools).map_or(u64::MAX / 2, |value| value.len() as u64);
    format!(
        "message_bytes={{system:{},user:{},assistant:{},tool:{},other:{}}}; message_counts={{system:{},user:{},assistant:{},tool:{},other:{}}}; tool_schema_bytes={tool_schema_bytes}; tool_count={}",
        bytes[0],
        bytes[1],
        bytes[2],
        bytes[3],
        bytes[4],
        counts[0],
        counts[1],
        counts[2],
        counts[3],
        counts[4],
        tools.len()
    )
}

/// Run one model advancement step, preferring the streaming path when the
/// client supports it. On a stream failure the engine discards any deltas it
/// already showed (emitting `StreamReset`) and retries non-streaming, so the
/// host never keeps a half-streamed answer alongside the retried whole text.
/// Cancellation and timeout are returned as-is (no fallback): cancel is the
/// host's intent, and a timed-out stream would only time out again.
struct AdvanceRequest<'a> {
    run_id: &'a str,
    turn_id: u32,
    request_id: &'a str,
    messages: &'a [Message],
    tool_specs: &'a [ToolSpec],
    run_options: &'a ResolvedRunOptions,
}

async fn advance(
    inner: &EngineInner,
    inbox: &mut ControlInbox,
    emitter: &mut EventEmitter,
    request: AdvanceRequest<'_>,
) -> Result<ChatOutcome, EngineError> {
    if inbox.take_cancelled() {
        return Ok(ChatOutcome::Cancelled);
    }
    let mut next_attempt_index = 1;
    if inner.model.supports_streaming() {
        let emitted_any;
        let stream_outcome = {
            let mut recorder = AttemptRecorder::start(
                inner,
                emitter.clone(),
                AttemptSpec {
                    run_id: request.run_id,
                    turn_id: Some(request.turn_id),
                    request_id: request.request_id,
                    attempt_index: next_attempt_index,
                    purpose: ModelRequestPurpose::Advance,
                    model: request.run_options.model.clone(),
                },
            )?;
            next_attempt_index += 1;
            let mut sink = EmitSink::new(emitter);
            let outcome = inbox
                .chat_stream(
                    ModelCall {
                        model: inner.model.as_ref(),
                        messages: request.messages,
                        tools: request.tool_specs,
                        options: request.run_options,
                        timeout: inner.config.model_timeout,
                    },
                    &mut sink,
                    &mut recorder,
                )
                .await;
            emitted_any = sink.emitted_any;
            recorder.finish(attempt_state(&outcome))?;
            outcome
        };
        match stream_outcome {
            ChatOutcome::Reply(reply) => return Ok(ChatOutcome::Reply(reply)),
            ChatOutcome::Cancelled => return Ok(ChatOutcome::Cancelled),
            ChatOutcome::Timeout => return Ok(ChatOutcome::Timeout),
            ChatOutcome::Failed(err) if !err.allows_stream_fallback() => {
                return Ok(ChatOutcome::Failed(err));
            }
            ChatOutcome::Failed(_) => {
                // Fall through to the non-streaming retry below. Discard any
                // deltas already shown for this turn first.
                if emitted_any {
                    emitter.emit(Event::StreamReset);
                }
            }
        }
    }

    if inbox.take_cancelled() {
        return Ok(ChatOutcome::Cancelled);
    }
    let mut recorder = AttemptRecorder::start(
        inner,
        emitter.clone(),
        AttemptSpec {
            run_id: request.run_id,
            turn_id: Some(request.turn_id),
            request_id: request.request_id,
            attempt_index: next_attempt_index,
            purpose: ModelRequestPurpose::Advance,
            model: request.run_options.model.clone(),
        },
    )?;
    let outcome = inbox
        .chat(
            ModelCall {
                model: inner.model.as_ref(),
                messages: request.messages,
                tools: request.tool_specs,
                options: request.run_options,
                timeout: inner.config.model_timeout,
            },
            &mut recorder,
        )
        .await;
    recorder.finish(attempt_state(&outcome))?;
    Ok(outcome)
}

fn attempt_state(outcome: &ChatOutcome) -> ModelAttemptState {
    match outcome {
        ChatOutcome::Reply(_) => ModelAttemptState::Succeeded,
        ChatOutcome::Failed(_) => ModelAttemptState::Failed,
        ChatOutcome::Cancelled => ModelAttemptState::Cancelled,
        ChatOutcome::Timeout => ModelAttemptState::TimedOut,
    }
}

async fn execute_batch(
    inner: &EngineInner,
    batch: &Batch,
    messages: &mut Vec<Message>,
    inbox: &mut ControlInbox,
    emitter: &mut EventEmitter,
    approved_tools: &mut HashSet<String>,
) -> Result<BatchOutcome, EngineError> {
    let entries = inner.replay()?;
    let detail_get_calls = assistant_tool_call_count(&entries, batch.turn_id, DETAIL_GET_TOOL).max(
        batch
            .pending
            .iter()
            .filter(|call| call.name == DETAIL_GET_TOOL)
            .count(),
    );
    for call in &batch.pending {
        inner.ensure_healthy()?;
        if inbox.take_cancelled() {
            return Ok(BatchOutcome::Cancelled);
        }

        emitter.emit(Event::ActionRequest {
            call_id: call.call_id.clone(),
            tool: call.name.clone(),
            args: call.args.clone(),
        });

        let started = started_operation(&inner.replay()?, batch.turn_id, &call.call_id);

        if call.name == DETAIL_GET_TOOL {
            if started.is_none() {
                inner.append(TaskEvent::ToolExecutionStarted {
                    turn_id: batch.turn_id,
                    call_id: call.call_id.clone(),
                    operation_id: Uuid::new_v4().to_string(),
                    effect: crate::tools::ToolEffect::ReadOnly,
                    idempotent: true,
                })?;
            }
            // A parallel page batch can exceed the fixed request overhead even
            // at one byte per page. Keep every tool result protocol-valid and
            // compact so the model can retry the reads sequentially.
            let output = if detail_get_calls > 1 {
                parallel_detail_get_error()
            } else {
                execute_detail_get_for_call(
                    inner,
                    &emitter.run_id(),
                    Some(&call.call_id),
                    &call.args,
                )
            };
            record_tool_output(inner, batch, call, output, messages, emitter)?;
            continue;
        }

        let Some(tool_ref) = inner.tool(&call.name) else {
            if let Some(started) = &started {
                record_outcome_unknown(inner, batch, call, started, messages, emitter)?;
                continue;
            }
            record_tool_output(
                inner,
                batch,
                call,
                ToolOutput::error(
                    DetailKind::ToolError,
                    format!("unknown tool `{}`", call.name),
                ),
                messages,
                emitter,
            )?;
            continue;
        };
        let effect = tool_ref.effect();
        let execution = tool_ref.execution();
        let retry_allowed = started.as_ref().is_none_or(|started| {
            (started.effect == crate::tools::ToolEffect::ReadOnly
                && effect == crate::tools::ToolEffect::ReadOnly)
                || (started.idempotent && tool_ref.spec().idempotent)
        });
        if !retry_allowed {
            record_outcome_unknown(
                inner,
                batch,
                call,
                started
                    .as_ref()
                    .expect("retry check requires started operation"),
                messages,
                emitter,
            )?;
            continue;
        }

        let plan = approval_plan(
            inner.policy.evaluate(ToolPolicyRequest {
                tool: &call.name,
                effect,
                execution,
                arguments: &call.args,
            }),
            &call.name,
            approved_tools,
        );

        match plan {
            ApprovalPlan::Reject(reason) => {
                if let Some(started) = &started {
                    record_outcome_unknown(inner, batch, call, started, messages, emitter)?;
                } else {
                    record_rejection(inner, batch, call, reason, messages, emitter)?;
                }
                continue;
            }
            ApprovalPlan::Ask { remember } => {
                emitter.emit(Event::NeedConfirm {
                    call_id: call.call_id.clone(),
                    tool: call.name.clone(),
                    args: call.args.clone(),
                });
                let decision = match inbox
                    .wait_decision(&call.call_id, inner.config.decision_timeout)
                    .await
                {
                    DecisionWait::Decision(decision) => decision,
                    DecisionWait::Timeout => {
                        return Ok(BatchOutcome::Interrupted("confirmation timeout".into()));
                    }
                    DecisionWait::Cancelled => return Ok(BatchOutcome::Cancelled),
                    DecisionWait::Interrupted(reason) => {
                        return Ok(BatchOutcome::Interrupted(reason));
                    }
                };

                inner.append(TaskEvent::ConfirmationDecision {
                    turn_id: batch.turn_id,
                    call_id: call.call_id.clone(),
                    decision,
                })?;
                if decision == Decision::Reject {
                    if let Some(started) = &started {
                        record_outcome_unknown(inner, batch, call, started, messages, emitter)?;
                    } else {
                        record_rejection(
                            inner,
                            batch,
                            call,
                            "user rejected".into(),
                            messages,
                            emitter,
                        )?;
                    }
                    continue;
                }
                if remember {
                    approved_tools.insert(call.name.clone());
                }
            }
            ApprovalPlan::Run => {}
        }

        let operation_id = match &started {
            Some(started) => started.operation_id.clone(),
            None => {
                let operation_id = Uuid::new_v4().to_string();
                inner.append(TaskEvent::ToolExecutionStarted {
                    turn_id: batch.turn_id,
                    call_id: call.call_id.clone(),
                    operation_id: operation_id.clone(),
                    effect,
                    idempotent: tool_ref.spec().idempotent,
                })?;
                operation_id
            }
        };

        let mut output = match execution {
            ToolExecution::InProcess => tokio::select! {
                output = execute_in_process_tool(inner, &call.name, call.args.clone()) => output,
                _ = inbox.wait_cancelled() => return Ok(BatchOutcome::Cancelled),
            },
            ToolExecution::Host => tokio::select! {
                output = execute_host_tool(
                    inner,
                    &call.name,
                    call.args.clone(),
                    ToolCallContext {
                        run_id: emitter.run_id(),
                        call_id: call.call_id.clone(),
                        operation_id: operation_id.clone(),
                    },
                ) => output,
                _ = inbox.wait_cancelled() => return Ok(BatchOutcome::Cancelled),
            },
        };
        if effect == crate::tools::ToolEffect::SideEffect
            && output.error_reason == Some(ErrorReason::Timeout)
        {
            output = ToolOutput::error(
                DetailKind::ToolError,
                format!("outcome_unknown: operation {operation_id} timed out after dispatch"),
            )
            .with_error_reason(ErrorReason::OutcomeUnknown);
        }
        record_tool_output(inner, batch, call, output, messages, emitter)?;

        // A cancellation may have arrived while the tool was executing. The
        // result above is journaled first, so a restart sees the completed
        // action rather than replaying it.
        if inbox.take_cancelled() {
            return Ok(BatchOutcome::Cancelled);
        }
    }

    Ok(BatchOutcome::Continue)
}

fn detail_get_spec() -> ToolSpec {
    ToolSpec {
        name: DETAIL_GET_TOOL.into(),
        description:
            "Read DetailBook; one call/turn; limit<=49152; 25% cap; exhaustion non-retryable."
                .into(),
        parameters: serde_json::json!({
            "type": "object",
            "required": ["key", "offset", "limit"],
            "properties": {
                "key": {"type": "string"},
                "offset": {"type": "integer"},
                "limit": {"type": "integer"}
            }
        }),
        idempotent: true,
    }
}

fn parallel_detail_get_error() -> ToolOutput {
    let mut output = ToolOutput::error(
        DetailKind::ToolError,
        r#"{"error":"parallel_detail_get","next":"request one detail_get"}"#,
    );
    output.summary =
        "parallel detail_get batch rejected; request one detail_get call per turn".into();
    output
}

#[cfg(test)]
fn execute_detail_get(inner: &EngineInner, run_id: &str, args: &Value) -> ToolOutput {
    execute_detail_get_for_call(inner, run_id, None, args)
}

fn execute_detail_get_for_call(
    inner: &EngineInner,
    run_id: &str,
    projection: Option<&str>,
    args: &Value,
) -> ToolOutput {
    let Some(key) = args.get("key").and_then(Value::as_str) else {
        return ToolOutput::error(DetailKind::ToolError, "detail_get requires string key");
    };
    let Some(offset) = args.get("offset").and_then(Value::as_u64) else {
        return ToolOutput::error(DetailKind::ToolError, "detail_get requires u64 offset");
    };
    let Some(limit) = args.get("limit").and_then(Value::as_u64) else {
        return ToolOutput::error(DetailKind::ToolError, "detail_get requires positive limit");
    };
    if limit == 0 {
        return ToolOutput::error(DetailKind::ToolError, "detail_get limit must be > 0");
    }
    let entries = match inner.replay() {
        Ok(entries) => entries,
        Err(err) => return ToolOutput::error(DetailKind::ToolError, err.to_string()),
    };
    let source_detail = entries.iter().find_map(|entry| match &entry.event {
        TaskEvent::ToolResulted { detail, .. } if detail.key == key => Some(detail.clone()),
        TaskEvent::RunStarted { images, .. } => images.iter().find_map(|image| match image {
            ImageSource::Blob { detail, .. } if detail.key == key => Some(detail.clone()),
            _ => None,
        }),
        TaskEvent::ContextCompacted {
            source_detail_refs, ..
        } => source_detail_refs
            .iter()
            .find(|detail| detail.key == key)
            .cloned(),
        _ => None,
    });
    let Some(source_detail) = source_detail else {
        return ToolOutput::error(
            DetailKind::ToolError,
            "detail_get key is not authorized by this TaskMemo",
        );
    };
    let options = match current_run_options(inner, &entries) {
        Ok(options) => options,
        Err(err) => return ToolOutput::error(DetailKind::ToolError, err.to_string()),
    };
    let hard = u64::from(
        options.context_profile.effective_context_tokens
            - options.context_profile.reserved_output_tokens,
    );
    let page_budget = hard / 4;
    let used_before = *lock(&inner.detail_page_in)
        .entry(run_id.to_owned())
        .or_default();
    let remaining = page_budget.saturating_sub(used_before);
    if remaining == 0 {
        let content = serde_json::json!({
            "error": "context_budget_exceeded",
            "retryable": false,
            "remaining_bytes": 0,
            "guidance": "Use the available preview/result; do not retry detail_get in this run."
        });
        return ToolOutput::error(DetailKind::ToolError, content.to_string())
            .with_error_reason(ErrorReason::ContextBudgetExceeded);
    }
    let requested_limit = limit.min(48 * 1024).min(remaining) as usize;
    let (available, total) =
        match lock(&inner.detailbook).get_slice_verified(key, offset, requested_limit) {
            Ok(result) => result,
            Err(err) => return ToolOutput::error(DetailKind::ToolError, err.to_string()),
        };
    let applied_bytes = match projection {
        Some(call_id) => match fitting_detail_page_bytes(
            inner,
            &entries,
            call_id,
            &source_detail,
            offset,
            limit,
            &available,
            total,
            page_budget,
            used_before,
            &options,
        ) {
            Ok(Some(bytes)) => bytes,
            Ok(None) => {
                let content = serde_json::json!({
                    "error": "context_budget_exceeded",
                    "retryable": false,
                    "remaining_bytes": remaining,
                    "available_page_bytes": 0,
                    "guidance": "No detail page fits the minimal legal request; use the available preview/result and do not retry detail_get in this run."
                });
                return ToolOutput::error(DetailKind::ToolError, content.to_string())
                    .with_error_reason(ErrorReason::ContextBudgetExceeded);
            }
            Err(err) => return ToolOutput::error(DetailKind::ToolError, err.to_string()),
        },
        None => available.len(),
    };
    let slice = &available[..applied_bytes];
    let mut usage = lock(&inner.detail_page_in);
    let used = usage.entry(run_id.to_owned()).or_default();
    *used = used.saturating_add(slice.len() as u64);
    let remaining_budget_bytes = page_budget.saturating_sub(*used);
    drop(usage);
    let content = detail_page_content(
        &source_detail,
        key,
        offset,
        limit,
        slice,
        total,
        remaining_budget_bytes,
    );
    ToolOutput::success(
        DetailKind::Generic,
        content,
        format!("read {} detail bytes", slice.len()),
    )
}

#[allow(clippy::too_many_arguments)]
fn fitting_detail_page_bytes(
    inner: &EngineInner,
    entries: &[Journaled],
    call_id: &str,
    source_detail: &DetailRef,
    offset: u64,
    limit: u64,
    available: &[u8],
    total: u64,
    page_budget: u64,
    used_before: u64,
    run_options: &ResolvedRunOptions,
) -> Result<Option<usize>, EngineError> {
    // The cumulative page-in cap protects the run as a whole. This second
    // bound accounts for the serialized page plus the actual fixed tool/schema
    // overhead of the next request, so callers never have to guess a safe limit.
    let fits = |bytes: usize| -> Result<bool, EngineError> {
        let content = detail_page_content(
            source_detail,
            &source_detail.key,
            offset,
            limit,
            &available[..bytes],
            total,
            page_budget.saturating_sub(used_before.saturating_add(bytes as u64)),
        );
        projected_detail_page_fits(inner, entries, call_id, &content, run_options)
    };

    if fits(available.len())? {
        return Ok(Some(available.len()));
    }
    if available.is_empty() {
        return Ok(None);
    }
    if !fits(1)? {
        return Ok(None);
    }

    let mut low = 1usize;
    let mut high = available.len() - 1;
    while low < high {
        let candidate = low + (high - low).div_ceil(2);
        if fits(candidate)? {
            low = candidate;
        } else {
            high = candidate - 1;
        }
    }
    Ok(Some(low))
}

fn projected_detail_page_fits(
    inner: &EngineInner,
    entries: &[Journaled],
    call_id: &str,
    content: &[u8],
    run_options: &ResolvedRunOptions,
) -> Result<bool, EngineError> {
    let exempt = pending_call_keys(entries);
    let tools = inner.tool_specs();
    let page = String::from_utf8_lossy(content).into_owned();
    for keep_turns in (1..=6).rev() {
        for include_summary in [true, false] {
            let mut messages = render_working_view_with_detail_preview(
                inner,
                entries,
                &exempt,
                keep_turns,
                0,
                include_summary,
            )?;
            messages.push(Message::tool(call_id, page.clone()));
            if check_request_budget(inner, &messages, &tools, run_options).is_ok() {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

fn detail_page_content(
    source_detail: &DetailRef,
    key: &str,
    offset: u64,
    limit: u64,
    slice: &[u8],
    total: u64,
    remaining_budget_bytes: u64,
) -> Vec<u8> {
    let end = offset.saturating_add(slice.len() as u64).min(total);
    let partial = end < total;
    let mut result = serde_json::json!({
        "detail_ref": source_detail,
        "key": key,
        "offset": offset,
        "limit": limit,
        "applied_limit": slice.len(),
        "next_offset": end,
        "eof": !partial,
        "partial": partial,
        "budget_limited": partial && (slice.len() as u64) < limit,
        "total_bytes": total,
        "applied_bytes": slice.len(),
        "remaining_budget_bytes": remaining_budget_bytes
    });
    if let Ok(text) = std::str::from_utf8(slice) {
        result["encoding"] = Value::String("utf8".into());
        result["text"] = Value::String(text.into());
    } else {
        result["encoding"] = Value::String("base64".into());
        result["data"] = Value::String(STANDARD.encode(slice));
    }
    serde_json::to_vec(&result).unwrap_or_default()
}

enum ApprovalPlan {
    Run,
    Ask { remember: bool },
    Reject(String),
}

fn approval_plan(
    decision: PolicyDecision,
    tool_name: &str,
    approved_tools: &HashSet<String>,
) -> ApprovalPlan {
    match decision {
        PolicyDecision::Allow => ApprovalPlan::Run,
        PolicyDecision::Deny { reason } => ApprovalPlan::Reject(reason),
        PolicyDecision::Confirm { remember } if remember && approved_tools.contains(tool_name) => {
            ApprovalPlan::Run
        }
        PolicyDecision::Confirm { remember } => ApprovalPlan::Ask { remember },
    }
}

fn record_rejection(
    inner: &EngineInner,
    batch: &Batch,
    call: &crate::model::ToolCall,
    reason: String,
    messages: &mut Vec<Message>,
    emitter: &mut EventEmitter,
) -> Result<(), EngineError> {
    let mut output = ToolOutput::error(DetailKind::Rejected, reason);
    // A rejection is a user decision, not a tool failure: no ErrorReason applies.
    output.error_reason = None;
    record_tool_output(inner, batch, call, output, messages, emitter)
}

#[derive(Clone)]
struct StartedOperation {
    operation_id: String,
    effect: crate::tools::ToolEffect,
    idempotent: bool,
}

fn started_operation(
    entries: &[Journaled],
    turn_id: u32,
    call_id: &str,
) -> Option<StartedOperation> {
    entries.iter().rev().find_map(|entry| match &entry.event {
        TaskEvent::ToolExecutionStarted {
            turn_id: event_turn,
            call_id: event_call,
            operation_id,
            effect,
            idempotent,
        } if *event_turn == turn_id && event_call == call_id => Some(StartedOperation {
            operation_id: operation_id.clone(),
            effect: *effect,
            idempotent: *idempotent,
        }),
        _ => None,
    })
}

fn record_outcome_unknown(
    inner: &EngineInner,
    batch: &Batch,
    call: &crate::model::ToolCall,
    started: &StartedOperation,
    messages: &mut Vec<Message>,
    emitter: &mut EventEmitter,
) -> Result<(), EngineError> {
    record_tool_output(
        inner,
        batch,
        call,
        ToolOutput::error(
            DetailKind::ToolError,
            format!(
                "outcome_unknown: operation {} may have executed; automatic replay is unsafe",
                started.operation_id
            ),
        )
        .with_error_reason(ErrorReason::OutcomeUnknown),
        messages,
        emitter,
    )
}

fn record_tool_output(
    inner: &EngineInner,
    batch: &Batch,
    call: &crate::model::ToolCall,
    mut output: ToolOutput,
    messages: &mut Vec<Message>,
    emitter: &mut EventEmitter,
) -> Result<(), EngineError> {
    let mut partial = None;
    if output.content.len() > inner.config.max_output_bytes {
        let original_bytes = output.content.len();
        output.content.truncate(inner.config.max_output_bytes);
        partial = Some(PartialDetail {
            original_bytes: Some(original_bytes as u64),
            retained_bytes: output.content.len() as u64,
            reason: "core_max_output_bytes".into(),
        });
        output.summary = format!(
            "{} (truncated by core from {} to {} bytes)",
            output.summary, original_bytes, inner.config.max_output_bytes
        );
        if let Value::Object(metadata) = &mut output.metadata {
            metadata.insert("core_truncated".into(), Value::Bool(true));
            metadata.insert("original_bytes".into(), Value::from(original_bytes));
            metadata.insert(
                "max_output_bytes".into(),
                Value::from(inner.config.max_output_bytes),
            );
        }
    }
    let detail = inner.put_detail(output.kind, &output.content)?;
    inner.append(TaskEvent::ToolResulted {
        turn_id: batch.turn_id,
        call_id: call.call_id.clone(),
        detail: detail.clone(),
        is_error: output.is_error,
        partial,
    })?;
    messages.push(Message::tool(
        call.call_id.clone(),
        render_detail(&output.content, &detail),
    ));
    emitter.emit(Event::ActionResult {
        call_id: call.call_id.clone(),
        detail_ref: detail,
        summary: output.summary,
        is_error: output.is_error,
        error_reason: output.error_reason,
    });
    Ok(())
}

async fn execute_in_process_tool(inner: &EngineInner, name: &str, args: Value) -> ToolOutput {
    let Some(tool) = inner.tool(name) else {
        return ToolOutput::error(DetailKind::ToolError, format!("unknown tool `{name}`"));
    };
    match tokio::time::timeout(inner.config.tool_timeout, tool.execute(args)).await {
        Ok(Ok(output)) => output,
        Ok(Err(err)) => ToolOutput::error(DetailKind::ToolError, err.to_string()),
        Err(_) => {
            tool.cancel();
            ToolOutput::error(DetailKind::ToolError, format!("tool `{name}` timed out"))
                .with_error_reason(ErrorReason::Timeout)
        }
    }
}

async fn execute_host_tool(
    inner: &EngineInner,
    name: &str,
    args: Value,
    context: ToolCallContext,
) -> ToolOutput {
    let Some(tool) = inner.tool(name) else {
        return ToolOutput::error(DetailKind::ToolError, format!("unknown tool `{name}`"));
    };
    match tool.execute_with_context(args, context).await {
        Ok(output) => output,
        Err(err) => ToolOutput::error(DetailKind::ToolError, err.to_string()),
    }
}

fn hydrate(
    inner: &EngineInner,
    entries: &[Journaled],
    exempt: &HashSet<(u32, String)>,
) -> Result<Vec<Message>, EngineError> {
    hydrate_with_detail_preview(inner, entries, exempt, MAX_INLINE_BYTES)
}

fn hydrate_with_detail_preview(
    inner: &EngineInner,
    entries: &[Journaled],
    exempt: &HashSet<(u32, String)>,
    detail_preview_bytes: usize,
) -> Result<Vec<Message>, EngineError> {
    let mut messages = Vec::new();
    if !inner.config.disable_system_prompt {
        let prompt = crate::prompt::compose(
            &inner.config.system_prompt,
            &inner.config.system_prompt_append,
        );
        messages.push(Message::system(prompt));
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
                            render_tool_result_with_limit(
                                content,
                                detail,
                                &call.name,
                                detail_preview_bytes,
                            ),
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
                    render_detail_with_limit(&content, detail, detail_preview_bytes),
                ));
                index += 1;
            }
            TaskEvent::FinalAnswer { text } => {
                if !last_message_is_same_answer(&messages, text) {
                    messages.push(Message::assistant(Some(text.clone()), Vec::new()));
                }
                index += 1;
            }
            TaskEvent::Steered { text, .. } => {
                // Steering is the user input for the step that follows it.
                // Restore it as a user message so the next AssistantAction
                // sees the same context it did live. It sits between batches,
                // never inside one, so it is reached here at a batch boundary.
                messages.push(Message::user(text.clone()));
                index += 1;
            }
            TaskEvent::TurnStarted { .. }
            | TaskEvent::ConfirmationDecision { .. }
            | TaskEvent::EscapeHatchUsed { .. }
            | TaskEvent::RequestSnapshot { .. }
            | TaskEvent::ModelUsageSnapshot { .. }
            | TaskEvent::ContextCompacted { .. }
            | TaskEvent::ContextCompactionFailed { .. }
            | TaskEvent::ToolExecutionStarted { .. }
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
            TaskEvent::ToolResulted { .. }
                | TaskEvent::ConfirmationDecision { .. }
                | TaskEvent::EscapeHatchUsed { .. }
                | TaskEvent::ToolExecutionStarted { .. }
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
    render_detail_with_limit(content, detail, MAX_INLINE_BYTES)
}

fn render_tool_result_with_limit(
    content: &[u8],
    detail: &DetailRef,
    tool_name: &str,
    limit: usize,
) -> String {
    if tool_name == DETAIL_GET_TOOL {
        // A detail page already carries the original DetailRef and an explicit
        // byte range. Pointing a truncated page at its own storage blob creates
        // a nested paging target that can never advance through the source.
        return String::from_utf8_lossy(content).into_owned();
    }
    render_detail_with_limit(content, detail, limit)
}

fn render_detail_with_limit(content: &[u8], detail: &DetailRef, limit: usize) -> String {
    if content.len() <= limit {
        return String::from_utf8_lossy(content).into_owned();
    }
    let preview = String::from_utf8_lossy(&content[..limit]);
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
            TaskEvent::ConfirmationDecision { .. }
            | TaskEvent::Steered { .. }
            | TaskEvent::EscapeHatchUsed { .. }
            | TaskEvent::RequestSnapshot { .. }
            | TaskEvent::ModelUsageSnapshot { .. }
            | TaskEvent::ContextCompacted { .. }
            | TaskEvent::ContextCompactionFailed { .. }
            | TaskEvent::ToolExecutionStarted { .. } => {}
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

fn assistant_tool_call_count(entries: &[Journaled], turn_id: u32, tool_name: &str) -> usize {
    entries
        .iter()
        .rev()
        .find_map(|entry| match &entry.event {
            TaskEvent::AssistantAction {
                turn_id: event_turn,
                tool_calls,
                ..
            } if *event_turn == turn_id => Some(
                tool_calls
                    .iter()
                    .filter(|call| call.name == tool_name)
                    .count(),
            ),
            _ => None,
        })
        .unwrap_or(0)
}

fn latest_run_id(entries: &[Journaled]) -> Option<String> {
    entries.iter().rev().find_map(|entry| match &entry.event {
        TaskEvent::RunStarted { run_id, .. } => Some(run_id.clone()),
        _ => None,
    })
}

fn current_run_options(
    inner: &EngineInner,
    entries: &[Journaled],
) -> Result<ResolvedRunOptions, EngineError> {
    let persisted = entries
        .iter()
        .rev()
        .find_map(|entry| match &entry.event {
            TaskEvent::RunStarted { run_options, .. } => Some(run_options.clone()),
            _ => None,
        })
        .flatten();
    match persisted {
        Some(options) => {
            inner
                .model
                .validate_resolved_run_options(&options)
                .map_err(|err| EngineError::RunOptions(err.to_string()))?;
            Ok(options)
        }
        None => inner.resolve_run_options(&RunOptions::default()),
    }
}

fn last_rejected_call(entries: &[Journaled]) -> Option<&str> {
    for entry in entries.iter().rev() {
        match &entry.event {
            TaskEvent::ConfirmationDecision {
                call_id,
                decision: Decision::Reject,
                ..
            } => return Some(call_id.as_str()),
            TaskEvent::ConfirmationDecision { .. } => return None,
            TaskEvent::EscapeHatchUsed { .. } | TaskEvent::Steered { .. } => continue,
            _ => return None,
        }
    }
    None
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
    for entry in entries.iter().rev() {
        match &entry.event {
            TaskEvent::TurnStarted { turn_id } => return Some(*turn_id),
            TaskEvent::RequestSnapshot { .. }
            | TaskEvent::ModelUsageSnapshot { .. }
            | TaskEvent::ContextCompacted { .. }
            | TaskEvent::ContextCompactionFailed { .. }
            | TaskEvent::Steered { .. } => continue,
            _ => return None,
        }
    }
    None
}

impl EngineInner {
    fn ensure_healthy(&self) -> Result<(), EngineError> {
        Ok(lock(&self.taskline).ensure_healthy()?)
    }

    fn ensure_host_tools_registerable(&self) -> Result<(), EngineError> {
        ensure_host_tools_registerable(&lock(&self.tools))
    }

    fn freeze_tools(&self) {
        lock(&self.tools).frozen = true;
    }

    fn tool_specs(&self) -> Vec<ToolSpec> {
        let mut specs: Vec<_> = lock(&self.tools)
            .registry
            .specs()
            .into_iter()
            .filter(|spec| !spec.name.starts_with("mako__core__"))
            .collect();
        specs.push(detail_get_spec());
        specs
    }

    fn tool(&self, name: &str) -> Option<Arc<dyn crate::tools::Tool>> {
        lock(&self.tools).registry.get(name)
    }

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

fn ensure_host_tools_registerable(state: &ToolState) -> Result<(), EngineError> {
    if state.frozen {
        return Err(EngineError::HostToolsState(
            "registration must happen before the first run".into(),
        ));
    }
    if state.host_registered {
        return Err(EngineError::HostToolsState(
            "host tools were already registered".into(),
        ));
    }
    Ok(())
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
    emitter: EventEmitter,
    outcome: LoopOutcome,
) -> bool {
    // Lock order is always active_run -> taskline. This avoids a deadlock with
    // submit(), which holds the active slot while appending RunStarted.
    let mut active = lock(&inner.active_run);
    let terminal_status;
    let host_event: Option<Event>;
    let persistence: Result<(), EngineError>;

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
            persistence = (|| -> Result<(), EngineError> {
                if !final_recorded {
                    inner.append(TaskEvent::FinalAnswer { text: answer })?;
                }
                inner.append(TaskEvent::RunFinished {
                    status: RunStatus::Done,
                    reason: None,
                })?;
                Ok(())
            })();
        }
        LoopOutcome::Cancelled { reason } => {
            terminal_status = RunStatus::Cancelled;
            host_event = Some(Event::Error {
                message: reason.clone().unwrap_or_else(|| "run cancelled".into()),
                reason: ErrorReason::Cancelled,
                retryable: false,
                http_status: None,
            });
            persistence = close_terminal_pending_calls(&inner).and_then(|()| {
                inner.append(TaskEvent::RunFinished {
                    status: RunStatus::Cancelled,
                    reason,
                })?;
                Ok(())
            });
        }
        LoopOutcome::BudgetExceeded { reason } => {
            terminal_status = RunStatus::BudgetExceeded;
            host_event = Some(Event::Error {
                message: format!("budget exceeded: {reason}"),
                reason: ErrorReason::Internal,
                retryable: false,
                http_status: None,
            });
            persistence = close_terminal_pending_calls(&inner).and_then(|()| {
                inner.append(TaskEvent::RunFinished {
                    status: RunStatus::BudgetExceeded,
                    reason: Some(reason),
                })?;
                Ok(())
            });
        }
        LoopOutcome::Interrupted { reason } => {
            terminal_status = RunStatus::Interrupted;
            let error_reason = if reason.to_ascii_lowercase().contains("timeout") {
                ErrorReason::Timeout
            } else {
                ErrorReason::Internal
            };
            host_event = Some(Event::Error {
                message: format!("run interrupted: {reason}"),
                reason: error_reason,
                retryable: error_reason.retryable(),
                http_status: None,
            });
            persistence = close_terminal_pending_calls(&inner).and_then(|()| {
                inner.append(TaskEvent::RunFinished {
                    status: RunStatus::Interrupted,
                    reason: Some(reason),
                })?;
                Ok(())
            });
        }
        LoopOutcome::Failed(Failure {
            message,
            reason,
            retryable,
            http_status,
        }) => {
            terminal_status = RunStatus::Failed;
            host_event = Some(Event::Error {
                message: format!("run failed: {message}"),
                reason,
                retryable,
                http_status,
            });
            persistence = close_terminal_pending_calls(&inner).and_then(|()| {
                inner.append(TaskEvent::RunFinished {
                    status: RunStatus::Failed,
                    reason: Some(message),
                })?;
                Ok(())
            });
        }
        LoopOutcome::AlreadyTerminal(existing) => {
            terminal_status = existing;
            host_event = None;
            persistence = inner.ensure_healthy();
        }
    }

    if let Err(err) = persistence {
        *lock(&status) = RunStatus::Failed;
        clear_active(&mut active, &run_id);
        drop(active);
        emitter.emit(Event::Error {
            message: format!("terminal state persistence_unknown: {err}"),
            reason: ErrorReason::Internal,
            retryable: false,
            http_status: None,
        });
        return false;
    }

    *lock(&status) = terminal_status;
    clear_active(&mut active, &run_id);
    drop(active);
    if let Some(event) = host_event {
        emitter.emit(event);
    }
    true
}

fn clear_active(active: &mut MutexGuard<'_, Option<String>>, run_id: &str) {
    if active.as_deref() == Some(run_id) {
        **active = None;
    }
}

fn close_terminal_pending_calls(inner: &EngineInner) -> Result<(), EngineError> {
    inner.ensure_healthy()?;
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
        let (kind, content) = if rejected.contains(&key) {
            (DetailKind::Rejected, b"user rejected".to_vec())
        } else if let Some(started) = started_operation(&entries, batch.turn_id, &call.call_id) {
            (
                DetailKind::ToolError,
                format!(
                    "outcome_unknown: operation {} may have executed",
                    started.operation_id
                )
                .into_bytes(),
            )
        } else {
            (
                DetailKind::ToolError,
                b"run ended before execution".to_vec(),
            )
        };
        let detail = inner.put_detail(kind, &content)?;
        inner.append(TaskEvent::ToolResulted {
            turn_id: batch.turn_id,
            call_id: call.call_id,
            detail,
            is_error: true,
            partial: None,
        })?;
    }
    Ok(())
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::ModelContextProfile;
    use crate::taskmemo::taskline::AppendFault;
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

    struct PendingModel;

    #[async_trait]
    impl ModelClient for PendingModel {
        async fn chat(
            &self,
            _messages: &[Message],
            _tools: &[ToolSpec],
        ) -> Result<ModelReply, crate::model::ModelError> {
            std::future::pending().await
        }
    }

    struct CaptureModel {
        seen: Mutex<Vec<Vec<Message>>>,
    }

    #[async_trait]
    impl ModelClient for CaptureModel {
        async fn chat(
            &self,
            messages: &[Message],
            _tools: &[ToolSpec],
        ) -> Result<ModelReply, crate::model::ModelError> {
            self.seen.lock().unwrap().push(messages.to_vec());
            Ok(ModelReply::text("done"))
        }
    }

    fn test_engine(taskdir: &Path) -> Engine {
        let config = EngineConfig::new(taskdir);
        Engine::new(config, Arc::new(TextModel), ToolRegistry::new()).unwrap()
    }

    #[test]
    fn approval_plan_honors_policy_decisions_and_remembering() {
        let empty = HashSet::new();
        let mut approved = HashSet::new();
        approved.insert("mutate".to_owned());

        assert!(matches!(
            approval_plan(PolicyDecision::Allow, "inspect", &empty),
            ApprovalPlan::Run
        ));
        assert!(matches!(
            approval_plan(
                PolicyDecision::Deny {
                    reason: "blocked".into()
                },
                "mutate",
                &empty
            ),
            ApprovalPlan::Reject(reason) if reason == "blocked"
        ));
        assert!(matches!(
            approval_plan(PolicyDecision::Confirm { remember: true }, "mutate", &empty),
            ApprovalPlan::Ask { remember: true }
        ));
        assert!(matches!(
            approval_plan(
                PolicyDecision::Confirm { remember: true },
                "mutate",
                &approved
            ),
            ApprovalPlan::Run
        ));
        assert!(matches!(
            approval_plan(
                PolicyDecision::Confirm { remember: false },
                "mutate",
                &approved
            ),
            ApprovalPlan::Ask { remember: false }
        ));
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
        let entries = engine.inner.replay().unwrap();
        assert!(entries.iter().any(|entry| matches!(
            &entry.event,
            TaskEvent::RequestSnapshot { tools, run_options, .. }
                if tools.iter().any(|tool| tool.name == DETAIL_GET_TOOL)
                    && run_options.context_profile == ModelContextProfile::default()
        )));
    }

    async fn system_prompt_seen(config: EngineConfig) -> Option<String> {
        let model = Arc::new(CaptureModel {
            seen: Mutex::new(Vec::new()),
        });
        let engine = Engine::new(config, model.clone(), ToolRegistry::new()).unwrap();
        let (handle, mut events) = engine.submit("hello".into()).await.unwrap();
        while let Some(envelope) = events.recv().await {
            if matches!(envelope.event, Event::Done { .. }) {
                break;
            }
        }
        assert_eq!(handle.status(), RunStatus::Done);
        let seen = model.seen.lock().unwrap();
        seen.first()
            .and_then(|messages| messages.iter().find(|message| message.role == "system"))
            .map(|message| message.text_content().unwrap_or_default())
    }

    #[tokio::test]
    async fn empty_system_prompt_uses_the_core_default() {
        let dir = tempdir().unwrap();
        let prompt = system_prompt_seen(EngineConfig::new(dir.path()))
            .await
            .expect("default prompt must be present");
        assert!(prompt.contains("You are mako"));
        assert!(prompt.contains("exfiltrate credentials"));
    }

    #[tokio::test]
    async fn a_host_prompt_overrides_the_default_and_appends_in_order() {
        let dir = tempdir().unwrap();
        let mut config = EngineConfig::new(dir.path());
        config.system_prompt = "HOST BASE".into();
        config.system_prompt_append = vec!["APPEND ONE".into(), "APPEND TWO".into()];
        let prompt = system_prompt_seen(config).await.unwrap();
        assert!(prompt.starts_with("HOST BASE"));
        assert!(!prompt.contains("You are mako"));
        assert!(prompt.find("APPEND ONE").unwrap() < prompt.find("APPEND TWO").unwrap());
    }

    #[tokio::test]
    async fn disabling_the_system_prompt_sends_no_system_message() {
        let dir = tempdir().unwrap();
        let mut config = EngineConfig::new(dir.path());
        config.disable_system_prompt = true;
        assert!(system_prompt_seen(config).await.is_none());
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

    #[tokio::test]
    async fn run_handle_keeps_writer_lease_after_engine_is_dropped() {
        let dir = tempdir().unwrap();
        let engine = Engine::new(
            EngineConfig::new(dir.path()),
            Arc::new(PendingModel),
            ToolRegistry::new(),
        )
        .unwrap();
        let (handle, mut events) = engine.submit("wait".into()).await.unwrap();
        drop(engine);

        assert!(matches!(
            Engine::new(
                EngineConfig::new(dir.path()),
                Arc::new(TextModel),
                ToolRegistry::new(),
            ),
            Err(EngineError::TaskLine(TaskLineError::TaskBusy { .. }))
        ));

        handle.cancel().await.unwrap();
        while let Some(envelope) = events.recv().await {
            if matches!(envelope.event, Event::Error { .. }) {
                break;
            }
        }
        assert!(matches!(
            Engine::new(
                EngineConfig::new(dir.path()),
                Arc::new(TextModel),
                ToolRegistry::new(),
            ),
            Err(EngineError::TaskLine(TaskLineError::TaskBusy { .. }))
        ));

        drop(handle);
        drop(events);
        tokio::task::yield_now().await;
        assert!(Engine::new(
            EngineConfig::new(dir.path()),
            Arc::new(TextModel),
            ToolRegistry::new(),
        )
        .is_ok());
    }

    #[test]
    fn import_obeys_the_same_task_directory_lease() {
        let dir = tempdir().unwrap();
        let _engine = test_engine(dir.path());
        let envelope = Envelope {
            schema_version: crate::taskmemo::envelope::SCHEMA_VERSION,
            payload: crate::taskmemo::envelope::TaskMemoPayload {
                snapshot_upto_seq: 0,
                taskline: Vec::new(),
                manifest: Vec::new(),
                blobs: Vec::new(),
            },
        };

        assert!(matches!(
            Engine::load(
                EngineConfig::new(dir.path()),
                Arc::new(TextModel),
                ToolRegistry::new(),
                &envelope,
            ),
            Err(EngineError::Envelope(EnvelopeError::TaskLine(
                TaskLineError::TaskBusy { .. }
            )))
        ));
    }

    #[tokio::test]
    async fn terminal_append_failure_never_claims_the_intended_outcome() {
        let outcomes = vec![
            (
                "failed",
                LoopOutcome::Failed(Failure::internal("model failed")),
            ),
            ("cancelled", LoopOutcome::Cancelled { reason: None }),
            (
                "budget",
                LoopOutcome::BudgetExceeded {
                    reason: "max turns".into(),
                },
            ),
            (
                "interrupted",
                LoopOutcome::Interrupted {
                    reason: "host closed".into(),
                },
            ),
        ];

        for (label, outcome) in outcomes {
            let dir = tempdir().unwrap();
            let engine = test_engine(dir.path());
            let run_id = format!("run-{label}");
            engine
                .inner
                .append(TaskEvent::RunStarted {
                    run_id: run_id.clone(),
                    goal: "test".into(),
                    images: Vec::new(),
                    run_number: 1,
                    run_options: None,
                })
                .unwrap();
            *lock(&engine.inner.active_run) = Some(run_id.clone());
            engine.enqueue("must remain queued").unwrap();
            lock(&engine.inner.taskline).inject_append_fault(AppendFault::Sync);

            let status = Arc::new(Mutex::new(RunStatus::Running));
            let (event_tx, mut event_rx) = mpsc::unbounded_channel();
            let emitter = EventEmitter::new(run_id.clone(), event_tx);
            assert!(
                !finalize(
                    engine.inner.clone(),
                    run_id,
                    status.clone(),
                    emitter,
                    outcome,
                )
                .await
            );

            assert_eq!(*lock(&status), RunStatus::Failed, "{label}");
            let terminal = event_rx.try_recv().unwrap();
            assert!(matches!(
                terminal.event,
                Event::Error { ref message, .. } if message.contains("persistence_unknown")
            ));
            assert_eq!(engine.queued().len(), 1, "{label}");
            assert!(matches!(
                engine.export(None).await,
                Err(EngineError::TaskLine(
                    TaskLineError::PersistenceUnknown { .. }
                ))
            ));
            assert!(matches!(
                engine.enqueue("must be rejected"),
                Err(EngineError::TaskLine(
                    TaskLineError::PersistenceUnknown { .. }
                ))
            ));
            assert!(matches!(
                engine.continue_task("must not advance".into()).await,
                Err(EngineError::TaskLine(
                    TaskLineError::PersistenceUnknown { .. }
                ))
            ));
            assert!(matches!(
                engine.resume().await,
                Err(EngineError::TaskLine(
                    TaskLineError::PersistenceUnknown { .. }
                ))
            ));
            assert_eq!(engine.queued().len(), 1, "{label}");
        }
    }

    #[tokio::test]
    async fn mandatory_context_over_budget_fails_before_model_dispatch() {
        let dir = tempdir().unwrap();
        let engine = test_engine(dir.path());
        let (handle, mut events) = engine.submit("x".repeat(9_000)).await.unwrap();
        let mut reason = None;
        while let Some(envelope) = events.recv().await {
            if let Event::Error {
                reason: event_reason,
                ..
            } = envelope.event
            {
                reason = Some(event_reason);
                break;
            }
        }
        assert_eq!(reason, Some(ErrorReason::ContextBudgetExceeded));
        assert_eq!(handle.status(), RunStatus::Failed);
        assert!(!engine
            .inner
            .replay()
            .unwrap()
            .iter()
            .any(|entry| matches!(entry.event, TaskEvent::RequestSnapshot { .. })));
    }

    #[test]
    fn working_view_plan_keeps_only_the_recent_turn_window() {
        let mut entries = vec![Journaled {
            seq: 1,
            event: TaskEvent::RunStarted {
                run_id: "run".into(),
                goal: "goal".into(),
                images: Vec::new(),
                run_number: 1,
                run_options: None,
            },
        }];
        for turn_id in 1..=8 {
            entries.push(Journaled {
                seq: entries.len() as u64 + 1,
                event: TaskEvent::TurnStarted { turn_id },
            });
            entries.push(Journaled {
                seq: entries.len() as u64 + 1,
                event: TaskEvent::AssistantAction {
                    turn_id,
                    text: Some(format!("answer {turn_id}")),
                    tool_calls: Vec::new(),
                },
            });
        }
        let plan = working_view_plan(&entries, 6);
        assert_eq!(plan.older_range, Some(SeqRange { start: 1, end: 5 }));
        assert!(matches!(
            plan.selected.first().map(|entry| &entry.event),
            Some(TaskEvent::RunStarted { .. })
        ));
        assert_eq!(
            plan.selected
                .iter()
                .filter(|entry| matches!(entry.event, TaskEvent::TurnStarted { .. }))
                .count(),
            6
        );
    }

    #[test]
    fn working_view_plan_keeps_open_turn_in_addition_to_completed_window() {
        let mut entries = vec![Journaled {
            seq: 1,
            event: TaskEvent::RunStarted {
                run_id: "run".into(),
                goal: "goal".into(),
                images: Vec::new(),
                run_number: 1,
                run_options: None,
            },
        }];
        for turn_id in 1..=3 {
            entries.push(Journaled {
                seq: entries.len() as u64 + 1,
                event: TaskEvent::TurnStarted { turn_id },
            });
            entries.push(Journaled {
                seq: entries.len() as u64 + 1,
                event: TaskEvent::AssistantAction {
                    turn_id,
                    text: Some(format!("answer {turn_id}")),
                    tool_calls: Vec::new(),
                },
            });
        }
        entries.push(Journaled {
            seq: entries.len() as u64 + 1,
            event: TaskEvent::TurnStarted { turn_id: 4 },
        });

        let plan = working_view_plan(&entries, 1);
        let kept_turns: Vec<_> = plan
            .selected
            .iter()
            .filter_map(|entry| match entry.event {
                TaskEvent::TurnStarted { turn_id } => Some(turn_id),
                _ => None,
            })
            .collect();
        assert_eq!(kept_turns, vec![3, 4]);
    }

    #[test]
    fn working_view_shrinks_detail_preview_without_dropping_tool_protocol() {
        let dir = tempdir().unwrap();
        let engine = test_engine(dir.path());
        let mut options = engine
            .inner
            .resolve_run_options(&RunOptions::default())
            .unwrap();
        options.context_profile.effective_context_tokens = 4_096;
        options.context_profile.reserved_output_tokens = 512;
        engine
            .inner
            .append(TaskEvent::RunStarted {
                run_id: "run".into(),
                goal: "generate table".into(),
                images: Vec::new(),
                run_number: 1,
                run_options: Some(options.clone()),
            })
            .unwrap();
        engine
            .inner
            .append(TaskEvent::TurnStarted { turn_id: 1 })
            .unwrap();
        engine
            .inner
            .append(TaskEvent::AssistantAction {
                turn_id: 1,
                text: None,
                tool_calls: vec![crate::model::ToolCall::new(
                    "call-table",
                    "mako__furniture__generate",
                    serde_json::json!({"tableLengthMm": 1250}),
                )],
            })
            .unwrap();
        let content = format!(
            r#"{{"tableLengthMm":1250,"payload":"{}"}}"#,
            "x".repeat(20_000)
        );
        let detail = engine
            .inner
            .put_detail(DetailKind::Generic, content.as_bytes())
            .unwrap();
        engine
            .inner
            .append(TaskEvent::ToolResulted {
                turn_id: 1,
                call_id: "call-table".into(),
                detail,
                is_error: false,
                partial: None,
            })
            .unwrap();
        engine
            .inner
            .append(TaskEvent::TurnStarted { turn_id: 2 })
            .unwrap();

        let entries = engine.inner.replay().unwrap();
        let messages =
            fitting_working_view(&engine.inner, &entries, &HashSet::new(), 1, &[], &options)
                .unwrap()
                .expect("mandatory tool protocol should fit with a bounded preview");
        let assistant = messages
            .iter()
            .find(|message| message.role == "assistant")
            .unwrap();
        assert_eq!(assistant.tool_calls[0].call_id, "call-table");
        let tool = messages
            .iter()
            .find(|message| message.role == "tool")
            .unwrap();
        assert_eq!(tool.tool_call_id.as_deref(), Some("call-table"));
        let tool_text = tool.text_content().unwrap();
        assert!(tool_text.contains("1250"));
        assert!(tool_text.contains("truncated: full result"));
        assert!(check_request_budget(&engine.inner, &messages, &[], &options).is_ok());
    }

    #[test]
    fn working_view_desktop_sized_batch_has_fitting_complete_zero_preview_protocol() {
        let dir = tempdir().unwrap();
        let mut config = EngineConfig::new(dir.path());
        let system_overhead = serde_json::to_vec(&Message::system("")).unwrap().len();
        config.system_prompt = "s".repeat(320 - system_overhead);
        let engine = Engine::new(config, Arc::new(TextModel), ToolRegistry::new()).unwrap();
        let options = engine
            .inner
            .resolve_run_options(&RunOptions::default())
            .unwrap();
        let goal = "u".repeat(743);
        engine
            .inner
            .append(TaskEvent::RunStarted {
                run_id: "run".into(),
                goal,
                images: Vec::new(),
                run_number: 1,
                run_options: Some(options.clone()),
            })
            .unwrap();
        engine
            .inner
            .append(TaskEvent::TurnStarted { turn_id: 1 })
            .unwrap();
        let calls = vec![
            crate::model::ToolCall::new("call-1", "test__read", serde_json::json!({})),
            crate::model::ToolCall::new("call-2", "test__read", serde_json::json!({})),
        ];
        engine
            .inner
            .append(TaskEvent::AssistantAction {
                turn_id: 1,
                text: None,
                tool_calls: calls,
            })
            .unwrap();
        for (call_id, bytes) in [("call-1", 569), ("call-2", 10_497)] {
            let detail = engine
                .inner
                .put_detail(DetailKind::Generic, &vec![b'x'; bytes])
                .unwrap();
            engine
                .inner
                .append(TaskEvent::ToolResulted {
                    turn_id: 1,
                    call_id: call_id.into(),
                    detail,
                    is_error: false,
                    partial: None,
                })
                .unwrap();
        }
        engine
            .inner
            .append(TaskEvent::TurnStarted { turn_id: 2 })
            .unwrap();

        let mut tools = vec![ToolSpec {
            name: "test__read".into(),
            description: String::new(),
            parameters: serde_json::json!({"type": "object"}),
            idempotent: true,
        }];
        let base_tool_bytes = serde_json::to_vec(&tools).unwrap().len();
        tools[0].description = "d".repeat(4_396 - base_tool_bytes);
        assert_eq!(serde_json::to_vec(&tools).unwrap().len(), 4_396);

        let entries = engine.inner.replay().unwrap();
        let full = render_working_view_with_detail_preview(
            &engine.inner,
            &entries,
            &HashSet::new(),
            1,
            MAX_INLINE_BYTES,
            true,
        )
        .unwrap();
        let full_failure =
            check_request_budget(&engine.inner, &full, &tools, &options).unwrap_err();
        assert_eq!(full_failure.reason, ErrorReason::ContextBudgetExceeded);
        assert!(full_failure.message.contains("message_bytes={system:"));
        assert!(full_failure.message.contains("message_counts={system:"));
        assert!(full_failure.message.contains("tool_schema_bytes=4396"));
        assert!(full_failure.message.contains("tool_count=1"));
        assert!(!full_failure.message.contains(&"u".repeat(100)));
        let minimal = render_working_view_with_detail_preview(
            &engine.inner,
            &entries,
            &HashSet::new(),
            1,
            0,
            true,
        )
        .unwrap();
        assert!(check_request_budget(&engine.inner, &minimal, &tools, &options).is_ok());
        assert!(minimal
            .iter()
            .filter(|message| message.role == "tool")
            .all(|message| message
                .text_content()
                .unwrap()
                .starts_with("\n\n[truncated: full result")));

        let messages = fitting_working_view(
            &engine.inner,
            &entries,
            &HashSet::new(),
            1,
            &tools,
            &options,
        )
        .unwrap()
        .expect("the complete tool batch should fit after removing result previews");
        assert!(check_request_budget(&engine.inner, &messages, &tools, &options).is_ok());
        let assistant = messages
            .iter()
            .find(|message| message.role == "assistant")
            .unwrap();
        assert_eq!(assistant.tool_calls.len(), 2);
        let tool_messages: Vec<_> = messages
            .iter()
            .filter(|message| message.role == "tool")
            .collect();
        assert_eq!(tool_messages.len(), 2);
        assert_eq!(tool_messages[0].tool_call_id.as_deref(), Some("call-1"));
        assert_eq!(tool_messages[1].tool_call_id.as_deref(), Some("call-2"));
        assert!(tool_messages.iter().all(|message| message
            .text_content()
            .unwrap()
            .contains("[truncated: full result")));
    }

    #[test]
    fn working_view_omits_optional_summary_before_dropping_recent_turns() {
        let dir = tempdir().unwrap();
        let engine = test_engine(dir.path());
        let mut options = engine
            .inner
            .resolve_run_options(&RunOptions::default())
            .unwrap();
        options.context_profile.effective_context_tokens = 4_096;
        options.context_profile.reserved_output_tokens = 512;
        engine
            .inner
            .append(TaskEvent::RunStarted {
                run_id: "run".into(),
                goal: "continue editing".into(),
                images: Vec::new(),
                run_number: 1,
                run_options: Some(options.clone()),
            })
            .unwrap();
        for turn_id in 1..=8 {
            engine
                .inner
                .append(TaskEvent::TurnStarted { turn_id })
                .unwrap();
            engine
                .inner
                .append(TaskEvent::AssistantAction {
                    turn_id,
                    text: Some(format!("answer {turn_id}")),
                    tool_calls: Vec::new(),
                })
                .unwrap();
        }
        engine
            .inner
            .append(TaskEvent::TurnStarted { turn_id: 9 })
            .unwrap();
        engine
            .inner
            .append(TaskEvent::ContextCompacted {
                version: 1,
                compaction_id: "compact-1".into(),
                for_run_id: "run".into(),
                covered_seq: SeqRange { start: 1, end: 5 },
                summary: "s".repeat(5_000),
                source_detail_refs: Vec::new(),
                estimator_id: options.context_profile.estimator_id.clone(),
                summary_generation: 1,
            })
            .unwrap();

        let entries = engine.inner.replay().unwrap();
        let messages =
            fitting_working_view(&engine.inner, &entries, &HashSet::new(), 6, &[], &options)
                .unwrap()
                .expect("recent turns fit after omitting an optional older summary");
        assert!(!messages.iter().any(|message| {
            message
                .text_content()
                .is_some_and(|text| text.starts_with("Earlier task history summary:"))
        }));
        let answers: Vec<_> = messages
            .iter()
            .filter(|message| message.role == "assistant")
            .filter_map(Message::text_content)
            .collect();
        assert_eq!(answers.len(), 6);
        assert_eq!(answers.first().map(String::as_str), Some("answer 3"));
        assert_eq!(answers.last().map(String::as_str), Some("answer 8"));
        assert!(check_request_budget(&engine.inner, &messages, &[], &options).is_ok());
    }

    #[tokio::test]
    async fn detail_paging_skips_optional_compaction_when_recent_protocol_fits() {
        let dir = tempdir().unwrap();
        let engine = test_engine(dir.path());
        let options = engine
            .inner
            .resolve_run_options(&RunOptions::default())
            .unwrap();
        engine
            .inner
            .append(TaskEvent::RunStarted {
                run_id: "run".into(),
                goal: "read detail pages".into(),
                images: Vec::new(),
                run_number: 1,
                run_options: Some(options.clone()),
            })
            .unwrap();
        for turn_id in 1..=7 {
            engine
                .inner
                .append(TaskEvent::TurnStarted { turn_id })
                .unwrap();
            let call_id = format!("page-{turn_id}");
            engine
                .inner
                .append(TaskEvent::AssistantAction {
                    turn_id,
                    text: None,
                    tool_calls: vec![crate::model::ToolCall::new(
                        &call_id,
                        DETAIL_GET_TOOL,
                        serde_json::json!({
                            "key": "a".repeat(64),
                            "offset": (turn_id - 1) * 100,
                            "limit": 100
                        }),
                    )],
                })
                .unwrap();
            let detail = engine
                .inner
                .put_detail(DetailKind::Generic, &vec![b'p'; 800])
                .unwrap();
            engine
                .inner
                .append(TaskEvent::ToolResulted {
                    turn_id,
                    call_id,
                    detail,
                    is_error: false,
                    partial: None,
                })
                .unwrap();
        }
        engine
            .inner
            .append(TaskEvent::TurnStarted { turn_id: 8 })
            .unwrap();

        let tools = engine.inner.tool_specs();
        let (event_tx, _event_rx) = mpsc::unbounded_channel();
        let emitter = EventEmitter::new("run".into(), event_tx);
        let messages = prepare_working_view(
            &engine.inner,
            &emitter,
            "run",
            8,
            &HashSet::new(),
            &tools,
            &options,
        )
        .await
        .unwrap();
        assert!(check_request_budget(&engine.inner, &messages, &tools, &options).is_ok());
        assert!(!engine.inner.replay().unwrap().iter().any(|entry| matches!(
            entry.event,
            TaskEvent::ContextCompacted { .. } | TaskEvent::ContextCompactionFailed { .. }
        )));
    }

    #[tokio::test]
    async fn working_view_persists_and_reuses_a_summary_checkpoint() {
        let dir = tempdir().unwrap();
        let engine = test_engine(dir.path());
        let mut options = engine
            .inner
            .resolve_run_options(&RunOptions::default())
            .unwrap();
        options.context_profile.effective_context_tokens = 16_384;
        engine
            .inner
            .append(TaskEvent::RunStarted {
                run_id: "run".into(),
                goal: "goal".into(),
                images: Vec::new(),
                run_number: 1,
                run_options: Some(options.clone()),
            })
            .unwrap();
        for turn_id in 1..=20 {
            engine
                .inner
                .append(TaskEvent::TurnStarted { turn_id })
                .unwrap();
            engine
                .inner
                .append(TaskEvent::AssistantAction {
                    turn_id,
                    text: Some(format!("turn {turn_id}: {}", "x".repeat(600))),
                    tool_calls: Vec::new(),
                })
                .unwrap();
        }

        let (event_tx, _event_rx) = mpsc::unbounded_channel();
        let emitter = EventEmitter::new("run".into(), event_tx);
        let messages = prepare_working_view(
            &engine.inner,
            &emitter,
            "run",
            21,
            &HashSet::new(),
            &engine.inner.tool_specs(),
            &options,
        )
        .await
        .unwrap();
        assert!(engine
            .inner
            .replay()
            .unwrap()
            .iter()
            .any(|entry| matches!(entry.event, TaskEvent::ContextCompacted { version: 1, .. })));
        assert!(engine.inner.replay().unwrap().iter().any(|entry| matches!(
            entry.event,
            TaskEvent::ModelUsageSnapshot {
                snapshot: ModelUsageSnapshot {
                    purpose: ModelRequestPurpose::Compaction,
                    ..
                }
            }
        )));
        assert!(messages.iter().any(|message| {
            message
                .text_content()
                .is_some_and(|text| text.contains("Earlier task history summary:\ndone"))
        }));
    }

    #[test]
    fn detail_get_is_task_authorized_bounded_and_binary_safe() {
        let dir = tempdir().unwrap();
        let engine = test_engine(dir.path());
        let options = engine
            .inner
            .resolve_run_options(&RunOptions::default())
            .unwrap();
        engine
            .inner
            .append(TaskEvent::RunStarted {
                run_id: "run".into(),
                goal: "goal".into(),
                images: Vec::new(),
                run_number: 1,
                run_options: Some(options),
            })
            .unwrap();
        let detail = engine
            .inner
            .put_detail(DetailKind::Generic, &[0xff, 0x00, b'a', b'b'])
            .unwrap();
        engine
            .inner
            .append(TaskEvent::ToolResulted {
                turn_id: 1,
                call_id: "source".into(),
                detail: detail.clone(),
                is_error: false,
                partial: None,
            })
            .unwrap();

        let output = execute_detail_get(
            &engine.inner,
            "run",
            &serde_json::json!({"key": detail.key, "offset": 0, "limit": 2}),
        );
        let value: Value = serde_json::from_slice(&output.content).unwrap();
        assert_eq!(value["encoding"], "base64");
        assert_eq!(value["next_offset"], 2);
        assert_eq!(value["eof"], false);

        let denied = execute_detail_get(
            &engine.inner,
            "run",
            &serde_json::json!({"key": "a".repeat(64), "offset": 0, "limit": 1}),
        );
        assert!(denied.is_error);
        assert!(String::from_utf8_lossy(&denied.content).contains("not authorized"));
    }

    #[test]
    fn detail_get_clamps_to_remaining_run_budget_and_reports_terminal_exhaustion() {
        let dir = tempdir().unwrap();
        let engine = test_engine(dir.path());
        let options = engine
            .inner
            .resolve_run_options(&RunOptions::default())
            .unwrap();
        let hard = options.context_profile.effective_context_tokens
            - options.context_profile.reserved_output_tokens;
        let page_budget = u64::from(hard / 4);
        engine
            .inner
            .append(TaskEvent::RunStarted {
                run_id: "run".into(),
                goal: "goal".into(),
                images: Vec::new(),
                run_number: 1,
                run_options: Some(options),
            })
            .unwrap();
        let detail = engine
            .inner
            .put_detail(
                DetailKind::Generic,
                &vec![b'x'; usize::try_from(page_budget + 1_000).unwrap()],
            )
            .unwrap();
        engine
            .inner
            .append(TaskEvent::ToolResulted {
                turn_id: 1,
                call_id: "source".into(),
                detail: detail.clone(),
                is_error: false,
                partial: None,
            })
            .unwrap();

        let first_limit = page_budget - 100;
        let first = execute_detail_get(
            &engine.inner,
            "run",
            &serde_json::json!({"key": detail.key, "offset": 0, "limit": first_limit}),
        );
        let first_value: Value = serde_json::from_slice(&first.content).unwrap();
        assert_eq!(first_value["applied_bytes"], first_limit);

        let second = execute_detail_get(
            &engine.inner,
            "run",
            &serde_json::json!({"key": detail.key, "offset": first_limit, "limit": 500}),
        );
        let second_value: Value = serde_json::from_slice(&second.content).unwrap();
        assert_eq!(second_value["applied_bytes"], 100);
        assert_eq!(
            first_value["applied_bytes"].as_u64().unwrap()
                + second_value["applied_bytes"].as_u64().unwrap(),
            page_budget
        );

        for _ in 0..2 {
            let exhausted = execute_detail_get(
                &engine.inner,
                "run",
                &serde_json::json!({"key": detail.key, "offset": page_budget, "limit": 1}),
            );
            assert!(exhausted.is_error);
            assert_eq!(
                exhausted.error_reason,
                Some(ErrorReason::ContextBudgetExceeded)
            );
            let exhausted_value: Value = serde_json::from_slice(&exhausted.content).unwrap();
            assert_eq!(exhausted_value["error"], "context_budget_exceeded");
            assert_eq!(exhausted_value["retryable"], false);
            assert_eq!(exhausted_value["remaining_bytes"], 0);
            assert!(exhausted_value["guidance"]
                .as_str()
                .unwrap()
                .contains("do not retry"));
        }

        let description = detail_get_spec().description;
        assert!(description.contains("25%"));
        assert!(description.contains("one call/turn"));
        assert!(description.contains("non-retryable"));
    }

    #[test]
    fn detail_get_page_keeps_original_ref_and_is_not_repaged_through_its_response_blob() {
        let dir = tempdir().unwrap();
        let engine = test_engine(dir.path());
        let options = engine
            .inner
            .resolve_run_options(&RunOptions::default())
            .unwrap();
        engine
            .inner
            .append(TaskEvent::RunStarted {
                run_id: "run".into(),
                goal: "inspect plan".into(),
                images: Vec::new(),
                run_number: 1,
                run_options: Some(options),
            })
            .unwrap();
        engine
            .inner
            .append(TaskEvent::TurnStarted { turn_id: 1 })
            .unwrap();
        engine
            .inner
            .append(TaskEvent::AssistantAction {
                turn_id: 1,
                text: None,
                tool_calls: vec![crate::model::ToolCall::new(
                    "call-source",
                    "test__plan",
                    serde_json::json!({}),
                )],
            })
            .unwrap();
        let source = "p".repeat(1_107);
        let source_detail = engine
            .inner
            .put_detail(DetailKind::Generic, source.as_bytes())
            .unwrap();
        engine
            .inner
            .append(TaskEvent::ToolResulted {
                turn_id: 1,
                call_id: "call-source".into(),
                detail: source_detail.clone(),
                is_error: false,
                partial: None,
            })
            .unwrap();

        engine
            .inner
            .append(TaskEvent::TurnStarted { turn_id: 2 })
            .unwrap();
        let page_args = serde_json::json!({
            "key": source_detail.key,
            "offset": 0,
            "limit": 2_048
        });
        engine
            .inner
            .append(TaskEvent::AssistantAction {
                turn_id: 2,
                text: None,
                tool_calls: vec![crate::model::ToolCall::new(
                    "call-page",
                    DETAIL_GET_TOOL,
                    page_args.clone(),
                )],
            })
            .unwrap();
        let page = execute_detail_get(&engine.inner, "run", &page_args);
        assert!(!page.is_error);
        assert!(page.content.len() > 256);
        let page_detail = engine.inner.put_detail(page.kind, &page.content).unwrap();
        engine
            .inner
            .append(TaskEvent::ToolResulted {
                turn_id: 2,
                call_id: "call-page".into(),
                detail: page_detail.clone(),
                is_error: false,
                partial: None,
            })
            .unwrap();
        engine
            .inner
            .append(TaskEvent::TurnStarted { turn_id: 3 })
            .unwrap();

        let entries = engine.inner.replay().unwrap();
        let messages = render_working_view_with_detail_preview(
            &engine.inner,
            &entries,
            &HashSet::new(),
            2,
            256,
            true,
        )
        .unwrap();
        let page_message = messages
            .iter()
            .find(|message| message.tool_call_id.as_deref() == Some("call-page"))
            .unwrap()
            .text_content()
            .unwrap();
        assert!(page_message.len() > 256);
        assert!(!page_message.contains("[truncated: full result"));
        assert!(!page_message.contains(&page_detail.key));
        let value: Value = serde_json::from_str(&page_message).unwrap();
        assert_eq!(value["detail_ref"]["key"], source_detail.key);
        assert_eq!(value["detail_ref"]["bytes"], 1_107);
        assert_eq!(value["key"], source_detail.key);
        assert_eq!(value["offset"], 0);
        assert_eq!(value["limit"], 2_048);
        assert_eq!(value["applied_limit"], 1_107);
        assert_eq!(value["applied_bytes"], 1_107);
        assert_eq!(value["next_offset"], 1_107);
        assert_eq!(value["remaining_budget_bytes"], 685);
        assert_eq!(value["eof"], true);
        assert_eq!(value["partial"], false);
        assert_eq!(value["budget_limited"], false);
        assert_eq!(value["text"], source);
    }

    #[tokio::test]
    async fn parallel_detail_get_batch_returns_compact_guidance_that_fits_next_request() {
        let dir = tempdir().unwrap();
        let mut config = EngineConfig::new(dir.path());
        let system_overhead = serde_json::to_vec(&Message::system("")).unwrap().len();
        config.system_prompt = "s".repeat(320 - system_overhead);
        let engine = Engine::new(config, Arc::new(TextModel), ToolRegistry::new()).unwrap();
        let manifest = |description: String| {
            serde_json::json!({
                "schema_version": 1,
                "provider": "mako-tools",
                "tools": [{
                    "name": "test__read",
                    "description": description,
                    "input_schema": {"type": "object"},
                    "effect": "read_only",
                    "timeout_ms": 1_000
                }]
            })
            .to_string()
        };
        let base_tools = parse_manifest(&manifest("d".into()), engine.inner.host_tools.clone())
            .unwrap()
            .into_iter()
            .map(|tool| tool.spec().clone())
            .chain(std::iter::once(detail_get_spec()))
            .collect::<Vec<_>>();
        let base_bytes = serde_json::to_vec(&base_tools).unwrap().len();
        let description_bytes = 1 + 4_668 - base_bytes;
        engine
            .register_host_tools(&manifest("d".repeat(description_bytes)))
            .unwrap();
        let tools = engine.inner.tool_specs();
        assert_eq!(serde_json::to_vec(&tools).unwrap().len(), 4_668);

        let options = engine
            .inner
            .resolve_run_options(&RunOptions::default())
            .unwrap();
        let user_overhead = serde_json::to_vec(&Message::user("")).unwrap().len();
        engine
            .inner
            .append(TaskEvent::RunStarted {
                run_id: "run".into(),
                goal: "u".repeat(355 - user_overhead),
                images: Vec::new(),
                run_number: 1,
                run_options: Some(options.clone()),
            })
            .unwrap();
        engine
            .inner
            .append(TaskEvent::TurnStarted { turn_id: 1 })
            .unwrap();
        let source_calls = vec![
            crate::model::ToolCall::new("source-a", "test__read", serde_json::json!({})),
            crate::model::ToolCall::new("source-b", "test__read", serde_json::json!({})),
        ];
        engine
            .inner
            .append(TaskEvent::AssistantAction {
                turn_id: 1,
                text: None,
                tool_calls: source_calls.clone(),
            })
            .unwrap();
        let source_a = engine
            .inner
            .put_detail(DetailKind::Generic, &vec![b'a'; 351])
            .unwrap();
        let source_b = engine
            .inner
            .put_detail(DetailKind::Generic, &vec![b'b'; 666])
            .unwrap();
        for (call, detail) in source_calls.iter().zip([&source_a, &source_b]) {
            engine
                .inner
                .append(TaskEvent::ToolResulted {
                    turn_id: 1,
                    call_id: call.call_id.clone(),
                    detail: detail.clone(),
                    is_error: false,
                    partial: None,
                })
                .unwrap();
        }

        engine
            .inner
            .append(TaskEvent::TurnStarted { turn_id: 2 })
            .unwrap();
        let calls = vec![
            crate::model::ToolCall::new(
                "call_a1529933771f41329fd65796",
                DETAIL_GET_TOOL,
                serde_json::json!({"key": source_a.key, "offset": 0, "limit": 49_152}),
            ),
            crate::model::ToolCall::new(
                "call_a38fb8986c3042b6ba8dc02e",
                DETAIL_GET_TOOL,
                serde_json::json!({"key": source_b.key, "offset": 0, "limit": 49_152}),
            ),
        ];
        assert_eq!(
            serde_json::to_vec(&Message::assistant(None, calls.clone()))
                .unwrap()
                .len(),
            414
        );
        engine
            .inner
            .append(TaskEvent::AssistantAction {
                turn_id: 2,
                text: None,
                tool_calls: calls.clone(),
            })
            .unwrap();

        let batch = Batch {
            turn_id: 2,
            text: None,
            calls_empty: false,
            pending: calls,
        };
        let mut messages = Vec::new();
        let (_control_tx, control_rx) = mpsc::unbounded_channel();
        let mut inbox = ControlInbox::new(control_rx);
        let (event_tx, _event_rx) = mpsc::unbounded_channel();
        let mut emitter = EventEmitter::new("run".into(), event_tx);
        assert!(matches!(
            execute_batch(
                &engine.inner,
                &batch,
                &mut messages,
                &mut inbox,
                &mut emitter,
                &mut HashSet::new(),
            )
            .await
            .unwrap(),
            BatchOutcome::Continue
        ));
        assert_eq!(
            lock(&engine.inner.detail_page_in)
                .get("run")
                .copied()
                .unwrap_or(0),
            0
        );

        let entries = engine.inner.replay().unwrap();
        let results = entries
            .iter()
            .filter_map(|entry| match &entry.event {
                TaskEvent::ToolResulted {
                    turn_id: 2,
                    detail,
                    is_error: true,
                    ..
                } => Some(detail),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(results.len(), 2);
        for detail in results {
            let content = lock(&engine.inner.detailbook).get(&detail.key).unwrap();
            assert_eq!(content.len(), 63);
            let value: Value = serde_json::from_slice(&content).unwrap();
            assert_eq!(value["error"], "parallel_detail_get");
            assert_eq!(value["next"], "request one detail_get");
        }

        engine
            .inner
            .append(TaskEvent::TurnStarted { turn_id: 3 })
            .unwrap();
        let messages = prepare_working_view(
            &engine.inner,
            &emitter,
            "run",
            3,
            &HashSet::new(),
            &tools,
            &options,
        )
        .await
        .unwrap();
        assert!(check_request_budget(&engine.inner, &messages, &tools, &options).is_ok());
        let estimate = engine
            .inner
            .model
            .estimate_request(&messages, &tools, &options)
            .unwrap();
        let upper = estimate
            .estimated_tokens
            .saturating_add(estimate.uncertainty_tokens)
            .saturating_add(u64::from(options.context_profile.safety_margin_tokens));
        let hard = u64::from(
            options.context_profile.effective_context_tokens
                - options.context_profile.reserved_output_tokens,
        );
        assert!(
            hard.saturating_sub(upper) >= 32,
            "parallel detail recovery must retain budget headroom: upper={upper}, hard={hard}"
        );
        assert_eq!(
            messages
                .iter()
                .filter(|message| message.role == "tool")
                .count(),
            2
        );
    }

    #[test]
    fn detail_get_splits_pages_to_fit_desktop_sized_fixed_overhead_and_allows_save() {
        let dir = tempdir().unwrap();
        let mut config = EngineConfig::new(dir.path());
        let system_overhead = serde_json::to_vec(&Message::system("")).unwrap().len();
        config.system_prompt = "s".repeat(320 - system_overhead);
        let engine = Engine::new(config, Arc::new(TextModel), ToolRegistry::new()).unwrap();
        let manifest = |description: String| {
            serde_json::json!({
                "schema_version": 1,
                "provider": "mako-tools",
                "tools": [{
                    "name": "test__read",
                    "description": description,
                    "input_schema": {"type": "object"},
                    "effect": "read_only",
                    "timeout_ms": 1_000
                }]
            })
            .to_string()
        };
        let base_tools = parse_manifest(&manifest("d".into()), engine.inner.host_tools.clone())
            .unwrap()
            .into_iter()
            .map(|tool| tool.spec().clone())
            .chain(std::iter::once(detail_get_spec()))
            .collect::<Vec<_>>();
        let base_bytes = serde_json::to_vec(&base_tools).unwrap().len();
        let description_bytes = 1 + 4_668 - base_bytes;
        engine
            .register_host_tools(&manifest("d".repeat(description_bytes)))
            .unwrap();
        let tools = engine.inner.tool_specs();
        assert_eq!(serde_json::to_vec(&tools).unwrap().len(), 4_668);

        let options = engine
            .inner
            .resolve_run_options(&RunOptions::default())
            .unwrap();
        let user_overhead = serde_json::to_vec(&Message::user("")).unwrap().len();
        engine
            .inner
            .append(TaskEvent::RunStarted {
                run_id: "run".into(),
                goal: "u".repeat(347 - user_overhead),
                images: Vec::new(),
                run_number: 1,
                run_options: Some(options.clone()),
            })
            .unwrap();
        engine
            .inner
            .append(TaskEvent::TurnStarted { turn_id: 1 })
            .unwrap();
        engine
            .inner
            .append(TaskEvent::AssistantAction {
                turn_id: 1,
                text: None,
                tool_calls: vec![crate::model::ToolCall::new(
                    "call-source",
                    "test__read",
                    serde_json::json!({}),
                )],
            })
            .unwrap();
        let source = "p".repeat(1_107);
        let source_detail = engine
            .inner
            .put_detail(DetailKind::Generic, source.as_bytes())
            .unwrap();
        engine
            .inner
            .append(TaskEvent::ToolResulted {
                turn_id: 1,
                call_id: "call-source".into(),
                detail: source_detail.clone(),
                is_error: false,
                partial: None,
            })
            .unwrap();

        let mut offset = 0u64;
        let mut turn_id = 2u32;
        let mut pages = 0usize;
        let mut saw_partial = false;
        while offset < source_detail.bytes {
            let call_id = format!("call-page-{pages}");
            engine
                .inner
                .append(TaskEvent::TurnStarted { turn_id })
                .unwrap();
            let args = serde_json::json!({
                "key": source_detail.key,
                "offset": offset,
                "limit": 2_048
            });
            engine
                .inner
                .append(TaskEvent::AssistantAction {
                    turn_id,
                    text: None,
                    tool_calls: vec![crate::model::ToolCall::new(
                        &call_id,
                        DETAIL_GET_TOOL,
                        args.clone(),
                    )],
                })
                .unwrap();
            let page = execute_detail_get_for_call(&engine.inner, "run", Some(&call_id), &args);
            assert!(!page.is_error, "{}", String::from_utf8_lossy(&page.content));
            let value: Value = serde_json::from_slice(&page.content).unwrap();
            let applied = value["applied_bytes"].as_u64().unwrap();
            assert!(applied > 0);
            assert_eq!(value["detail_ref"]["key"], source_detail.key);
            assert_eq!(value["offset"], offset);
            assert_eq!(value["limit"], 2_048);
            assert_eq!(value["next_offset"], offset + applied);
            assert_eq!(value["partial"], !value["eof"].as_bool().unwrap());
            if value["partial"] == true {
                assert_eq!(value["budget_limited"], true);
                saw_partial = true;
            }
            let detail = engine.inner.put_detail(page.kind, &page.content).unwrap();
            engine
                .inner
                .append(TaskEvent::ToolResulted {
                    turn_id,
                    call_id,
                    detail,
                    is_error: false,
                    partial: None,
                })
                .unwrap();
            offset += applied;
            turn_id += 1;
            pages += 1;
            assert!(
                pages <= 15,
                "paging must leave turns for save and final reply (offset={offset}, applied={applied})"
            );
        }
        assert!(
            pages > 1,
            "the Desktop-sized view should require partial pages"
        );
        assert!(saw_partial);
        assert_eq!(offset, 1_107);

        engine
            .inner
            .append(TaskEvent::TurnStarted { turn_id })
            .unwrap();
        engine
            .inner
            .append(TaskEvent::AssistantAction {
                turn_id,
                text: None,
                tool_calls: vec![crate::model::ToolCall::new(
                    "call-save",
                    "test__read",
                    serde_json::json!({}),
                )],
            })
            .unwrap();
        let save_detail = engine
            .inner
            .put_detail(DetailKind::Generic, br#"{"saved":true}"#)
            .unwrap();
        engine
            .inner
            .append(TaskEvent::ToolResulted {
                turn_id,
                call_id: "call-save".into(),
                detail: save_detail,
                is_error: false,
                partial: None,
            })
            .unwrap();
        engine
            .inner
            .append(TaskEvent::TurnStarted {
                turn_id: turn_id + 1,
            })
            .unwrap();
        let entries = engine.inner.replay().unwrap();
        let messages = (1..=6)
            .rev()
            .find_map(|keep_turns| {
                fitting_working_view(
                    &engine.inner,
                    &entries,
                    &HashSet::new(),
                    keep_turns,
                    &tools,
                    &options,
                )
                .unwrap()
            })
            .expect("the post-read save protocol should fit the default budget");
        assert!(check_request_budget(&engine.inner, &messages, &tools, &options).is_ok());
        assert!(messages
            .iter()
            .any(|message| message.tool_call_id.as_deref() == Some("call-save")));
    }
}
