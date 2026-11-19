//! Append-only task journal.
//!
//! The journal is a JSON Lines file. Every line is a [`Journaled`] value with
//! a monotonic sequence number. A crash can leave the final line incomplete;
//! opening the journal truncates that tail (and records a warning) while a
//! corrupt line anywhere else is a hard error.

use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::event::{Decision, RunStatus};
use crate::model::{Message, ModelUsage, ResolvedRunOptions};
use crate::taskmemo::detailbook::DetailRef;
use crate::taskmemo::types::{ImageSource, ToolCall};
use crate::tools::ToolEffect;
use crate::tools::ToolSpec;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PartialDetail {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub original_bytes: Option<u64>,
    pub retained_bytes: u64,
    pub reason: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SeqRange {
    pub start: u64,
    pub end: u64,
}

/// A journal entry with its position in the append-only log.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Journaled {
    pub seq: u64,
    pub event: TaskEvent,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelRequestPurpose {
    Advance,
    Compaction,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelAttemptState {
    InProgress,
    Succeeded,
    Failed,
    Cancelled,
    TimedOut,
}

/// Latest-known cumulative provider usage for one physical transport attempt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelUsageSnapshot {
    pub run_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<u32>,
    pub request_id: String,
    pub attempt_id: String,
    pub attempt_index: u32,
    pub purpose: ModelRequestPurpose,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    pub state: ModelAttemptState,
    pub revision: u32,
    pub provider_usage_final: bool,
    pub usage: ModelUsage,
}

/// Facts that belong to the task line.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum TaskEvent {
    ModelRoute {
        #[serde(flatten)]
        route: crate::event::ModelRouteRecord,
    },
    RunStarted {
        run_id: String,
        goal: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        images: Vec<ImageSource>,
        run_number: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        run_options: Option<ResolvedRunOptions>,
    },
    TurnStarted {
        turn_id: u32,
    },
    /// The complete model response batch. This must be appended before any
    /// tool in the batch is executed, so a crash cannot lose the remaining
    /// pending calls.
    AssistantAction {
        turn_id: u32,
        text: Option<String>,
        tool_calls: Vec<ToolCall>,
    },
    ConfirmationDecision {
        turn_id: u32,
        call_id: String,
        decision: Decision,
    },
    /// A user message injected into the running run (steering). It is the
    /// user input for the step identified by `turn_id`, recorded between two
    /// batches so replay restores it as that step's user message. See v6
    /// design §3. Like `EscapeHatchUsed` it carries no DetailRef and is a
    /// transparent marker to the batch-folding consumers.
    Steered {
        turn_id: u32,
        text: String,
    },
    EscapeHatchUsed {
        turn_id: u32,
        call_id: String,
        tool: String,
        reason: String,
        decision: Decision,
    },
    ToolResulted {
        turn_id: u32,
        call_id: String,
        detail: DetailRef,
        is_error: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        partial: Option<PartialDetail>,
    },
    /// Exact secret-free request envelope sent to the model. It is audit
    /// state only and never re-authorizes tools during replay.
    RequestSnapshot {
        run_id: String,
        turn_id: u32,
        #[serde(default)]
        request_id: String,
        source_upto_seq: u64,
        request_sha256: String,
        messages: Vec<Message>,
        tools: Vec<ToolSpec>,
        run_options: ResolvedRunOptions,
    },
    ModelUsageSnapshot {
        #[serde(flatten)]
        snapshot: ModelUsageSnapshot,
    },
    ContextCompacted {
        version: u32,
        compaction_id: String,
        for_run_id: String,
        covered_seq: SeqRange,
        summary: String,
        source_detail_refs: Vec<DetailRef>,
        estimator_id: String,
        summary_generation: u32,
    },
    ContextCompactionFailed {
        for_run_id: String,
        candidate_seq: SeqRange,
        reason: String,
        fallback: String,
    },
    /// Durable dispatch boundary. Once present without ToolResulted, the
    /// external outcome may be unknown after crash/cancel/timeout.
    ToolExecutionStarted {
        turn_id: u32,
        call_id: String,
        operation_id: String,
        effect: ToolEffect,
        idempotent: bool,
    },
    FinalAnswer {
        text: String,
    },
    RunFinished {
        status: RunStatus,
        reason: Option<String>,
    },
}

/// A completed action, folded from an `AssistantAction` + `ToolResulted` pair.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ActionRecord {
    pub turn_id: u32,
    pub call_id: String,
    pub tool: String,
    pub detail: DetailRef,
    pub is_error: bool,
}

/// The current truth derived from replaying the journal.
///
/// This is a read-only materialized view; it is never persisted alongside the
/// journal. `turns` is the turn of the current run (the journal uses a
/// task-global monotonic `turn_id`).
#[derive(Debug, Clone, PartialEq)]
pub struct TaskView {
    pub goal: Option<String>,
    pub status: RunStatus,
    pub last_seq: u64,
    pub turns: u32,
    pub actions: Vec<ActionRecord>,
    pub pending_calls: Vec<ToolCall>,
    pub done: Option<String>,
}

impl Default for TaskView {
    fn default() -> Self {
        Self {
            goal: None,
            status: RunStatus::Idle,
            last_seq: 0,
            turns: 0,
            actions: Vec::new(),
            pending_calls: Vec::new(),
            done: None,
        }
    }
}

impl TaskView {
    pub fn from_journal(entries: &[Journaled]) -> Self {
        let mut view = Self::default();
        let mut call_names: HashMap<String, String> = HashMap::new();

        for entry in entries {
            view.last_seq = entry.seq;
            match &entry.event {
                TaskEvent::RunStarted { goal, .. } => {
                    view.goal = Some(goal.clone());
                    view.status = RunStatus::Running;
                    view.turns = 0;
                    view.done = None;
                    view.pending_calls.clear();
                }
                TaskEvent::TurnStarted { .. } => {
                    view.turns += 1;
                }
                TaskEvent::AssistantAction { tool_calls, .. } => {
                    // A new model batch replaces the previous pending batch.
                    // In a valid journal the previous batch is already
                    // resolved before the next AssistantAction is appended.
                    view.pending_calls = tool_calls.clone();
                    for call in tool_calls {
                        call_names.insert(call.call_id.clone(), call.name.clone());
                    }
                }
                TaskEvent::ConfirmationDecision { .. }
                | TaskEvent::Steered { .. }
                | TaskEvent::EscapeHatchUsed { .. }
                | TaskEvent::RequestSnapshot { .. }
                | TaskEvent::ModelUsageSnapshot { .. }
                | TaskEvent::ModelRoute { .. }
                | TaskEvent::ContextCompacted { .. }
                | TaskEvent::ContextCompactionFailed { .. }
                | TaskEvent::ToolExecutionStarted { .. } => {}
                TaskEvent::ToolResulted {
                    turn_id,
                    call_id,
                    detail,
                    is_error,
                    ..
                } => {
                    view.pending_calls
                        .retain(|call| call.call_id.as_str() != call_id.as_str());
                    view.actions.push(ActionRecord {
                        turn_id: *turn_id,
                        call_id: call_id.clone(),
                        tool: call_names.get(call_id).cloned().unwrap_or_default(),
                        detail: detail.clone(),
                        is_error: *is_error,
                    });
                }
                TaskEvent::FinalAnswer { text } => {
                    view.done = Some(text.clone());
                    view.status = RunStatus::Done;
                }
                TaskEvent::RunFinished { status, .. } => {
                    view.status = *status;
                }
            }
        }

        view
    }
}

/// Append-only journal contract.
pub trait TaskLine {
    /// Append one event, fsync it, and return its sequence number.
    fn append(&mut self, event: TaskEvent) -> Result<u64, TaskLineError>;

    /// Replay all valid entries. A truncated final line is ignored.
    fn replay(&self) -> Result<Vec<Journaled>, TaskLineError>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TaskLineWarning {
    /// The final line was incomplete and has been (or will be) truncated.
    TruncatedTail { bytes: usize },
}

#[derive(Debug, Clone, PartialEq)]
pub struct ReplayReport {
    pub entries: Vec<Journaled>,
    pub warnings: Vec<TaskLineWarning>,
    /// Number of bytes covered by complete, valid lines.
    pub valid_len: u64,
}

#[derive(Debug, Error)]
pub enum TaskLineError {
    #[error("task_busy: task directory already has an active writer: {path:?}")]
    TaskBusy { path: PathBuf },

    #[error("persistence_unknown: journal durability is unknown at {path:?}: {detail}")]
    PersistenceUnknown { path: PathBuf, detail: String },

    #[error("taskline is read-only: {path:?}")]
    ReadOnly { path: PathBuf },

    #[error("import_incomplete: task directory contains an unfinished import: {path:?}")]
    ImportIncomplete { path: PathBuf },

    #[error("taskline I/O error at {path:?}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("failed to serialize task event: {0}")]
    Serialize(#[from] serde_json::Error),

    #[error("corrupt taskline line {line}: {source}")]
    CorruptLine {
        line: usize,
        #[source]
        source: serde_json::Error,
    },

    #[error("non-monotonic seq at line {line}: expected {expected}, got {actual}")]
    NonMonotonicSeq {
        line: usize,
        expected: u64,
        actual: u64,
    },
}

pub(crate) const TASKDIR_LOCK_FILE: &str = ".mako-task.lock";
pub(crate) const IMPORT_INCOMPLETE_FILE: &str = ".mako-import-incomplete";

/// Exclusive OS-backed lease for all mutations within one task directory.
/// Closing the file (including process death) releases the lock.
#[derive(Debug)]
pub(crate) struct TaskDirLease {
    taskdir: PathBuf,
    _file: File,
}

impl TaskDirLease {
    pub(crate) fn try_acquire(taskdir: impl Into<PathBuf>) -> Result<Arc<Self>, TaskLineError> {
        let taskdir = taskdir.into();
        fs::create_dir_all(&taskdir).map_err(|e| io_error(&taskdir, e))?;
        let lock_path = taskdir.join(TASKDIR_LOCK_FILE);
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&lock_path)
            .map_err(|e| io_error(&lock_path, e))?;
        match file.try_lock() {
            Ok(()) => Ok(Arc::new(Self {
                taskdir,
                _file: file,
            })),
            Err(std::fs::TryLockError::WouldBlock) => {
                Err(TaskLineError::TaskBusy { path: taskdir })
            }
            Err(std::fs::TryLockError::Error(err)) => Err(io_error(&lock_path, err)),
        }
    }
}

/// Filesystem-backed JSONL journal: `<taskdir>/taskline.jsonl`.
#[derive(Debug)]
pub struct FsTaskLine {
    path: PathBuf,
    file: Option<File>,
    lease: Option<Arc<TaskDirLease>>,
    next_seq: u64,
    warnings: Vec<TaskLineWarning>,
    persistence_unknown: Option<String>,
    #[cfg(test)]
    append_fault: Option<AppendFault>,
}

impl FsTaskLine {
    pub fn new(taskdir: impl Into<PathBuf>) -> Result<Self, TaskLineError> {
        let taskdir = taskdir.into();
        let lease = TaskDirLease::try_acquire(&taskdir)?;
        let marker = taskdir.join(IMPORT_INCOMPLETE_FILE);
        if marker.exists() {
            return Err(TaskLineError::ImportIncomplete { path: marker });
        }
        Self::new_with_lease(taskdir, lease)
    }

    pub(crate) fn new_with_lease(
        taskdir: impl Into<PathBuf>,
        lease: Arc<TaskDirLease>,
    ) -> Result<Self, TaskLineError> {
        let taskdir = taskdir.into();
        debug_assert_eq!(lease.taskdir, taskdir);
        let path = taskdir.join("taskline.jsonl");

        let mut warnings = Vec::new();
        let mut next_seq = 1;

        if path.exists() {
            let bytes = fs::read(&path).map_err(|e| io_error(&path, e))?;
            let report = parse_journal(&bytes, true)?;
            next_seq = report
                .entries
                .last()
                .map(|entry| entry.seq + 1)
                .unwrap_or(1);
            warnings = report.warnings;

            if !warnings.is_empty() {
                let file = OpenOptions::new()
                    .write(true)
                    .open(&path)
                    .map_err(|e| io_error(&path, e))?;
                file.set_len(report.valid_len).map_err(|e| {
                    persistence_unknown(&path, format!("tail repair truncation failed: {e}"))
                })?;
                file.sync_all().map_err(|e| {
                    persistence_unknown(&path, format!("tail repair sync_all failed: {e}"))
                })?;
            }
        }

        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .map_err(|e| io_error(&path, e))?;

        Ok(Self {
            path,
            file: Some(file),
            lease: Some(lease),
            next_seq,
            warnings,
            persistence_unknown: None,
            #[cfg(test)]
            append_fault: None,
        })
    }

    /// Open a non-mutating view of a journal without taking the writer lease.
    pub fn open_read_only(taskdir: impl Into<PathBuf>) -> Result<Self, TaskLineError> {
        let path = taskdir.into().join("taskline.jsonl");
        let report = match fs::read(&path) {
            Ok(bytes) => parse_journal(&bytes, true)?,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => ReplayReport {
                entries: Vec::new(),
                warnings: Vec::new(),
                valid_len: 0,
            },
            Err(err) => return Err(io_error(&path, err)),
        };
        let next_seq = report
            .entries
            .last()
            .map(|entry| entry.seq + 1)
            .unwrap_or(1);
        Ok(Self {
            path,
            file: None,
            lease: None,
            next_seq,
            warnings: report.warnings,
            persistence_unknown: None,
            #[cfg(test)]
            append_fault: None,
        })
    }

    pub(crate) fn lease(&self) -> Arc<TaskDirLease> {
        self.lease
            .as_ref()
            .expect("writable taskline must own a task-directory lease")
            .clone()
    }

    pub fn ensure_healthy(&self) -> Result<(), TaskLineError> {
        match &self.persistence_unknown {
            Some(detail) => Err(TaskLineError::PersistenceUnknown {
                path: self.path.clone(),
                detail: detail.clone(),
            }),
            None => Ok(()),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn next_seq(&self) -> u64 {
        self.next_seq
    }

    pub fn warnings(&self) -> &[TaskLineWarning] {
        &self.warnings
    }

    /// Replay with the truncation warning and the valid byte length.
    pub fn replay_report(&self) -> Result<ReplayReport, TaskLineError> {
        match fs::read(&self.path) {
            Ok(bytes) => parse_journal(&bytes, true),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(ReplayReport {
                entries: Vec::new(),
                warnings: Vec::new(),
                valid_len: 0,
            }),
            Err(err) => Err(io_error(&self.path, err)),
        }
    }

    fn poison(&mut self, detail: impl Into<String>) -> TaskLineError {
        let detail = detail.into();
        self.persistence_unknown = Some(detail.clone());
        TaskLineError::PersistenceUnknown {
            path: self.path.clone(),
            detail,
        }
    }

    #[cfg(test)]
    pub(crate) fn inject_append_fault(&mut self, fault: AppendFault) {
        self.append_fault = Some(fault);
    }
}

#[cfg(test)]
#[derive(Debug, Clone, Copy)]
pub(crate) enum AppendFault {
    PartialWrite,
    Sync,
}

impl TaskLine for FsTaskLine {
    fn append(&mut self, event: TaskEvent) -> Result<u64, TaskLineError> {
        self.ensure_healthy()?;
        if self.file.is_none() {
            return Err(TaskLineError::ReadOnly {
                path: self.path.clone(),
            });
        }
        let seq = self.next_seq;
        let mut line = serde_json::to_vec(&Journaled { seq, event })?;
        line.push(b'\n');

        #[cfg(test)]
        if let Some(fault) = self.append_fault.take() {
            match fault {
                AppendFault::PartialWrite => {
                    let partial_len = (line.len() / 2).max(1);
                    if let Err(err) = self.file.as_mut().unwrap().write_all(&line[..partial_len]) {
                        return Err(self.poison(format!("partial write failed: {err}")));
                    }
                    return Err(self.poison("injected partial write failure"));
                }
                AppendFault::Sync => {
                    if let Err(err) = self.file.as_mut().unwrap().write_all(&line) {
                        return Err(self.poison(format!("write failed: {err}")));
                    }
                    return Err(self.poison("injected sync_all failure"));
                }
            }
        }

        if let Err(err) = self.file.as_mut().unwrap().write_all(&line) {
            return Err(self.poison(format!("write failed: {err}")));
        }
        if let Err(err) = self.file.as_ref().unwrap().sync_all() {
            return Err(self.poison(format!("sync_all failed: {err}")));
        }

        self.next_seq += 1;
        Ok(seq)
    }

    fn replay(&self) -> Result<Vec<Journaled>, TaskLineError> {
        self.replay_report().map(|report| report.entries)
    }
}

fn parse_journal(bytes: &[u8], allow_tail_truncation: bool) -> Result<ReplayReport, TaskLineError> {
    let mut entries = Vec::new();
    let mut warnings = Vec::new();
    let mut valid_len = 0usize;
    let mut offset = 0usize;
    let mut line_no = 0usize;
    let mut expected_seq = 1u64;

    while offset < bytes.len() {
        line_no += 1;
        let rest = &bytes[offset..];
        let newline = rest.iter().position(|b| *b == b'\n');
        let (line, consumed, had_newline) = match newline {
            Some(pos) => (&rest[..pos], pos + 1, true),
            None => (rest, rest.len(), false),
        };

        if line.is_empty() {
            offset += consumed;
            valid_len = offset;
            continue;
        }

        // A durable JSONL record always ends in a newline. If the final line
        // lacks one, the writer was interrupted before the record boundary was
        // committed, even when the bytes happen to form valid JSON.
        if !had_newline && allow_tail_truncation {
            warnings.push(TaskLineWarning::TruncatedTail { bytes: line.len() });
            break;
        }

        match serde_json::from_slice::<Journaled>(line) {
            Ok(entry) => {
                if entry.seq != expected_seq {
                    return Err(TaskLineError::NonMonotonicSeq {
                        line: line_no,
                        expected: expected_seq,
                        actual: entry.seq,
                    });
                }
                expected_seq += 1;
                entries.push(entry);
                offset += consumed;
                valid_len = offset;
            }
            Err(err) => {
                if !had_newline && allow_tail_truncation {
                    warnings.push(TaskLineWarning::TruncatedTail { bytes: line.len() });
                    break;
                }
                return Err(TaskLineError::CorruptLine {
                    line: line_no,
                    source: err,
                });
            }
        }
    }

    Ok(ReplayReport {
        entries,
        warnings,
        valid_len: valid_len as u64,
    })
}

fn io_error(path: &Path, source: std::io::Error) -> TaskLineError {
    TaskLineError::Io {
        path: path.to_path_buf(),
        source,
    }
}

fn persistence_unknown(path: &Path, detail: impl Into<String>) -> TaskLineError {
    TaskLineError::PersistenceUnknown {
        path: path.to_path_buf(),
        detail: detail.into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::taskmemo::detailbook::DetailKind;
    use serde_json::json;
    use std::process::Command;
    use std::thread;
    use std::time::{Duration, Instant};
    use tempfile::tempdir;

    fn detail() -> DetailRef {
        DetailRef {
            key: "a".repeat(64),
            bytes: 3,
            kind: DetailKind::ShellOutput,
        }
    }

    fn tool_call(call_id: &str) -> ToolCall {
        ToolCall {
            call_id: call_id.to_owned(),
            name: "write_file".to_owned(),
            args: json!({ "path": "out.txt" }),
        }
    }

    #[test]
    fn append_assigns_monotonic_seq_and_replays() {
        let dir = tempdir().unwrap();
        let mut line = FsTaskLine::new(dir.path()).unwrap();

        let first = line
            .append(TaskEvent::RunStarted {
                run_id: "run-1".into(),
                goal: "fix it".into(),
                images: Vec::new(),
                run_number: 1,
                run_options: None,
            })
            .unwrap();
        let second = line.append(TaskEvent::TurnStarted { turn_id: 1 }).unwrap();

        assert_eq!(first, 1);
        assert_eq!(second, 2);
        let entries = line.replay().unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].seq, 1);
        assert_eq!(entries[1].seq, 2);
        assert!(matches!(&entries[0].event, TaskEvent::RunStarted { .. }));
    }

    #[test]
    fn reopening_continues_the_sequence() {
        let dir = tempdir().unwrap();
        {
            let mut line = FsTaskLine::new(dir.path()).unwrap();
            line.append(TaskEvent::TurnStarted { turn_id: 1 }).unwrap();
        }
        let mut line = FsTaskLine::new(dir.path()).unwrap();
        let seq = line.append(TaskEvent::TurnStarted { turn_id: 2 }).unwrap();
        assert_eq!(seq, 2);
    }

    #[test]
    fn partial_write_poisons_writer_and_reopen_repairs_tail() {
        let dir = tempdir().unwrap();
        let mut line = FsTaskLine::new(dir.path()).unwrap();
        line.inject_append_fault(AppendFault::PartialWrite);

        assert!(matches!(
            line.append(TaskEvent::TurnStarted { turn_id: 1 }),
            Err(TaskLineError::PersistenceUnknown { .. })
        ));
        assert!(matches!(
            line.append(TaskEvent::TurnStarted { turn_id: 2 }),
            Err(TaskLineError::PersistenceUnknown { .. })
        ));
        drop(line);

        let mut reopened = FsTaskLine::new(dir.path()).unwrap();
        assert_eq!(reopened.next_seq(), 1);
        assert!(reopened
            .warnings()
            .iter()
            .any(|warning| matches!(warning, TaskLineWarning::TruncatedTail { .. })));
        assert_eq!(
            reopened
                .append(TaskEvent::TurnStarted { turn_id: 1 })
                .unwrap(),
            1
        );
    }

    #[test]
    fn completed_line_with_sync_failure_stays_poisoned_until_reopen() {
        let dir = tempdir().unwrap();
        let mut line = FsTaskLine::new(dir.path()).unwrap();
        line.append(TaskEvent::TurnStarted { turn_id: 1 }).unwrap();
        line.inject_append_fault(AppendFault::Sync);

        assert!(matches!(
            line.append(TaskEvent::TurnStarted { turn_id: 2 }),
            Err(TaskLineError::PersistenceUnknown { .. })
        ));
        assert_eq!(line.next_seq(), 2);
        assert!(matches!(
            line.append(TaskEvent::TurnStarted { turn_id: 3 }),
            Err(TaskLineError::PersistenceUnknown { .. })
        ));
        drop(line);

        let mut reopened = FsTaskLine::new(dir.path()).unwrap();
        assert_eq!(reopened.replay().unwrap().len(), 2);
        assert_eq!(
            reopened
                .append(TaskEvent::TurnStarted { turn_id: 3 })
                .unwrap(),
            3
        );
    }

    #[test]
    fn writer_lease_blocks_same_process_but_not_read_only_replay() {
        let dir = tempdir().unwrap();
        let writer = FsTaskLine::new(dir.path()).unwrap();

        assert!(matches!(
            FsTaskLine::new(dir.path()),
            Err(TaskLineError::TaskBusy { .. })
        ));
        assert!(FsTaskLine::open_read_only(dir.path())
            .unwrap()
            .replay()
            .is_ok());

        drop(writer);
        assert!(FsTaskLine::new(dir.path()).is_ok());
    }

    #[test]
    fn unfinished_import_marker_fails_closed() {
        let dir = tempdir().unwrap();
        fs::write(dir.path().join(IMPORT_INCOMPLETE_FILE), b"incomplete").unwrap();
        assert!(matches!(
            FsTaskLine::new(dir.path()),
            Err(TaskLineError::ImportIncomplete { .. })
        ));
        assert!(FsTaskLine::open_read_only(dir.path()).is_ok());
    }

    #[test]
    fn process_death_releases_cross_process_writer_lease() {
        let dir = tempdir().unwrap();
        let ready = dir.path().join("holder-ready");
        let mut child = Command::new(std::env::current_exe().unwrap())
            .arg("--exact")
            .arg("taskmemo::taskline::tests::lock_holder_process")
            .arg("--ignored")
            .env("MAKO_LOCK_TEST_TASKDIR", dir.path())
            .spawn()
            .unwrap();

        let deadline = Instant::now() + Duration::from_secs(5);
        while !ready.exists() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(20));
        }
        assert!(ready.exists(), "lock-holder child did not become ready");
        assert!(matches!(
            FsTaskLine::new(dir.path()),
            Err(TaskLineError::TaskBusy { .. })
        ));

        child.kill().unwrap();
        child.wait().unwrap();
        assert!(FsTaskLine::new(dir.path()).is_ok());
    }

    #[test]
    #[ignore]
    fn lock_holder_process() {
        let Some(taskdir) = std::env::var_os("MAKO_LOCK_TEST_TASKDIR") else {
            return;
        };
        let taskdir = PathBuf::from(taskdir);
        let _writer = FsTaskLine::new(&taskdir).unwrap();
        fs::write(taskdir.join("holder-ready"), b"ready").unwrap();
        thread::sleep(Duration::from_secs(30));
    }

    #[test]
    fn view_keeps_pending_calls_after_partial_batch() {
        let dir = tempdir().unwrap();
        let mut line = FsTaskLine::new(dir.path()).unwrap();
        line.append(TaskEvent::RunStarted {
            run_id: "run-1".into(),
            goal: "edit files".into(),
            images: Vec::new(),
            run_number: 1,
            run_options: None,
        })
        .unwrap();
        line.append(TaskEvent::TurnStarted { turn_id: 1 }).unwrap();
        line.append(TaskEvent::AssistantAction {
            turn_id: 1,
            text: Some("working".into()),
            tool_calls: vec![tool_call("c1"), tool_call("c2"), tool_call("c3")],
        })
        .unwrap();
        for call_id in ["c1", "c2"] {
            line.append(TaskEvent::ToolResulted {
                turn_id: 1,
                call_id: call_id.into(),
                detail: detail(),
                is_error: false,
                partial: None,
            })
            .unwrap();
        }

        let view = TaskView::from_journal(&line.replay().unwrap());
        assert_eq!(view.goal.as_deref(), Some("edit files"));
        assert_eq!(view.status, RunStatus::Running);
        assert_eq!(view.turns, 1);
        assert_eq!(view.actions.len(), 2);
        assert_eq!(view.pending_calls.len(), 1);
        assert_eq!(view.pending_calls[0].call_id, "c3");
    }

    #[test]
    fn final_answer_marks_task_done() {
        let dir = tempdir().unwrap();
        let mut line = FsTaskLine::new(dir.path()).unwrap();
        line.append(TaskEvent::RunStarted {
            run_id: "run-1".into(),
            goal: "finish".into(),
            images: Vec::new(),
            run_number: 1,
            run_options: None,
        })
        .unwrap();
        line.append(TaskEvent::FinalAnswer {
            text: "done".into(),
        })
        .unwrap();
        line.append(TaskEvent::RunFinished {
            status: RunStatus::Done,
            reason: None,
        })
        .unwrap();

        let view = TaskView::from_journal(&line.replay().unwrap());
        assert_eq!(view.done.as_deref(), Some("done"));
        assert_eq!(view.status, RunStatus::Done);
    }

    #[test]
    fn run_finished_cancelled_is_reflected_in_view() {
        let dir = tempdir().unwrap();
        let mut line = FsTaskLine::new(dir.path()).unwrap();
        line.append(TaskEvent::RunStarted {
            run_id: "run-1".into(),
            goal: "stop".into(),
            images: Vec::new(),
            run_number: 1,
            run_options: None,
        })
        .unwrap();
        line.append(TaskEvent::RunFinished {
            status: RunStatus::Cancelled,
            reason: Some("user".into()),
        })
        .unwrap();

        let view = TaskView::from_journal(&line.replay().unwrap());
        assert_eq!(view.status, RunStatus::Cancelled);
    }

    #[test]
    fn incomplete_tail_is_truncated_on_open() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("taskline.jsonl");
        let first = Journaled {
            seq: 1,
            event: TaskEvent::TurnStarted { turn_id: 1 },
        };
        let mut raw = serde_json::to_vec(&first).unwrap();
        raw.push(b'\n');
        raw.extend_from_slice(b"{\"seq\":2,\"event\":");
        fs::write(&path, raw).unwrap();

        let mut line = FsTaskLine::new(dir.path()).unwrap();
        assert!(line
            .warnings()
            .iter()
            .any(|warning| matches!(warning, TaskLineWarning::TruncatedTail { .. })));
        assert_eq!(line.replay().unwrap().len(), 1);

        let seq = line.append(TaskEvent::TurnStarted { turn_id: 2 }).unwrap();
        assert_eq!(seq, 2);
        assert_eq!(line.replay().unwrap().len(), 2);
    }

    #[test]
    fn corrupt_non_tail_line_is_an_error() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("taskline.jsonl");
        let first = Journaled {
            seq: 1,
            event: TaskEvent::TurnStarted { turn_id: 1 },
        };
        let third = Journaled {
            seq: 3,
            event: TaskEvent::TurnStarted { turn_id: 3 },
        };
        let raw = format!(
            "{}\nnot-json\n{}\n",
            serde_json::to_string(&first).unwrap(),
            serde_json::to_string(&third).unwrap()
        );
        fs::write(&path, raw).unwrap();

        assert!(matches!(
            FsTaskLine::new(dir.path()),
            Err(TaskLineError::CorruptLine { .. })
        ));
    }

    #[test]
    fn sequence_gap_is_an_error() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("taskline.jsonl");
        let first = Journaled {
            seq: 1,
            event: TaskEvent::TurnStarted { turn_id: 1 },
        };
        let third = Journaled {
            seq: 3,
            event: TaskEvent::TurnStarted { turn_id: 3 },
        };
        let raw = format!(
            "{}\n{}\n",
            serde_json::to_string(&first).unwrap(),
            serde_json::to_string(&third).unwrap()
        );
        fs::write(&path, raw).unwrap();

        assert!(matches!(
            FsTaskLine::new(dir.path()),
            Err(TaskLineError::NonMonotonicSeq { .. })
        ));
    }

    #[test]
    fn journal_contains_references_not_raw_tool_output() {
        let dir = tempdir().unwrap();
        let mut line = FsTaskLine::new(dir.path()).unwrap();
        line.append(TaskEvent::AssistantAction {
            turn_id: 1,
            text: None,
            tool_calls: vec![tool_call("c1")],
        })
        .unwrap();
        line.append(TaskEvent::ToolResulted {
            turn_id: 1,
            call_id: "c1".into(),
            detail: detail(),
            is_error: false,
            partial: None,
        })
        .unwrap();

        let raw = fs::read_to_string(line.path()).unwrap();
        assert!(!raw.contains("raw result that must stay in DetailBook"));
    }

    #[test]
    fn empty_journal_has_idle_view() {
        let dir = tempdir().unwrap();
        let line = FsTaskLine::new(dir.path()).unwrap();
        let view = TaskView::from_journal(&line.replay().unwrap());

        assert_eq!(view.status, RunStatus::Idle);
        assert_eq!(view.goal, None);
        assert_eq!(view.turns, 0);
        assert_eq!(view.last_seq, 0);
    }
}
