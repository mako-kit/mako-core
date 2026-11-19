//! Bounded model retries at the request boundary; never executes tools.
use super::*;
use crate::event::{ModelRouteRecord, ModelRouteStage};

pub(super) struct RouteRequest<'a> {
    pub run_id: &'a str,
    pub turn_id: u32,
    pub exempt: &'a HashSet<(u32, String)>,
    pub options: &'a ResolvedRunOptions,
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(u128::from(u64::MAX)) as u64
}

fn record(
    inner: &EngineInner,
    emitter: &EventEmitter,
    route: &ModelRouteRecord,
) -> Result<(), EngineError> {
    inner.append(TaskEvent::ModelRoute {
        route: route.clone(),
    })?;
    emitter.emit(Event::ModelRoute {
        route: route.clone(),
        restored: false,
    });
    Ok(())
}

pub(super) fn emit_restored_routes(entries: &[Journaled], emitter: &EventEmitter, run_id: &str) {
    for entry in entries {
        if let TaskEvent::ModelRoute { route } = &entry.event {
            if route.run_id == run_id {
                emitter.emit(Event::ModelRoute {
                    route: route.clone(),
                    restored: true,
                });
            }
        }
    }
}

fn can_switch(err: &ModelError) -> bool {
    matches!(
        err.reason(),
        ErrorReason::EndpointUnreachable
            | ErrorReason::Timeout
            | ErrorReason::ModelNotFound
            | ErrorReason::ModelUnavailable
    )
}

struct RouteHistory {
    cooldowns: HashMap<String, u64>,
    attempted: Vec<String>,
    deadline_ms: u64,
    summary_deadline_ms: u64,
    logical_request_id: String,
    preferred: Option<String>,
    rate_limit_until: u64,
}

impl RouteHistory {
    fn load(inner: &EngineInner, entries: &[Journaled], request: &RouteRequest<'_>) -> Self {
        let mut cooldowns = HashMap::new();
        let mut attempted = Vec::new();
        let mut deadline_ms = now_ms().saturating_add(
            inner
                .config
                .model_timeout
                .as_millis()
                .min(u128::from(u64::MAX)) as u64,
        );
        let mut summary_deadline_ms = now_ms().saturating_add(10_000).min(deadline_ms);
        let mut logical_request_id = Uuid::new_v4().to_string();
        let mut preferred = None;
        let mut rate_limit_until = 0;
        for entry in entries {
            if let TaskEvent::ModelRoute { route } = &entry.event {
                if route.scope_id == inner.routing_scope_id && route.cooldown_until_ms > 0 {
                    cooldowns.insert(route.model.clone(), route.cooldown_until_ms);
                    if route.reason == Some(ErrorReason::RateLimited) {
                        rate_limit_until = rate_limit_until.max(route.cooldown_until_ms);
                    }
                }
                if route.run_id == request.run_id && route.stage == ModelRouteStage::Succeeded {
                    preferred = Some(route.model.clone());
                }
                if route.run_id == request.run_id
                    && route.turn_id == request.turn_id
                    && route.stage == ModelRouteStage::Selected
                {
                    if !attempted.contains(&route.model) {
                        attempted.push(route.model.clone());
                    }
                    logical_request_id = route.logical_request_id.clone();
                    deadline_ms = deadline_ms.min(route.deadline_ms);
                    summary_deadline_ms = summary_deadline_ms.min(route.summary_deadline_ms);
                }
            }
        }
        Self {
            cooldowns,
            attempted,
            deadline_ms,
            summary_deadline_ms,
            logical_request_id,
            preferred,
            rate_limit_until,
        }
    }
}

struct RouteClock {
    started: tokio::time::Instant,
    summary_deadline_ms: u64,
    candidate_deadline_ms: u64,
}

async fn prepare_candidate_view(
    inner: &EngineInner,
    inbox: &mut ControlInbox,
    emitter: &EventEmitter,
    request: &RouteRequest<'_>,
    options: &ResolvedRunOptions,
    clock: RouteClock,
    summary_failure: &mut Option<String>,
) -> Result<Vec<Message>, EngineError> {
    let RouteClock {
        started,
        summary_deadline_ms,
        candidate_deadline_ms,
    } = clock;
    let tools = inner.tool_specs();
    let mut preparation = ContextPreparation::new(
        request.run_id,
        request.turn_id,
        inbox,
        inner.config.model_timeout,
    );
    preparation.restrict_to(
        started,
        summary_failure.take(),
        Duration::from_millis(
            summary_deadline_ms
                .saturating_sub(now_ms())
                .min(candidate_deadline_ms.saturating_sub(now_ms()) / 3),
        ),
    );
    let messages = prepare_working_view(
        inner,
        emitter,
        &mut preparation,
        request.exempt,
        &tools,
        options,
    )
    .await?;
    *summary_failure = preparation.summary_failure.take();
    Ok(messages)
}

pub(super) async fn advance_routed(
    inner: &EngineInner,
    inbox: &mut ControlInbox,
    emitter: &mut EventEmitter,
    request: RouteRequest<'_>,
) -> Result<ChatOutcome, EngineError> {
    let started = tokio::time::Instant::now();
    let entries = inner.replay()?;
    let routing = request.options.routing.as_ref().expect("routed request");
    let tools = inner.tool_specs();
    // Include images still present in recent optional history as well. A
    // candidate must never reach transport with undeclared image capability.
    let recent =
        render_working_view_with_detail_preview(inner, &entries, request.exempt, 6, 0, true)?;
    let mut candidates = routing.eligible(
        !tools.is_empty(),
        recent.iter().any(Message::contains_images),
        request.options.requested_reasoning_effort,
    );
    let RouteHistory {
        cooldowns,
        mut attempted,
        deadline_ms,
        summary_deadline_ms,
        logical_request_id,
        preferred,
        rate_limit_until,
    } = RouteHistory::load(inner, &entries, &request);
    if rate_limit_until > now_ms() {
        return Ok(ChatOutcome::Failed(ModelError::Routing {
            reason: ErrorReason::RateLimited,
            status: Some(429),
            attempted,
            message: format!(
                "gateway rate limit cooldown until {rate_limit_until}; no candidate attempted"
            ),
        }));
    }
    if let Some(preferred) = preferred {
        candidates.sort_by_key(|candidate| candidate.model != preferred);
    }
    let mut failure = (
        ErrorReason::EndpointUnreachable,
        None,
        "no eligible candidate (check declared capabilities and cooldown)".to_owned(),
    );
    let mut summary_failure = None;
    if candidates.is_empty() {
        failure.0 = ErrorReason::UnsupportedParam;
    }
    for candidate in &candidates {
        if inbox.take_cancelled() {
            return Ok(ChatOutcome::Cancelled);
        }
        if now_ms() >= deadline_ms {
            failure = (
                ErrorReason::Timeout,
                None,
                "logical model request deadline exhausted".into(),
            );
            break;
        }
        if attempted.len() >= 3 {
            break;
        }
        if attempted.contains(&candidate.model) {
            continue;
        }
        let mut route = ModelRouteRecord {
            scope_id: inner.routing_scope_id.clone(),
            logical_request_id: logical_request_id.clone(),
            run_id: request.run_id.into(),
            turn_id: request.turn_id,
            request_id: Uuid::new_v4().to_string(),
            model: candidate.model.clone(),
            stage: ModelRouteStage::Selected,
            attempt_id: None,
            reason: None,
            http_status: None,
            cooldown_until_ms: 0,
            deadline_ms,
            summary_deadline_ms,
        };
        if let Some(until) = cooldowns
            .get(&candidate.model)
            .filter(|until| **until > now_ms())
        {
            route.stage = ModelRouteStage::Cooldown;
            route.cooldown_until_ms = *until;
            record(inner, emitter, &route)?;
            continue;
        }
        // Persist selection before any provider call, including compaction,
        // so a crash cannot reset the three-model limit or loop back.
        record(inner, emitter, &route)?;
        attempted.push(candidate.model.clone());
        let slots = 1 + candidates
            .iter()
            .filter(|next| {
                !attempted.contains(&next.model)
                    && cooldowns.get(&next.model).copied().unwrap_or(0) <= now_ms()
            })
            .take(3 - attempted.len())
            .count() as u64;
        let candidate_deadline_ms =
            now_ms().saturating_add(deadline_ms.saturating_sub(now_ms()) / slots);
        let mut options = request.options.clone();
        options.model = Some(candidate.model.clone());
        options.context_profile = candidate
            .context_profile
            .clone()
            .expect("frozen candidate profile");
        let messages = prepare_candidate_view(
            inner,
            inbox,
            emitter,
            &request,
            &options,
            RouteClock {
                started,
                summary_deadline_ms,
                candidate_deadline_ms,
            },
            &mut summary_failure,
        )
        .await?;
        if inbox.take_cancelled() {
            return Ok(ChatOutcome::Cancelled);
        }
        inner.ensure_healthy()?;
        if let Err(budget) = check_request_budget(inner, &messages, &tools, &options) {
            route.stage = ModelRouteStage::Failed;
            route.reason = Some(ErrorReason::ContextBudgetExceeded);
            record(inner, emitter, &route)?;
            failure = (budget.reason, None, "mandatory request cannot fit candidate profile; check context/system/tools/input configuration".into());
            continue;
        }
        let remaining = Duration::from_millis(candidate_deadline_ms.saturating_sub(now_ms()));
        if remaining.is_zero() {
            route.stage = ModelRouteStage::Failed;
            route.reason = Some(ErrorReason::Timeout);
            record(inner, emitter, &route)?;
            failure = (
                ErrorReason::Timeout,
                None,
                "candidate preparation deadline exceeded".into(),
            );
            continue;
        }
        let outcome = snapshot_and_advance(
            inner,
            inbox,
            emitter,
            AdvanceRequest {
                run_id: request.run_id,
                turn_id: request.turn_id,
                request_id: &route.request_id,
                messages: &messages,
                tool_specs: &tools,
                run_options: &options,
                timeout: Some(Duration::from_millis(
                    candidate_deadline_ms.saturating_sub(now_ms()),
                )),
            },
        )
        .await?;
        route.attempt_id = inner
            .replay()?
            .iter()
            .rev()
            .find_map(|entry| match &entry.event {
                TaskEvent::ModelUsageSnapshot { snapshot }
                    if snapshot.request_id == route.request_id =>
                {
                    Some(snapshot.attempt_id.clone())
                }
                _ => None,
            });
        let err = match outcome {
            ChatOutcome::Reply(reply) => {
                route.stage = ModelRouteStage::Succeeded;
                record(inner, emitter, &route)?;
                return Ok(ChatOutcome::Reply(reply));
            }
            ChatOutcome::Cancelled => return Ok(ChatOutcome::Cancelled),
            ChatOutcome::Timeout => ModelError::Timeout,
            ChatOutcome::Failed(err) => err,
        };
        route.stage = ModelRouteStage::Failed;
        route.reason = Some(err.reason());
        route.http_status = err.http_status();
        let switch = can_switch(&err);
        let cooldown = match &err {
            ModelError::RateLimited { retry_after_ms } => (*retry_after_ms).max(60_000),
            _ if switch => 60_000,
            _ => 0,
        };
        route.cooldown_until_ms = if cooldown == 0 {
            0
        } else {
            now_ms().saturating_add(cooldown)
        };
        record(inner, emitter, &route)?;
        failure = (
            err.reason(),
            err.http_status(),
            if switch {
                "candidate unavailable"
            } else {
                "authoritative provider error; no model switch"
            }
            .into(),
        );
        if !switch {
            break;
        }
    }
    Ok(ChatOutcome::Failed(ModelError::Routing {
        reason: failure.0,
        status: failure.1,
        attempted,
        message: failure.2,
    }))
}
