//! Stable conversation projection derived from TaskLine facts.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};

use crate::event::RunStatus;
use crate::taskmemo::detailbook::DetailRef;
use crate::taskmemo::taskline::{Journaled, PartialDetail, TaskEvent};
use crate::taskmemo::types::{ImageSource, ToolCall};
use crate::taskmemo::usage::{project_usage, TaskUsageView, UsageProjectionError};

pub const MAX_CONVERSATION_PAGE_ITEMS: usize = 1_000;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ConversationPage {
    pub items: Vec<ConversationItem>,
    /// Exclusive journal cursor for the next request.
    pub next_cursor: u64,
    /// True when journal facts remain after `next_cursor`.
    pub has_more: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<TaskUsageView>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ConversationItem {
    User {
        cursor: u64,
        run_id: Option<String>,
        turn_id: Option<u32>,
        text: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        images: Vec<ImageSource>,
    },
    Assistant {
        cursor: u64,
        run_id: Option<String>,
        turn_id: Option<u32>,
        text: Option<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        tool_calls: Vec<ToolCall>,
    },
    Tool {
        cursor: u64,
        run_id: Option<String>,
        turn_id: u32,
        call_id: String,
        tool: Option<String>,
        detail: DetailRef,
        is_error: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        partial: Option<PartialDetail>,
    },
    Terminal {
        cursor: u64,
        run_id: Option<String>,
        status: RunStatus,
        reason: Option<String>,
    },
}

#[derive(Default)]
struct ProjectionState {
    run_id: Option<String>,
    turn_id: Option<u32>,
    calls: HashMap<(u32, String), String>,
    last_assistant_text: Option<String>,
}

/// Project user, assistant, tool, and terminal items from the append-only
/// journal. `after_cursor` is an exclusive journal sequence, never a runtime
/// event sequence. The caller must pass a non-zero, bounded `limit`.
pub(crate) fn project_conversation(
    entries: &[Journaled],
    after_cursor: u64,
    limit: usize,
) -> Result<ConversationPage, UsageProjectionError> {
    let mut state = ProjectionState::default();
    let mut items = Vec::with_capacity(limit.min(entries.len()));
    let mut next_cursor = after_cursor;
    let mut stopped_at_limit = false;

    for entry in entries {
        let item = project_entry(entry, &mut state);
        if entry.seq <= after_cursor {
            continue;
        }
        if let Some(item) = item {
            items.push(item);
            next_cursor = entry.seq;
            if items.len() == limit {
                stopped_at_limit = true;
                break;
            }
        } else {
            next_cursor = entry.seq;
        }
    }

    let has_more = stopped_at_limit && entries.iter().any(|entry| entry.seq > next_cursor);
    Ok(ConversationPage {
        items,
        next_cursor,
        has_more,
        usage: project_usage(entries)?,
    })
}

fn project_entry(entry: &Journaled, state: &mut ProjectionState) -> Option<ConversationItem> {
    match &entry.event {
        TaskEvent::RunStarted {
            run_id,
            goal,
            images,
            ..
        } => {
            state.run_id = Some(run_id.clone());
            state.turn_id = None;
            state.calls.clear();
            state.last_assistant_text = None;
            Some(ConversationItem::User {
                cursor: entry.seq,
                run_id: state.run_id.clone(),
                turn_id: None,
                text: goal.clone(),
                images: images.clone(),
            })
        }
        TaskEvent::TurnStarted { turn_id } => {
            state.turn_id = Some(*turn_id);
            None
        }
        TaskEvent::Steered { turn_id, text } => Some(ConversationItem::User {
            cursor: entry.seq,
            run_id: state.run_id.clone(),
            turn_id: Some(*turn_id),
            text: text.clone(),
            images: Vec::new(),
        }),
        TaskEvent::AssistantAction {
            turn_id,
            text,
            tool_calls,
        } => {
            state.turn_id = Some(*turn_id);
            state.last_assistant_text = text.clone();
            for call in tool_calls {
                state
                    .calls
                    .insert((*turn_id, call.call_id.clone()), call.name.clone());
            }
            if text.is_none() && tool_calls.is_empty() {
                None
            } else {
                Some(ConversationItem::Assistant {
                    cursor: entry.seq,
                    run_id: state.run_id.clone(),
                    turn_id: Some(*turn_id),
                    text: text.clone(),
                    tool_calls: tool_calls.clone(),
                })
            }
        }
        TaskEvent::ToolResulted {
            turn_id,
            call_id,
            detail,
            is_error,
            partial,
        } => Some(ConversationItem::Tool {
            cursor: entry.seq,
            run_id: state.run_id.clone(),
            turn_id: *turn_id,
            call_id: call_id.clone(),
            tool: state.calls.get(&(*turn_id, call_id.clone())).cloned(),
            detail: detail.clone(),
            is_error: *is_error,
            partial: partial.clone(),
        }),
        TaskEvent::FinalAnswer { text } => {
            if state.last_assistant_text.as_deref() == Some(text) {
                None
            } else {
                state.last_assistant_text = Some(text.clone());
                Some(ConversationItem::Assistant {
                    cursor: entry.seq,
                    run_id: state.run_id.clone(),
                    turn_id: state.turn_id,
                    text: Some(text.clone()),
                    tool_calls: Vec::new(),
                })
            }
        }
        TaskEvent::RunFinished { status, reason } => Some(ConversationItem::Terminal {
            cursor: entry.seq,
            run_id: state.run_id.clone(),
            status: *status,
            reason: reason.clone(),
        }),
        TaskEvent::ConfirmationDecision { .. }
        | TaskEvent::EscapeHatchUsed { .. }
        | TaskEvent::RequestSnapshot { .. }
        | TaskEvent::ModelUsageSnapshot { .. }
        | TaskEvent::ModelRoute { .. }
        | TaskEvent::ContextCompacted { .. }
        | TaskEvent::ContextCompactionFailed { .. }
        | TaskEvent::ToolExecutionStarted { .. } => None,
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::taskmemo::detailbook::DetailKind;

    fn entry(seq: u64, event: TaskEvent) -> Journaled {
        Journaled { seq, event }
    }

    fn detail() -> DetailRef {
        DetailRef {
            key: "sha256:abc".into(),
            kind: DetailKind::Generic,
            bytes: 2,
        }
    }

    #[test]
    fn projects_only_conversation_facts_without_duplicating_final_answer() {
        let entries = vec![
            entry(
                1,
                TaskEvent::RunStarted {
                    run_id: "run-1".into(),
                    goal: "inspect".into(),
                    images: Vec::new(),
                    run_number: 1,
                    run_options: None,
                },
            ),
            entry(2, TaskEvent::TurnStarted { turn_id: 1 }),
            entry(
                3,
                TaskEvent::AssistantAction {
                    turn_id: 1,
                    text: Some("checking".into()),
                    tool_calls: vec![ToolCall::new("call-1", "inspect", json!({}))],
                },
            ),
            entry(
                4,
                TaskEvent::ToolExecutionStarted {
                    turn_id: 1,
                    call_id: "call-1".into(),
                    operation_id: "operation-1".into(),
                    effect: crate::tools::ToolEffect::ReadOnly,
                    idempotent: true,
                },
            ),
            entry(
                5,
                TaskEvent::ToolResulted {
                    turn_id: 1,
                    call_id: "call-1".into(),
                    detail: detail(),
                    is_error: false,
                    partial: None,
                },
            ),
            entry(6, TaskEvent::TurnStarted { turn_id: 2 }),
            entry(
                7,
                TaskEvent::Steered {
                    turn_id: 2,
                    text: "be concise".into(),
                },
            ),
            entry(
                8,
                TaskEvent::AssistantAction {
                    turn_id: 2,
                    text: Some("done".into()),
                    tool_calls: Vec::new(),
                },
            ),
            entry(
                9,
                TaskEvent::FinalAnswer {
                    text: "done".into(),
                },
            ),
            entry(
                10,
                TaskEvent::RunFinished {
                    status: RunStatus::Done,
                    reason: None,
                },
            ),
        ];

        let page = project_conversation(&entries, 0, 100).unwrap();
        assert_eq!(page.next_cursor, 10);
        assert!(!page.has_more);
        assert_eq!(page.items.len(), 6);
        assert!(matches!(
            page.items[0],
            ConversationItem::User { cursor: 1, .. }
        ));
        assert!(matches!(
            page.items[1],
            ConversationItem::Assistant { cursor: 3, .. }
        ));
        assert!(matches!(
            &page.items[2],
            ConversationItem::Tool {
                cursor: 5,
                tool: Some(tool),
                ..
            } if tool == "inspect"
        ));
        assert!(matches!(
            page.items[3],
            ConversationItem::User { cursor: 7, .. }
        ));
        assert!(matches!(
            page.items[4],
            ConversationItem::Assistant { cursor: 8, .. }
        ));
        assert!(matches!(
            page.items[5],
            ConversationItem::Terminal {
                cursor: 10,
                status: RunStatus::Done,
                ..
            }
        ));
    }

    #[test]
    fn pagination_uses_journal_sequence_and_advances_over_internal_facts() {
        let entries = vec![
            entry(
                1,
                TaskEvent::RunStarted {
                    run_id: "run-1".into(),
                    goal: "hello".into(),
                    images: Vec::new(),
                    run_number: 1,
                    run_options: None,
                },
            ),
            entry(2, TaskEvent::TurnStarted { turn_id: 1 }),
            entry(
                3,
                TaskEvent::AssistantAction {
                    turn_id: 1,
                    text: Some("world".into()),
                    tool_calls: Vec::new(),
                },
            ),
            entry(
                4,
                TaskEvent::FinalAnswer {
                    text: "world".into(),
                },
            ),
            entry(
                5,
                TaskEvent::RunFinished {
                    status: RunStatus::Done,
                    reason: None,
                },
            ),
        ];

        let first = project_conversation(&entries, 0, 2).unwrap();
        assert_eq!(first.items.len(), 2);
        assert_eq!(first.next_cursor, 3);
        assert!(first.has_more);

        let second = project_conversation(&entries, first.next_cursor, 2).unwrap();
        assert_eq!(second.items.len(), 1);
        assert_eq!(second.next_cursor, 5);
        assert!(!second.has_more);

        let caught_up = project_conversation(&entries, second.next_cursor, 2).unwrap();
        assert!(caught_up.items.is_empty());
        assert_eq!(caught_up.next_cursor, 5);
        assert!(!caught_up.has_more);
    }
}
