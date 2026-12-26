//! Outcome counts and retirement of a case.
//!
//! Both are append-only events in the task of the case. They get no retrieval
//! row, so they never appear in search results. A case from another project
//! accepts them when it has a shared lesson, the same rule as reading it.

use serde::Serialize;

use super::{
    apply_context, event_time, require_text, resolve_case, validation, ExperienceCase,
    ExperienceContext, ExperienceEvent, ExperienceOutcomeKind, OutcomeCounts, Retirement,
    EXPERIENCE_MUTATIONS, ROLE_OUTCOME, ROLE_OUTCOME_SYNC, ROLE_RETIREMENT,
};
use crate::error::Result;
use crate::store::Store;
use crate::task_memory::{ArtifactKind, TaskArtifact};

/// Outcome counts and retirement of a case, read from its events.
pub(super) struct CaseState {
    /// The newest counts an external exchange reported.
    pub(super) synced: Option<OutcomeCounts>,
    /// Outcomes recorded in this store.
    local: OutcomeCounts,
    pub(super) retired: Option<Retirement>,
}

impl CaseState {
    /// All local outcomes plus the synced baseline.
    pub(super) fn total(&self) -> OutcomeCounts {
        let synced = self.synced.unwrap_or_default();
        OutcomeCounts {
            helped: self.local.helped.saturating_add(synced.helped),
            failed: self.local.failed.saturating_add(synced.failed),
            not_applicable: self
                .local
                .not_applicable
                .saturating_add(synced.not_applicable),
        }
    }
}

/// Read the state events of a case in the order the store created them. The
/// creation time is set by the store, so a writer cannot backdate a retire or
/// a sync.
pub(super) fn case_state<'a>(events: impl IntoIterator<Item = &'a TaskArtifact>) -> CaseState {
    let mut ordered = events.into_iter().collect::<Vec<_>>();
    ordered.sort_by(|left, right| {
        left.timestamp_created
            .cmp(&right.timestamp_created)
            .then_with(|| left.artifact_id.cmp(&right.artifact_id))
    });
    let mut state = CaseState {
        synced: None,
        local: OutcomeCounts::default(),
        retired: None,
    };
    for artifact in ordered {
        match &artifact.experience {
            Some(ExperienceEvent::Outcome { outcome, .. }) => {
                let count = match outcome {
                    ExperienceOutcomeKind::Helped => &mut state.local.helped,
                    ExperienceOutcomeKind::Failed => &mut state.local.failed,
                    ExperienceOutcomeKind::NotApplicable => &mut state.local.not_applicable,
                };
                *count = count.saturating_add(1);
            }
            Some(ExperienceEvent::OutcomeSync { counts, .. }) => state.synced = Some(*counts),
            Some(ExperienceEvent::Retire {
                reason,
                superseded_by,
                ..
            }) => {
                state.retired = Some(Retirement {
                    reason: reason.clone(),
                    superseded_by: superseded_by.clone(),
                    retired_at_ms: event_time(artifact),
                });
            }
            Some(ExperienceEvent::Unretire { .. }) => state.retired = None,
            _ => {}
        }
    }
    state
}

impl ExperienceCase {
    /// Reuse attributable to the current lessons. Untargeted events use store
    /// creation time because observation times can be supplied by the caller.
    pub(super) fn current_outcomes(&self) -> OutcomeCounts {
        let Some(newest) = self
            .current_lessons
            .iter()
            .map(|head| head.timestamp_created)
            .max()
        else {
            return OutcomeCounts::default();
        };
        let corrected = self
            .events
            .iter()
            .any(|event| matches!(event.experience, Some(ExperienceEvent::Correction { .. })));
        case_state(self.events.iter().filter(|event| {
            match &event.experience {
                Some(ExperienceEvent::Outcome {
                    lesson_id: Some(id),
                    ..
                }) => self
                    .current_lessons
                    .iter()
                    .any(|head| head.artifact_id == *id),
                Some(ExperienceEvent::Outcome {
                    lesson_id: None, ..
                }) => event.timestamp_created >= newest,
                Some(ExperienceEvent::OutcomeSync { .. }) => {
                    !corrected || event.timestamp_created >= newest
                }
                _ => false,
            }
        }))
        .total()
    }
}

/// What [`record_outcome`] stored and the totals of the case after it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct OutcomeRecorded {
    pub problem_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lesson_id: Option<String>,
    pub outcome: ExperienceOutcomeKind,
    pub outcomes: OutcomeCounts,
}

/// What [`retire_case`] stored, or found already stored.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RetireOutcome {
    pub problem_id: String,
    pub retired: Retirement,
    /// False when the case was already retired with the same reason and
    /// replacement, and nothing was written.
    pub changed: bool,
}

/// Record one reuse of a case and how it went.
pub async fn record_outcome<S: Store + ?Sized>(
    store: &S,
    context: ExperienceContext,
    problem_id: &str,
    outcome: ExperienceOutcomeKind,
    note: Option<String>,
) -> Result<OutcomeRecorded> {
    if let Some(note) = &note {
        require_text("note", note)?;
    }
    let _guard = EXPERIENCE_MUTATIONS.lock().await;
    let case = reachable_case(store, &context, problem_id).await?;
    let lesson_id = match case.current_lessons.as_slice() {
        [lesson] => Some(lesson.artifact_id.clone()),
        _ => None,
    };
    write_state_event(
        store,
        &context,
        &case,
        ExperienceEvent::Outcome {
            problem_id: problem_id.to_string(),
            lesson_id: lesson_id.clone(),
            outcome,
            note,
        },
    )
    .await?;
    let outcomes = resolve_case(store, &context.tenant_id, problem_id)
        .await?
        .outcomes;
    Ok(OutcomeRecorded {
        problem_id: problem_id.to_string(),
        lesson_id,
        outcome,
        outcomes,
    })
}

/// Retire a case: recall and the `memory.md` digest stop showing its lessons.
pub async fn retire_case<S: Store + ?Sized>(
    store: &S,
    context: ExperienceContext,
    problem_id: &str,
    reason: String,
    superseded_by: Option<String>,
) -> Result<RetireOutcome> {
    require_text("reason", &reason)?;
    if let Some(reference) = &superseded_by {
        require_text("superseded_by", reference)?;
    }
    let _guard = EXPERIENCE_MUTATIONS.lock().await;
    let case = reachable_case(store, &context, problem_id).await?;
    let changed = sync_retirement(store, &context, &case, Some((reason, superseded_by))).await?;
    let retired = resolve_case(store, &context.tenant_id, problem_id)
        .await?
        .retired
        .expect("a retired case resolves as retired");
    Ok(RetireOutcome {
        problem_id: problem_id.to_string(),
        retired,
        changed,
    })
}

/// Make the retirement of `case` equal `wanted`: `Some` retires it with that
/// reason and replacement, `None` makes it active. Returns whether an event
/// was written. The caller holds the mutation lock.
pub(super) async fn sync_retirement<S: Store + ?Sized>(
    store: &S,
    context: &ExperienceContext,
    case: &ExperienceCase,
    wanted: Option<(String, Option<String>)>,
) -> Result<bool> {
    let problem_id = case.problem.artifact_id.clone();
    let event = match (wanted, &case.retired) {
        (None, None) => return Ok(false),
        (Some((reason, superseded_by)), Some(current))
            if current.reason == reason && current.superseded_by == superseded_by =>
        {
            return Ok(false)
        }
        (Some((reason, superseded_by)), _) => {
            require_text("retired.reason", &reason)?;
            ExperienceEvent::Retire {
                problem_id,
                reason,
                superseded_by,
            }
        }
        (None, Some(_)) => ExperienceEvent::Unretire { problem_id },
    };
    write_state_event(store, context, case, event).await?;
    Ok(true)
}

/// Make the synced outcome baseline of `case` equal `counts`. Returns whether
/// an event was written. The caller holds the mutation lock.
pub(super) async fn sync_outcomes<S: Store + ?Sized>(
    store: &S,
    context: &ExperienceContext,
    case: &ExperienceCase,
    counts: OutcomeCounts,
) -> Result<bool> {
    if case_state(&case.events).synced.unwrap_or_default() == counts {
        return Ok(false);
    }
    let event = ExperienceEvent::OutcomeSync {
        problem_id: case.problem.artifact_id.clone(),
        counts,
    };
    write_state_event(store, context, case, event).await?;
    Ok(true)
}

/// The case, when the caller's project owns it or it has a shared lesson.
async fn reachable_case<S: Store + ?Sized>(
    store: &S,
    context: &ExperienceContext,
    problem_id: &str,
) -> Result<ExperienceCase> {
    let case = resolve_case(store, &context.tenant_id, problem_id).await?;
    if case.problem.project_id != context.project_id && !case.is_shared() {
        return Err(validation("experience belongs to another project"));
    }
    Ok(case)
}

/// Store a state event in the task and project of its case, with no
/// retrieval row.
async fn write_state_event<S: Store + ?Sized>(
    store: &S,
    context: &ExperienceContext,
    case: &ExperienceCase,
    event: ExperienceEvent,
) -> Result<TaskArtifact> {
    let envelope = state_envelope(&event).expect("event is a state event");
    let mut artifact = TaskArtifact::new(
        ArtifactKind::TaskProgress,
        context.tenant_id.clone(),
        case.problem.task_id.clone(),
    );
    apply_context(&mut artifact, context);
    // A case accepts state events from another project, but every artifact of
    // a task belongs to the project of its problem.
    artifact.project_id = case.problem.project_id.clone();
    artifact.artifact_role = Some(envelope.role.to_string());
    artifact.status = Some(envelope.status.to_string());
    artifact.reply_to_artifact_id = Some(case.problem.artifact_id.clone());
    artifact.relation_kind = Some(envelope.relation.to_string());
    artifact.related_artifact_ids = state_related_ids(&event);
    artifact.experience = Some(event);
    store
        .add_task_artifact(artifact.clone(), Vec::new())
        .await?;
    Ok(artifact)
}

/// Envelope fields a state event must carry.
pub(super) struct StateEnvelope {
    pub(super) role: &'static str,
    pub(super) status: &'static str,
    pub(super) relation: &'static str,
}

/// The envelope of an outcome, sync, retire or unretire event; `None` for
/// every other event.
pub(super) fn state_envelope(event: &ExperienceEvent) -> Option<StateEnvelope> {
    let (role, status, relation) = match event {
        ExperienceEvent::Outcome { outcome, .. } => {
            (ROLE_OUTCOME, outcome.as_str(), "reports_outcome")
        }
        ExperienceEvent::OutcomeSync { .. } => (ROLE_OUTCOME_SYNC, "synced", "syncs_outcomes"),
        ExperienceEvent::Retire { .. } => (ROLE_RETIREMENT, "retired", "retires_problem"),
        ExperienceEvent::Unretire { .. } => (ROLE_RETIREMENT, "active", "unretires_problem"),
        _ => return None,
    };
    Some(StateEnvelope {
        role,
        status,
        relation,
    })
}

/// Artifacts a state event refers to: its problem, and the lesson of an
/// outcome.
pub(super) fn state_related_ids(event: &ExperienceEvent) -> Vec<String> {
    match event {
        ExperienceEvent::Outcome {
            problem_id,
            lesson_id,
            ..
        } => {
            let mut ids = vec![problem_id.clone()];
            ids.extend(lesson_id.clone());
            ids
        }
        ExperienceEvent::OutcomeSync { problem_id, .. }
        | ExperienceEvent::Retire { problem_id, .. }
        | ExperienceEvent::Unretire { problem_id } => vec![problem_id.clone()],
        _ => Vec::new(),
    }
}
