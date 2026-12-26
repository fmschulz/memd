//! Read-only review of the stored cases: which lessons earned promotion to
//! durable guidance, and which ones fail.

use std::collections::{HashMap, HashSet};

use serde::{Deserialize, Serialize};

use super::note::shared_id_of;
use super::recall::{lexical_tokens, EXHAUSTIVE_LIMIT};
use super::{
    case_from_events, lesson_from_event, validation, ExperienceEvent, LessonEvidence,
    OutcomeCounts, TASK_PREFIX,
};
use crate::error::Result;
use crate::store::Store;
use crate::types::{ProjectId, TenantId};

/// Scope and thresholds of a reflection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReflectQuery {
    pub tenant_id: TenantId,
    #[serde(default)]
    pub project_id: ProjectId,
    /// Leave out the cases that other projects share.
    #[serde(default)]
    pub project_only: bool,
    /// `helped` count from which an active case is a promote candidate.
    #[serde(default = "default_min_helped")]
    pub min_helped: u64,
    /// Most entries in each list.
    #[serde(default = "default_limit")]
    pub limit: usize,
}

/// One case in a reflection list, shown through its newest current lesson.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ReflectCase {
    pub problem_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub shared_id: Option<String>,
    pub project_id: ProjectId,
    pub problem: String,
    pub guidance: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub machine: Option<String>,
    pub evidence: LessonEvidence,
    pub outcomes: OutcomeCounts,
    pub distinct_helped_cases: u64,
    /// Active cases with the same tool and machine and similar symptoms,
    /// this one included.
    pub cluster_size: usize,
    /// The other cases of the cluster.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub similar_problem_ids: Vec<String>,
}

/// Result of [`reflect`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Reflection {
    /// Active cases that helped at least `min_helped` times or belong to a
    /// cluster of two or more, strongest first.
    pub promote_candidates: Vec<ReflectCase>,
    /// Active cases with at least one failed reuse, most failures first.
    pub failing_cases: Vec<ReflectCase>,
    /// Active cases whose lesson rests on an observed check.
    pub unverified_observed_count: usize,
    /// Active cases whose lesson rests on a check memd ran.
    pub executed_count: usize,
    pub active_count: usize,
    pub retired_count: usize,
    /// Active cases without any recorded reuse.
    pub zero_reuse_count: usize,
}

struct Entry {
    case: ReflectCase,
    created_at_ms: i64,
    tokens: HashSet<String>,
}

/// Review the cases of the project and, unless `project_only`, the cases other
/// projects share. A case counts when it has a current lesson in that scope.
/// Nothing is written.
pub async fn reflect<S: Store + ?Sized>(store: &S, query: ReflectQuery) -> Result<Reflection> {
    if query.limit == 0 {
        return Err(validation("limit must be greater than zero"));
    }
    let project_filter = if query.project_only {
        query.project_id.as_option()
    } else {
        None
    };
    let mut tasks = store
        .list_tasks(&query.tenant_id, project_filter, EXHAUSTIVE_LIMIT)
        .await?;
    tasks.retain(|task| task.task_id.starts_with(TASK_PREFIX));

    let mut active = Vec::new();
    let mut retired_count = 0;
    for task in tasks {
        let events = store
            .list_task_artifacts(&query.tenant_id, &task.task_id)
            .await?;
        let Some(problem) = events
            .iter()
            .find(|artifact| matches!(artifact.experience, Some(ExperienceEvent::Problem { .. })))
            .cloned()
        else {
            continue;
        };
        // A case that does not resolve has no current lesson to review.
        let Ok(case) = case_from_events(problem, events) else {
            continue;
        };
        let case = if case.problem.project_id == query.project_id {
            case
        } else if query.project_only || !case.is_shared() {
            continue;
        } else {
            case.shared_view()
        };
        if !case.lesson_conflicts.is_empty() || has_explicit_conflict(&case.current_lessons) {
            continue;
        }
        let Some(artifact) = case.current_lessons.last() else {
            continue;
        };
        let lesson = lesson_from_event(artifact.experience.as_ref().expect("lesson head"))
            .expect("current lesson head must contain lesson data");
        if case.retired.is_some() {
            retired_count += 1;
            continue;
        }
        let problem = match &case.problem.experience {
            Some(ExperienceEvent::Problem { description, .. }) => description.clone(),
            _ => String::new(),
        };
        active.push(Entry {
            created_at_ms: artifact.timestamp_created,
            tokens: lesson
                .symptom_terms
                .iter()
                .flat_map(|term| lexical_tokens(term))
                .collect(),
            case: ReflectCase {
                problem_id: case.problem.artifact_id.clone(),
                shared_id: shared_id_of(artifact),
                project_id: case.problem.project_id.clone(),
                problem,
                guidance: lesson.guidance.clone(),
                tool: lesson.applicability.tool.clone(),
                machine: lesson.applicability.machine.clone(),
                evidence: lesson.evidence,
                outcomes: case.current_outcomes(),
                distinct_helped_cases: case.distinct_helped_cases(&artifact.artifact_id),
                cluster_size: 1,
                similar_problem_ids: Vec::new(),
            },
        });
    }
    mark_clusters(&mut active);

    let count = |keep: fn(&ReflectCase) -> bool| active.iter().filter(|e| keep(&e.case)).count();
    let unverified_observed_count = count(|case| case.evidence == LessonEvidence::Observed);
    let executed_count = count(|case| case.evidence == LessonEvidence::Executed);
    let zero_reuse_count = count(|case| case.outcomes.is_zero());
    let active_count = active.len();

    // Newest first, so the stable sorts below break ties by age.
    active.sort_by(|left, right| {
        right
            .created_at_ms
            .cmp(&left.created_at_ms)
            .then_with(|| left.case.problem_id.cmp(&right.case.problem_id))
    });
    let cases = active
        .into_iter()
        .map(|entry| entry.case)
        .collect::<Vec<_>>();
    let mut promote_candidates = cases
        .iter()
        .filter(|case| case.outcomes.helped >= query.min_helped || case.cluster_size >= 2)
        .cloned()
        .collect::<Vec<_>>();
    promote_candidates.sort_by(|left, right| {
        right
            .outcomes
            .net_helped()
            .cmp(&left.outcomes.net_helped())
            .then_with(|| right.cluster_size.cmp(&left.cluster_size))
    });
    promote_candidates.truncate(query.limit);
    let mut failing_cases = cases
        .into_iter()
        .filter(|case| case.outcomes.failed > 0)
        .collect::<Vec<_>>();
    failing_cases.sort_by_key(|case| std::cmp::Reverse(case.outcomes.failed));
    failing_cases.truncate(query.limit);

    Ok(Reflection {
        promote_candidates,
        failing_cases,
        unverified_observed_count,
        executed_count,
        active_count,
        retired_count,
        zero_reuse_count,
    })
}

/// Group the cases that repeat one another: the same tool and machine, at
/// least one of them stated, and symptom words of which at least half of the
/// shorter list is shared. A cluster is a set of cases connected by that
/// relation.
fn mark_clusters(entries: &mut [Entry]) {
    let mut groups: HashMap<(Option<String>, Option<String>), Vec<usize>> = HashMap::new();
    for (index, entry) in entries.iter().enumerate() {
        let key = (
            entry.case.tool.as_deref().map(str::to_lowercase),
            entry.case.machine.as_deref().map(str::to_lowercase),
        );
        if key.0.is_some() || key.1.is_some() {
            groups.entry(key).or_default().push(index);
        }
    }
    let mut cluster = (0..entries.len()).collect::<Vec<_>>();
    for members in groups.values() {
        for (position, &left) in members.iter().enumerate() {
            for &right in &members[position + 1..] {
                let shared = entries[left]
                    .tokens
                    .intersection(&entries[right].tokens)
                    .count();
                let shorter = entries[left].tokens.len().min(entries[right].tokens.len());
                if shared > 0 && shared * 2 >= shorter {
                    let (from, to) = (cluster[right], cluster[left]);
                    for id in &mut cluster {
                        if *id == from {
                            *id = to;
                        }
                    }
                }
            }
        }
    }
    let mut members: HashMap<usize, Vec<String>> = HashMap::new();
    for (index, entry) in entries.iter().enumerate() {
        members
            .entry(cluster[index])
            .or_default()
            .push(entry.case.problem_id.clone());
    }
    for (index, entry) in entries.iter_mut().enumerate() {
        let mut similar = members[&cluster[index]].clone();
        similar.retain(|id| *id != entry.case.problem_id);
        similar.sort();
        entry.case.cluster_size = similar.len() + 1;
        entry.case.similar_problem_ids = similar;
    }
}

fn has_explicit_conflict(current_lessons: &[crate::task_memory::TaskArtifact]) -> bool {
    let ids = current_lessons
        .iter()
        .map(|artifact| artifact.artifact_id.as_str())
        .collect::<HashSet<_>>();
    current_lessons.iter().any(|artifact| {
        artifact
            .experience
            .as_ref()
            .and_then(lesson_from_event)
            .is_some_and(|lesson| {
                lesson
                    .conflicts_with
                    .iter()
                    .any(|conflict| ids.contains(conflict.as_str()))
            })
    })
}

const fn default_min_helped() -> u64 {
    5
}

const fn default_limit() -> usize {
    20
}
