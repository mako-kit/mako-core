//! Durable projection of provider-reported model usage snapshots.

use std::collections::{HashMap, HashSet};

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::model::ModelUsage;
use crate::taskmemo::taskline::{Journaled, ModelAttemptState, ModelUsageSnapshot, TaskEvent};

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageTotal {
    pub value: Option<u64>,
    pub complete: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelUsageTotals {
    pub input_tokens: UsageTotal,
    pub output_tokens: UsageTotal,
    pub total_tokens: UsageTotal,
    pub cached_input_tokens: UsageTotal,
    pub reasoning_output_tokens: UsageTotal,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunUsageTotal {
    pub run_id: String,
    pub total: ModelUsageTotals,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskUsageView {
    /// Latest cumulative snapshot for every physical attempt, in journal
    /// order. Hosts can recover per-model pricing without parsing TaskLine.
    pub attempts: Vec<ModelUsageSnapshot>,
    pub task_total: ModelUsageTotals,
    pub run_totals: Vec<RunUsageTotal>,
}

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum UsageProjectionError {
    #[error("model usage aggregate overflow for {field}")]
    Overflow { field: &'static str },
}

/// Select one latest snapshot per physical attempt. Revision wins first, then
/// journal sequence breaks ties so replay is deterministic after recovery.
pub(crate) fn latest_usage_snapshots(entries: &[Journaled]) -> Vec<(u64, ModelUsageSnapshot)> {
    let mut latest: HashMap<&str, (u64, &ModelUsageSnapshot)> = HashMap::new();
    for entry in entries {
        let TaskEvent::ModelUsageSnapshot { snapshot } = &entry.event else {
            continue;
        };
        let replace = latest
            .get(snapshot.attempt_id.as_str())
            .map(|(seq, current)| {
                snapshot.revision > current.revision
                    || (snapshot.revision == current.revision && entry.seq > *seq)
            })
            .unwrap_or(true);
        if replace {
            latest.insert(snapshot.attempt_id.as_str(), (entry.seq, snapshot));
        }
    }
    let mut snapshots: Vec<_> = latest
        .into_values()
        .map(|(seq, snapshot)| (seq, snapshot.clone()))
        .collect();
    snapshots.sort_by_key(|(seq, _)| *seq);
    snapshots
}

pub(crate) fn project_usage(
    entries: &[Journaled],
) -> Result<Option<TaskUsageView>, UsageProjectionError> {
    let latest = latest_usage_snapshots(entries);
    if latest.is_empty() {
        return Ok(None);
    }

    let task_snapshots: Vec<_> = latest.iter().map(|(_, snapshot)| snapshot).collect();
    let task_total = aggregate(&task_snapshots)?;
    let mut seen_runs = HashSet::new();
    let mut run_totals = Vec::new();
    for (_, snapshot) in &latest {
        if !seen_runs.insert(snapshot.run_id.clone()) {
            continue;
        }
        let run: Vec<_> = latest
            .iter()
            .filter_map(|(_, candidate)| (candidate.run_id == snapshot.run_id).then_some(candidate))
            .collect();
        run_totals.push(RunUsageTotal {
            run_id: snapshot.run_id.clone(),
            total: aggregate(&run)?,
        });
    }
    Ok(Some(TaskUsageView {
        attempts: latest
            .iter()
            .map(|(_, snapshot)| snapshot.clone())
            .collect(),
        task_total,
        run_totals,
    }))
}

pub(crate) fn totals_for_run(
    entries: &[Journaled],
    run_id: &str,
) -> Result<(ModelUsageTotals, ModelUsageTotals), UsageProjectionError> {
    let latest = latest_usage_snapshots(entries);
    let task: Vec<_> = latest.iter().map(|(_, snapshot)| snapshot).collect();
    let run: Vec<_> = latest
        .iter()
        .filter_map(|(_, snapshot)| (snapshot.run_id == run_id).then_some(snapshot))
        .collect();
    Ok((aggregate(&run)?, aggregate(&task)?))
}

fn aggregate(snapshots: &[&ModelUsageSnapshot]) -> Result<ModelUsageTotals, UsageProjectionError> {
    Ok(ModelUsageTotals {
        input_tokens: aggregate_field(snapshots, "input_tokens", |usage| usage.input_tokens)?,
        output_tokens: aggregate_field(snapshots, "output_tokens", |usage| usage.output_tokens)?,
        total_tokens: aggregate_field(snapshots, "total_tokens", |usage| usage.total_tokens)?,
        cached_input_tokens: aggregate_field(snapshots, "cached_input_tokens", |usage| {
            usage.cached_input_tokens
        })?,
        reasoning_output_tokens: aggregate_field(snapshots, "reasoning_output_tokens", |usage| {
            usage.reasoning_output_tokens
        })?,
    })
}

fn aggregate_field(
    snapshots: &[&ModelUsageSnapshot],
    field: &'static str,
    value: impl Fn(&ModelUsage) -> Option<u64>,
) -> Result<UsageTotal, UsageProjectionError> {
    let mut total = None;
    let mut complete = !snapshots.is_empty();
    for snapshot in snapshots {
        let current = value(&snapshot.usage);
        complete &= snapshot.state != ModelAttemptState::InProgress
            && snapshot.provider_usage_final
            && current.is_some();
        if let Some(current) = current {
            total = Some(
                total
                    .unwrap_or(0u64)
                    .checked_add(current)
                    .ok_or(UsageProjectionError::Overflow { field })?,
            );
        }
    }
    Ok(UsageTotal {
        value: total,
        complete,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::taskmemo::taskline::{ModelRequestPurpose, ModelUsageSnapshot};

    fn entry(seq: u64, attempt: &str, revision: u32, usage: ModelUsage) -> Journaled {
        Journaled {
            seq,
            event: TaskEvent::ModelUsageSnapshot {
                snapshot: ModelUsageSnapshot {
                    run_id: "run".into(),
                    turn_id: Some(1),
                    request_id: "request".into(),
                    attempt_id: attempt.into(),
                    attempt_index: 1,
                    purpose: ModelRequestPurpose::Advance,
                    model: Some("fake".into()),
                    state: ModelAttemptState::Succeeded,
                    revision,
                    provider_usage_final: true,
                    usage,
                },
            },
        }
    }

    #[test]
    fn latest_snapshot_wins_and_unknown_is_not_zero() {
        let entries = vec![
            entry(
                1,
                "a",
                1,
                ModelUsage {
                    input_tokens: Some(4),
                    ..Default::default()
                },
            ),
            entry(
                2,
                "a",
                2,
                ModelUsage {
                    input_tokens: Some(7),
                    ..Default::default()
                },
            ),
            entry(3, "b", 1, ModelUsage::default()),
        ];
        let view = project_usage(&entries).unwrap().unwrap();
        assert_eq!(view.task_total.input_tokens.value, Some(7));
        assert!(!view.task_total.input_tokens.complete);
        assert_eq!(view.task_total.output_tokens.value, None);
        assert!(!view.task_total.output_tokens.complete);
    }

    #[test]
    fn aggregate_overflow_is_rejected() {
        let entries = vec![
            entry(
                1,
                "a",
                1,
                ModelUsage {
                    total_tokens: Some(u64::MAX),
                    ..Default::default()
                },
            ),
            entry(
                2,
                "b",
                1,
                ModelUsage {
                    total_tokens: Some(1),
                    ..Default::default()
                },
            ),
        ];
        assert!(matches!(
            project_usage(&entries),
            Err(UsageProjectionError::Overflow {
                field: "total_tokens"
            })
        ));
    }

    #[test]
    fn explicit_zero_is_known_but_no_attempts_remain_unknown() {
        assert_eq!(
            totals_for_run(&[], "run").unwrap(),
            (ModelUsageTotals::default(), ModelUsageTotals::default())
        );
        let entries = vec![entry(
            1,
            "a",
            1,
            ModelUsage {
                input_tokens: Some(0),
                ..Default::default()
            },
        )];
        let view = project_usage(&entries).unwrap().unwrap();
        assert_eq!(view.task_total.input_tokens.value, Some(0));
        assert!(view.task_total.input_tokens.complete);
        assert_eq!(view.task_total.output_tokens.value, None);
        assert!(!view.task_total.output_tokens.complete);
    }
}
