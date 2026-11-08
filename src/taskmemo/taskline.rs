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

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::event::{Decision, RunStatus};
use crate::model::ResolvedRunOptions;
use crate::taskmemo::detailbook::DetailRef;
use crate::taskmemo::types::{ImageSource, ToolCall};

/// A journal entry with its position in the append-only log.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Journaled {
    pub seq: u64,
    pub event: TaskEvent,
}

/// Facts that belong to the task line.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum TaskEvent {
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
                | TaskEvent::EscapeHatchUsed { .. } => {}
                TaskEvent::ToolResulted {
                    turn_id,
                    call_id,
                    detail,
                    is_error,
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

/// Filesystem-backed JSONL journal: `<taskdir>/taskline.jsonl`.
#[derive(Debug)]
pub struct FsTaskLine {
    path: PathBuf,
    file: File,
    next_seq: u64,
    warnings: Vec<TaskLineWarning>,
}

impl FsTaskLine {
    pub fn new(taskdir: impl Into<PathBuf>) -> Result<Self, TaskLineError> {
        let taskdir = taskdir.into();
        fs::create_dir_all(&taskdir).map_err(|e| io_error(&taskdir, e))?;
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
                file.set_len(report.valid_len)
                    .map_err(|e| io_error(&path, e))?;
                file.sync_all().map_err(|e| io_error(&path, e))?;
            }
        }

        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .map_err(|e| io_error(&path, e))?;

        Ok(Self {
            path,
            file,
            next_seq,
            warnings,
        })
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
}

impl TaskLine for FsTaskLine {
    fn append(&mut self, event: TaskEvent) -> Result<u64, TaskLineError> {
        let seq = self.next_seq;
        let mut line = serde_json::to_vec(&Journaled { seq, event })?;
        line.push(b'\n');

        self.file
            .write_all(&line)
            .map_err(|e| io_error(&self.path, e))?;
        self.file.sync_all().map_err(|e| io_error(&self.path, e))?;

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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::taskmemo::detailbook::DetailKind;
    use serde_json::json;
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
