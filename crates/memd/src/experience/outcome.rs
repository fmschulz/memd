//! Outcome counts, visibility and retirement of a case.
//!
//! State events are append-only and never get a retrieval row.

use std::collections::{HashMap, HashSet};

use serde::{Deserialize, Serialize};

use super::validation::{validate_event_id, validate_visibility_reason};
use super::{
    apply_context, ensure_project, event_time, lesson_from_event, require_text, resolve_case,
    validation, ExperienceCase, ExperienceContext, ExperienceEvent, ExperienceOutcomeKind,
    LessonVisibility, OutcomeCounts, Retirement, EXPERIENCE_MUTATIONS, ROLE_OUTCOME,
    ROLE_OUTCOME_SYNC, ROLE_RETIREMENT, ROLE_VISIBILITY,
};
use crate::error::Result;
use crate::store::Store;
use crate::task_memory::{ArtifactKind, TaskArtifact};
use crate::types::TenantId;

/// Filter indexed lessons before the host window and case cache are filled.
/// The resolved case checks visibility again before returning any guidance.
pub(super) async fn visibility_changes<S: Store + ?Sized>(
    store: &S,
    tenant: &TenantId,
) -> Result<HashMap<String, LessonVisibility>> {
    let changes = store
        .list_artifacts_by_role(tenant, ROLE_VISIBILITY)
        .await?;
    Ok(case_state(&changes).visibility)
}

/// Outcome counts and retirement of a case, read from its events.
pub(super) struct CaseState {
    /// The newest counts an external exchange reported.
    pub(super) synced: Option<OutcomeCounts>,
    /// Outcomes recorded in this store.
    local: OutcomeCounts,
    pub(super) visibility: HashMap<String, LessonVisibility>,
    pub(super) retired: Option<Retirement>,
}

impl CaseState {
    pub(super) fn apply_visibility(&self, heads: &mut [TaskArtifact]) {
        for head in heads {
            if let Some(visibility) = self.visibility.get(&head.artifact_id) {
                match head.experience.as_mut() {
                    Some(
                        ExperienceEvent::Lesson(lesson)
                        | ExperienceEvent::Correction {
                            replacement: lesson,
                            ..
                        },
                    ) => lesson.visibility = *visibility,
                    _ => unreachable!("validated lesson head"),
                }
            }
        }
    }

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
        visibility: HashMap::new(),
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
            Some(ExperienceEvent::Visibility {
                lesson_id,
                visibility,
                ..
            }) => {
                state.visibility.insert(lesson_id.clone(), *visibility);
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
    /// Only a success tied to this version and a concrete case can show transfer.
    pub fn distinct_helped_cases(&self, lesson_id: &str) -> u64 {
        self.events
            .iter()
            .filter_map(|event| match &event.experience {
                Some(ExperienceEvent::Outcome {
                    outcome: ExperienceOutcomeKind::Helped,
                    lesson_id: Some(id),
                    case_key: Some(key),
                    ..
                }) if id == lesson_id && !key.trim().is_empty() => Some(key.trim()),
                _ => None,
            })
            .collect::<HashSet<_>>()
            .len() as u64
    }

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
    pub replayed: bool,
}

/// Optional metadata for an individual reuse.
#[derive(Debug, Default, Deserialize)]
pub struct OutcomeOptions {
    pub event_id: Option<String>,
    pub lesson_id: Option<String>,
    pub case_key: Option<String>,
    pub note: Option<String>,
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
    record_outcome_with_options(
        store,
        context,
        problem_id,
        outcome,
        OutcomeOptions {
            note,
            ..Default::default()
        },
    )
    .await
}

/// Resolve a retry before inferring a target. The head may have changed
/// between the original commit and its lost acknowledgement.
pub async fn record_outcome_with_options<S: Store + ?Sized>(
    store: &S,
    context: ExperienceContext,
    problem_id: &str,
    outcome: ExperienceOutcomeKind,
    options: OutcomeOptions,
) -> Result<OutcomeRecorded> {
    let OutcomeOptions {
        event_id,
        lesson_id,
        case_key,
        note,
    } = options;
    if let Some(id) = &event_id {
        validate_event_id(id)?;
    }
    let _guard = EXPERIENCE_MUTATIONS.lock().await;
    let case = resolve_case(store, &context.tenant_id, problem_id).await?;
    let owner = case.problem.project_id == context.project_id;
    let reachable = owner || case.is_shared();
    if let Some(id) = &event_id {
        for event in &case.events {
            let Some(ExperienceEvent::Outcome {
                event_id: Some(stored_id),
                reporting_project,
                lesson_id: target,
                outcome: result,
                case_key: key,
                note: text,
                ..
            }) = &event.experience
            else {
                continue;
            };
            if stored_id != id {
                continue;
            }
            if !reachable
                && (reporting_project.is_none()
                    || reporting_project.as_deref() != context.project_id.as_option())
            {
                return Err(validation("experience belongs to another project"));
            }
            if *result != outcome
                || *key != case_key
                || *text != note
                || (lesson_id.is_some() && *target != lesson_id)
            {
                return Err(validation("conflicting event_id replay"));
            }
            return Ok(OutcomeRecorded {
                problem_id: problem_id.to_string(),
                lesson_id: target.clone(),
                outcome,
                // A demoted lesson's later outcomes are private. Reconstruct
                // the receipt as it stood when this reporter had access.
                outcomes: if reachable {
                    case.outcomes
                } else {
                    case_state(case.events.iter().filter(|e| {
                        (e.timestamp_created, &e.artifact_id)
                            <= (event.timestamp_created, &event.artifact_id)
                    }))
                    .total()
                },
                replayed: true,
            });
        }
    }
    if !reachable {
        return Err(validation("experience belongs to another project"));
    }
    if let Some(note) = &note {
        require_text("note", note)?;
    }
    if let Some(id) = &lesson_id {
        if !case.events.iter().any(|event| {
            event.artifact_id == *id
                && event
                    .experience
                    .as_ref()
                    .and_then(lesson_from_event)
                    .is_some()
        }) {
            return Err(validation(
                "lesson_id must refer to a lesson of this problem",
            ));
        }
    }
    let lesson_id = lesson_id.or_else(|| match case.current_lessons.as_slice() {
        [lesson] => Some(lesson.artifact_id.clone()),
        _ => None,
    });
    write_state_event(
        store,
        &context,
        &case,
        ExperienceEvent::Outcome {
            problem_id: problem_id.to_string(),
            lesson_id: lesson_id.clone(),
            reporting_project: if event_id.is_some() && !owner {
                context.project_id.as_option().map(str::to_owned)
            } else {
                None
            },
            event_id,
            case_key,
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
        replayed: false,
    })
}

#[derive(Debug, Deserialize)]
#[serde(default)]
pub struct PromotionOptions {
    pub min_helped: u64,
    pub min_distinct_cases: u64,
    pub demote: bool,
    pub reason: Option<String>,
}

impl Default for PromotionOptions {
    fn default() -> Self {
        Self {
            min_helped: 2,
            min_distinct_cases: 2,
            demote: false,
            reason: None,
        }
    }
}

/// The unchanged lesson version and its evidence at the time of transition.
#[derive(Debug, Serialize)]
pub struct Promotion {
    pub problem_id: String,
    pub lesson_id: String,
    pub visibility: LessonVisibility,
    pub outcomes: OutcomeCounts,
    pub distinct_helped_cases: u64,
}

/// Change visibility only for an unambiguous lesson in the owning project.
pub async fn promote<S: Store + ?Sized>(
    store: &S,
    context: ExperienceContext,
    problem_id: &str,
    options: PromotionOptions,
) -> Result<Promotion> {
    let visibility = if options.demote {
        LessonVisibility::Project
    } else {
        LessonVisibility::Shared
    };
    validate_visibility_reason(visibility, options.reason.as_deref())?;
    let _guard = EXPERIENCE_MUTATIONS.lock().await;
    let case = resolve_case(store, &context.tenant_id, problem_id).await?;
    ensure_project(&context.project_id, &case.problem.project_id)?;
    let ([head], []) = (
        case.current_lessons.as_slice(),
        case.lesson_conflicts.as_slice(),
    ) else {
        return Err(validation(
            "visibility changes require one unambiguous current lesson",
        ));
    };
    if !options.demote && case.retired.is_some() {
        return Err(validation("cannot promote a retired case"));
    }
    if case.is_shared() != options.demote {
        return Err(validation("lesson already has the requested visibility"));
    }
    let outcomes = case.current_outcomes();
    let distinct_helped_cases = case.distinct_helped_cases(&head.artifact_id);
    if !options.demote {
        if outcomes.failed != 0 {
            return Err(validation("cannot promote a lesson with failed outcomes"));
        }
        if options.min_helped == 0 || options.min_distinct_cases == 0 {
            return Err(validation("promotion thresholds must be positive"));
        }
        if outcomes.helped < options.min_helped
            || distinct_helped_cases < options.min_distinct_cases
        {
            return Err(validation(format!(
                "insufficient evidence: helped {} (need {}), distinct_helped_cases {} (need {})",
                outcomes.helped,
                options.min_helped,
                distinct_helped_cases,
                options.min_distinct_cases
            )));
        }
    }
    write_state_event(
        store,
        &context,
        &case,
        ExperienceEvent::Visibility {
            problem_id: problem_id.to_owned(),
            lesson_id: head.artifact_id.clone(),
            visibility,
            reason: options.reason,
        },
    )
    .await?;
    Ok(Promotion {
        problem_id: problem_id.to_owned(),
        lesson_id: head.artifact_id.clone(),
        visibility,
        outcomes,
        distinct_helped_cases,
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

/// The envelope of a state event.
pub(super) fn state_envelope(event: &ExperienceEvent) -> Option<StateEnvelope> {
    let (role, status, relation) = match event {
        ExperienceEvent::Outcome { outcome, .. } => {
            (ROLE_OUTCOME, outcome.as_str(), "reports_outcome")
        }
        ExperienceEvent::OutcomeSync { .. } => (ROLE_OUTCOME_SYNC, "synced", "syncs_outcomes"),
        ExperienceEvent::Visibility { visibility, .. } => {
            let status = match visibility {
                LessonVisibility::Project => "project",
                LessonVisibility::Shared => "shared",
            };
            (ROLE_VISIBILITY, status, "changes_visibility")
        }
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

/// The problem and any specific lesson targeted by this event.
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
        ExperienceEvent::Visibility {
            problem_id,
            lesson_id,
            ..
        } => vec![problem_id.clone(), lesson_id.clone()],
        ExperienceEvent::OutcomeSync { problem_id, .. }
        | ExperienceEvent::Retire { problem_id, .. }
        | ExperienceEvent::Unretire { problem_id } => vec![problem_id.clone()],
        _ => Vec::new(),
    }
}
