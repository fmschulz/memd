//! Read the current lessons of a project, newest first, for the `memory.md`
//! digest. The digest shows the lesson itself; recall by symptom stays with
//! `memd experience find`.

use std::collections::HashMap;

use serde::Serialize;

use super::note::shared_id_of;
use super::{
    event_time, lesson_from_event, resolve_case, ConditionalLesson, ExperienceCase, LessonEvidence,
    LessonVisibility, OutcomeCounts, ROLE_CORRECTION, ROLE_LESSON,
};
use crate::error::Result;
use crate::store::Store;
use crate::task_memory::{TaskArtifact, TaskSearchFilters};
use crate::types::TenantId;

/// Lesson artifacts one call looks at, however many places it must fill.
pub const LESSON_WINDOW: usize = 30;

/// Largest case, in stored artifacts of its task, that the call resolves.
/// `resolve_case` loads and validates the whole history, so a longer case is
/// skipped.
pub const MAX_CASE_ARTIFACTS: usize = 200;

/// Why a candidate lesson is not shown.
#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum LessonSkip {
    /// A newer correction replaced it.
    Superseded,
    /// Its case holds conflicting current lessons.
    Conflict,
    /// Its case is retired.
    Retired,
    /// The places are full.
    OverLimit,
    /// The case holds more than [`MAX_CASE_ARTIFACTS`] artifacts.
    TooLarge,
    /// The case did not resolve.
    Unresolvable,
}

/// One lesson artifact the call looked at.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct RecentLesson {
    pub problem_id: String,
    pub lesson_id: String,
    /// When the lesson was observed, as its writer states.
    pub event_time_ms: i64,
    /// When the store created the lesson. This orders the candidates.
    pub created_at_ms: i64,
    /// `None` when the lesson is shown.
    pub skipped: Option<LessonSkip>,
    #[serde(skip)]
    pub lesson: ConditionalLesson,
}

/// The newest lesson artifacts of the projects in `project_ids`, at most
/// [`LESSON_WINDOW`] of them, newest first by creation time. The metadata
/// query cuts the window by creation time, so the final order uses the same
/// clock: the creation time is set by the store, while the event time is
/// stated by the writer and can be backdated. Each is marked shown or
/// skipped; at most `limit` are shown. A case resolves once, and no case
/// resolves after the places are full.
///
/// One metadata query per project and role finds the artifacts. Lessons of
/// other projects are never read, shared or not.
pub async fn recent_lessons<S: Store + ?Sized>(
    store: &S,
    tenant_id: &TenantId,
    project_ids: &[String],
    limit: usize,
) -> Result<Vec<RecentLesson>> {
    let mut found: HashMap<String, TaskArtifact> = HashMap::new();
    for project_id in project_ids {
        for role in [ROLE_LESSON, ROLE_CORRECTION] {
            let filters = TaskSearchFilters {
                artifact_role: Some(role.to_string()),
                project_id: Some(project_id.clone()),
                ..Default::default()
            };
            let chunk_ids = store
                .search_task_projection_chunk_ids(tenant_id, &filters, LESSON_WINDOW)
                .await?;
            for artifact in store
                .resolve_artifacts_for_chunks(tenant_id, &chunk_ids)
                .await?
                .into_values()
            {
                if artifact.project_id.as_option() == Some(project_id.as_str()) {
                    found.insert(artifact.artifact_id.clone(), artifact);
                }
            }
        }
    }
    let mut candidates = found.into_values().collect::<Vec<_>>();
    candidates.sort_by(|left, right| {
        right
            .timestamp_created
            .cmp(&left.timestamp_created)
            .then_with(|| right.artifact_id.cmp(&left.artifact_id))
    });
    candidates.truncate(LESSON_WINDOW);

    let mut cases: HashMap<String, CaseState> = HashMap::new();
    let mut shown = 0usize;
    let mut out = Vec::with_capacity(candidates.len());
    for artifact in candidates {
        let Some(lesson) = artifact.experience.as_ref().and_then(lesson_from_event) else {
            continue;
        };
        let skipped = if shown >= limit {
            Some(LessonSkip::OverLimit)
        } else {
            if !cases.contains_key(&lesson.problem_id) {
                let size = store
                    .count_task_artifacts(tenant_id, &artifact.task_id)
                    .await?;
                let state = if size > MAX_CASE_ARTIFACTS {
                    CaseState::TooLarge
                } else {
                    match resolve_case(store, tenant_id, &lesson.problem_id).await {
                        Ok(case) => CaseState::Resolved(Box::new(case)),
                        Err(_) => CaseState::Unresolvable,
                    }
                };
                cases.insert(lesson.problem_id.clone(), state);
            }
            match &cases[&lesson.problem_id] {
                CaseState::TooLarge => Some(LessonSkip::TooLarge),
                CaseState::Unresolvable => Some(LessonSkip::Unresolvable),
                CaseState::Resolved(case) if case.retired.is_some() => Some(LessonSkip::Retired),
                CaseState::Resolved(case) if !case.lesson_conflicts.is_empty() => {
                    Some(LessonSkip::Conflict)
                }
                CaseState::Resolved(case)
                    if !case
                        .current_lessons
                        .iter()
                        .any(|current| current.artifact_id == artifact.artifact_id) =>
                {
                    Some(LessonSkip::Superseded)
                }
                CaseState::Resolved(_) => None,
            }
        };
        if skipped.is_none() {
            shown += 1;
        }
        out.push(RecentLesson {
            problem_id: lesson.problem_id.clone(),
            lesson_id: artifact.artifact_id.clone(),
            event_time_ms: event_time(&artifact),
            created_at_ms: artifact.timestamp_created,
            skipped,
            lesson: lesson.clone(),
        });
    }
    Ok(out)
}

enum CaseState {
    Resolved(Box<ExperienceCase>),
    TooLarge,
    Unresolvable,
}

/// Shared lessons of one machine that a call resolves, newest first.
pub const HOST_LESSON_WINDOW: usize = 50;

/// Maximum age of a host lesson shown in startup `Host Gotchas` when a wall
/// clock is supplied. Older lessons stay searchable via `memd experience find`.
const HOST_LESSON_MAX_AGE_MS: i64 = 90 * 86_400_000;
const HOST_LESSON_DECAY_HALF_AGE_MS: i64 = 30 * 86_400_000;
const HOST_LESSON_DECAY_ZERO_AGE_MS: i64 = 60 * 86_400_000;

/// One shared lesson recorded for the current machine.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct HostLesson {
    pub problem_id: String,
    pub lesson_id: String,
    /// ID of the case in an external exchange, such as `EXP-17`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub shared_id: Option<String>,
    pub outcomes: OutcomeCounts,
    pub created_at_ms: i64,
    #[serde(skip)]
    pub lesson: ConditionalLesson,
}

/// True when a lesson's `machine` condition names `host`: the same name in any
/// letter case, or a `cluster:node` name of which one part is the short name
/// of `host` (`dori:ln009` matches the hosts `ln009`, `ln009.example.org` and
/// `dori`).
pub(crate) fn machine_matches_host(machine: &str, host: &str) -> bool {
    let machine = machine.trim().to_lowercase();
    let host = host.trim().to_lowercase();
    if machine.is_empty() || host.is_empty() {
        return false;
    }
    let short = |name: &str| name.split('.').next().unwrap_or(name).to_string();
    let host_short = short(&host);
    machine == host
        || machine
            .split(':')
            .any(|part| !part.is_empty() && short(part) == host_short)
}

/// Shared current lessons of the tenant whose `machine` condition names
/// `host_machine`, from any project, best first: by `helped - 2 * failed`
/// (not below zero), then executed before observed evidence, then newest.
///
/// Lessons of retired or conflicted cases, superseded lessons, and the cases
/// in `exclude_problem_ids` are left out. One metadata query per role finds
/// the lessons. Only the [`HOST_LESSON_WINDOW`] newest matching lessons are
/// resolved, and a case above [`MAX_CASE_ARTIFACTS`] is skipped, so a large
/// store cannot slow the call down without bound.
pub async fn recent_host_lessons<S: Store + ?Sized>(
    store: &S,
    tenant_id: &TenantId,
    host_machine: &str,
    exclude_problem_ids: &[String],
    limit: usize,
) -> Result<Vec<HostLesson>> {
    recent_host_lessons_at(
        store,
        tenant_id,
        host_machine,
        exclude_problem_ids,
        limit,
        None,
    )
    .await
}

/// Like [`recent_host_lessons`], with optional wall-clock freshness decay for
/// startup `memory.md` digests: when `now_ms` is `Some`, lessons older than 90
/// days are omitted from the startup list (they remain in `experience find`),
/// and `helped - 2 * failed` decays after 30 days (halved) and 60 days (zero)
/// so newer host lessons can surface.
pub async fn recent_host_lessons_at<S: Store + ?Sized>(
    store: &S,
    tenant_id: &TenantId,
    host_machine: &str,
    exclude_problem_ids: &[String],
    limit: usize,
    now_ms: Option<i64>,
) -> Result<Vec<HostLesson>> {
    if limit == 0 {
        return Ok(Vec::new());
    }
    const HOST_SCAN_LIMIT: usize = HOST_LESSON_WINDOW * 20;
    let visibility = super::outcome::visibility_changes(store, tenant_id).await?;
    let mut found: HashMap<String, TaskArtifact> = HashMap::new();
    for role in [ROLE_LESSON, ROLE_CORRECTION] {
        let filters = TaskSearchFilters {
            artifact_role: Some(role.to_string()),
            ..Default::default()
        };
        let chunk_ids = store
            .search_task_projection_chunk_ids(tenant_id, &filters, HOST_SCAN_LIMIT)
            .await?;
        for artifact in store
            .resolve_artifacts_for_chunks(tenant_id, &chunk_ids)
            .await?
            .into_values()
        {
            let on_host = artifact
                .experience
                .as_ref()
                .and_then(lesson_from_event)
                .is_some_and(|lesson| {
                    visibility
                        .get(&artifact.artifact_id)
                        .copied()
                        .unwrap_or(lesson.visibility)
                        == LessonVisibility::Shared
                        && !exclude_problem_ids.contains(&lesson.problem_id)
                        && lesson
                            .applicability
                            .machine
                            .as_deref()
                            .is_some_and(|machine| machine_matches_host(machine, host_machine))
                });
            if on_host {
                found.insert(artifact.artifact_id.clone(), artifact);
            }
        }
    }
    let observed_ms =
        |artifact: &TaskArtifact| event_time(artifact).min(artifact.timestamp_created);
    let mut candidates = found
        .into_values()
        .filter(|artifact| {
            let Some(now) = now_ms else {
                return true;
            };
            let obs = observed_ms(artifact);
            obs <= 0 || now.saturating_sub(obs) <= HOST_LESSON_MAX_AGE_MS
        })
        .collect::<Vec<_>>();
    candidates.sort_by(|left, right| {
        if now_ms.is_some() {
            observed_ms(right)
                .cmp(&observed_ms(left))
                .then_with(|| right.timestamp_created.cmp(&left.timestamp_created))
                .then_with(|| right.artifact_id.cmp(&left.artifact_id))
        } else {
            right
                .timestamp_created
                .cmp(&left.timestamp_created)
                .then_with(|| right.artifact_id.cmp(&left.artifact_id))
        }
    });
    candidates.truncate(HOST_LESSON_WINDOW);

    let mut cases: HashMap<String, Option<ExperienceCase>> = HashMap::new();
    let mut lessons: Vec<(i64, HostLesson)> = Vec::new();
    for artifact in candidates {
        let Some(lesson) = artifact.experience.as_ref().and_then(lesson_from_event) else {
            continue;
        };
        if !cases.contains_key(&lesson.problem_id) {
            let size = store
                .count_task_artifacts(tenant_id, &artifact.task_id)
                .await?;
            let case = if size > MAX_CASE_ARTIFACTS {
                None
            } else {
                resolve_case(store, tenant_id, &lesson.problem_id)
                    .await
                    .ok()
            };
            cases.insert(lesson.problem_id.clone(), case);
        }
        let Some(case) = &cases[&lesson.problem_id] else {
            continue;
        };
        let Some(lesson) = case
            .current_lessons
            .iter()
            .find(|current| current.artifact_id == artifact.artifact_id)
            .and_then(|current| current.experience.as_ref().and_then(lesson_from_event))
        else {
            continue;
        };
        if case.retired.is_some()
            || !case.lesson_conflicts.is_empty()
            || lesson.visibility != LessonVisibility::Shared
        {
            continue;
        }
        // Use the earlier of event time and store creation time so old imported
        // lessons do not masquerade as newly observed host gotchas.
        let obs = observed_ms(&artifact);
        lessons.push((
            obs,
            HostLesson {
                problem_id: lesson.problem_id.clone(),
                lesson_id: artifact.artifact_id.clone(),
                shared_id: shared_id_of(&artifact),
                outcomes: case.current_outcomes(),
                created_at_ms: artifact.timestamp_created,
                lesson: lesson.clone(),
            },
        ));
    }
    let net_helped = |observed_ms: i64, lesson: &HostLesson| {
        let raw = lesson.outcomes.net_helped().max(0);
        let Some(now) = now_ms else {
            return raw;
        };
        let age = if observed_ms > 0 {
            now.saturating_sub(observed_ms)
        } else {
            0
        };
        if age > HOST_LESSON_DECAY_ZERO_AGE_MS {
            0
        } else if age > HOST_LESSON_DECAY_HALF_AGE_MS {
            raw / 2
        } else {
            raw
        }
    };
    lessons.sort_by(|(left_obs, left), (right_obs, right)| {
        net_helped(*right_obs, right)
            .cmp(&net_helped(*left_obs, left))
            .then_with(|| {
                let executed =
                    |lesson: &HostLesson| lesson.lesson.evidence == LessonEvidence::Executed;
                executed(right).cmp(&executed(left))
            })
            .then_with(|| {
                if now_ms.is_some() {
                    right_obs
                        .cmp(left_obs)
                        .then_with(|| right.created_at_ms.cmp(&left.created_at_ms))
                } else {
                    right.created_at_ms.cmp(&left.created_at_ms)
                }
            })
            .then_with(|| right.lesson_id.cmp(&left.lesson_id))
    });
    lessons.truncate(limit);
    Ok(lessons.into_iter().map(|(_, lesson)| lesson).collect())
}
