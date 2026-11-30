use std::collections::{BTreeSet, HashMap, HashSet};

use serde::{Deserialize, Serialize};

use super::note::shared_id_of;
use super::recent::machine_matches_host;
use super::{
    lesson_from_event, problem_id, required_event, resolve_case, validation, ConditionalLesson,
    LessonEvidence, LessonVisibility, OutcomeCounts, Retirement, ROLE_CORRECTION, ROLE_LESSON,
};
use crate::error::Result;
use crate::store::{is_unsupported_store_capability, Store};
use crate::task_memory::{TaskArtifact, TaskSearchFilters};
use crate::types::{ProjectId, TenantId};

/// Lowest calibrated semantic score at which a lesson matches without a shared
/// lexical word.
///
/// Applies to raw un-normalized dense cosine similarities from
/// `Store::search_dense_scores` (where unrelated queries score ~0.05..0.25 and
/// genuine symptom/problem paraphrases score >= 0.45 once the lesson chunk
/// embeds problem, symptoms, applicability, and guidance) and to exact
/// substring matches in `text_fallback` (score 1.0).
pub const SEMANTIC_MIN_SCORE: f32 = 0.45;

/// True when a fallback `Store::search_with_scores` result is calibrated to
/// admit a zero-lexical-overlap lesson on its own.
fn score_is_exact(retrieval_mode: &str) -> bool {
    retrieval_mode == "text_fallback"
}

/// Scope, conditions and symptom text of a lesson search.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LessonQuery {
    pub tenant_id: TenantId,
    #[serde(default)]
    pub project_id: ProjectId,
    pub symptom: String,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub machine: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub tool: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub version: Option<String>,
    #[serde(default)]
    pub include_shared: bool,
    #[serde(default = "default_limit")]
    pub limit: usize,
    /// Abstain when a lesson states a condition the query leaves out, instead
    /// of returning the lesson with the condition listed as unverified.
    #[serde(default)]
    pub strict: bool,
    /// Also return lessons of retired cases.
    #[serde(default)]
    pub include_retired: bool,
    /// The machine the caller runs on. It ranks lessons of that machine first
    /// and never excludes a lesson, except with `strict`, where it stands in
    /// for an unstated `machine`.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub prefer_machine: Option<String>,
}

/// One current lesson that matched, with its match scores and case state.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ApplicableLesson {
    pub artifact: TaskArtifact,
    /// Query words found in the lesson: 2 for each in the symptom terms plus
    /// 1 for each in the guidance.
    pub lexical_score: usize,
    /// Whether memd ran the supporting check or the agent only observed it.
    pub evidence: LessonEvidence,
    /// Best store score of a retrieval row of the lesson, when the store
    /// returned one. Its scale depends on the search variant of the store;
    /// with hybrid search it is relative to the best hit of the query.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub semantic_score: Option<f32>,
    /// Conditions the lesson states and the query did not confirm, out of
    /// `machine`, `tool` and `version`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unverified_conditions: Vec<String>,
    /// ID of the case in an external exchange, such as `EXP-17`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shared_id: Option<String>,
    /// Reuse counts of the case, when it has any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcomes: Option<OutcomeCounts>,
    /// Set for a lesson of a retired case, which only `include_retired` returns.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retired: Option<Retirement>,
}

/// Structured reason why recall deliberately returned no lesson.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "reason", rename_all = "snake_case")]
pub enum RecallAbstention {
    NoMatch,
    UnknownRequiredCondition { fields: Vec<String> },
    Conflict { lesson_ids: Vec<String> },
}

/// Result of lesson recall. A conflict never degrades into an arbitrary pick.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum LessonRecall {
    Matches { lessons: Vec<ApplicableLesson> },
    Abstain { reason: RecallAbstention },
}

/// A current lesson with the state of its case.
struct Current {
    artifact: TaskArtifact,
    outcomes: OutcomeCounts,
    retired: Option<Retirement>,
}

/// A match and the sort keys that are not part of the output.
struct Ranked {
    item: ApplicableLesson,
    on_preferred_machine: bool,
}

/// Retrieve current lessons that match scope and symptom.
///
/// A lesson matches by words shared with its symptom terms or its guidance.
/// The store's own search scores the lessons too: the score ranks them, and
/// in a store with exact scores it also admits a lesson without a shared
/// word.
///
/// A lesson whose stated condition differs from the query never matches. A
/// condition the query leaves out is listed in `unverified_conditions`; with
/// `strict` it makes recall abstain instead. Conflicting current lessons
/// always make recall abstain.
pub async fn retrieve_lessons<S: Store + ?Sized>(
    store: &S,
    query: LessonQuery,
) -> Result<LessonRecall> {
    if query.symptom.trim().is_empty() {
        return Err(validation("symptom must not be empty"));
    }
    if query.limit == 0 {
        return Err(validation("limit must be greater than zero"));
    }

    let candidates = candidate_lessons(store, &query).await?;
    let mut problem_ids = BTreeSet::new();
    for artifact in candidates.values() {
        if let Some(id) = problem_id(required_event(artifact)?) {
            problem_ids.insert(id.to_string());
        }
    }

    let query_tokens = lexical_tokens(&query.symptom);
    let mut current = HashMap::new();
    let mut branch_conflicts = Vec::new();
    for problem_id in problem_ids {
        let case = resolve_case(store, &query.tenant_id, &problem_id).await?;
        let state = |artifact: TaskArtifact| Current {
            artifact,
            outcomes: case.outcomes,
            retired: case.retired.clone(),
        };
        for artifact in &case.current_lessons {
            current.insert(artifact.artifact_id.clone(), state(artifact.clone()));
        }
        for ids in &case.lesson_conflicts {
            for id in ids {
                if let Some(artifact) = case
                    .events
                    .iter()
                    .find(|artifact| artifact.artifact_id == *id)
                {
                    current.insert(id.clone(), state(artifact.clone()));
                }
            }
            branch_conflicts.push(ids.clone());
        }
    }

    let (semantic, semantic_calibrated) = semantic_scores(store, &query).await?;
    let admits = |score: Option<f32>| {
        semantic_calibrated && score.is_some_and(|score| score >= SEMANTIC_MIN_SCORE)
    };
    let mut unknown_fields = BTreeSet::new();
    let mut matches = Vec::new();
    for entry in current.values() {
        let artifact = &entry.artifact;
        let lesson = lesson_from_event(required_event(artifact)?)
            .expect("current lesson head must contain lesson data");
        if !scope_matches(artifact, lesson, &query) {
            continue;
        }
        if entry.retired.is_some() && !query.include_retired {
            continue;
        }
        let lexical_score = 2 * lexical_overlap(&query_tokens, &lesson.symptom_terms)
            + lexical_overlap(&query_tokens, std::slice::from_ref(&lesson.guidance));
        let semantic_score = semantic.get(&artifact.artifact_id).copied();
        if lexical_score == 0 && !admits(semantic_score) {
            continue;
        }
        let unverified_conditions = match conditions_match(lesson, &query) {
            ConditionMatch::Eligible => Vec::new(),
            ConditionMatch::Unknown(fields) if query.strict => {
                unknown_fields.extend(fields);
                continue;
            }
            ConditionMatch::Unknown(fields) => fields,
            ConditionMatch::Mismatch => continue,
        };
        matches.push(Ranked {
            on_preferred_machine: on_machine(lesson, query.prefer_machine.as_deref()),
            item: ApplicableLesson {
                artifact: artifact.clone(),
                lexical_score,
                evidence: lesson.evidence,
                semantic_score,
                unverified_conditions,
                shared_id: shared_id_of(artifact),
                outcomes: Some(entry.outcomes).filter(|counts| !counts.is_zero()),
                retired: entry.retired.clone(),
            },
        });
    }

    if matches.is_empty() {
        if !unknown_fields.is_empty() {
            return Ok(LessonRecall::Abstain {
                reason: RecallAbstention::UnknownRequiredCondition {
                    fields: unknown_fields.into_iter().collect(),
                },
            });
        }
        return Ok(LessonRecall::Abstain {
            reason: RecallAbstention::NoMatch,
        });
    }

    let matched_ids = matches
        .iter()
        .map(|ranked| ranked.item.artifact.artifact_id.as_str())
        .collect::<HashSet<_>>();
    for mut ids in branch_conflicts {
        if !ids.iter().any(|id| matched_ids.contains(id.as_str())) {
            continue;
        }
        ids.sort();
        ids.dedup();
        return Ok(LessonRecall::Abstain {
            reason: RecallAbstention::Conflict { lesson_ids: ids },
        });
    }

    let mut explicit_conflicts = BTreeSet::new();
    for ranked in &matches {
        let artifact = &ranked.item.artifact;
        let lesson = lesson_from_event(required_event(artifact)?)
            .expect("matched artifact must be a lesson");
        for conflict_id in &lesson.conflicts_with {
            if matched_ids.contains(conflict_id.as_str()) {
                explicit_conflicts.insert(artifact.artifact_id.clone());
                explicit_conflicts.insert(conflict_id.clone());
            }
        }
    }
    if !explicit_conflicts.is_empty() {
        return Ok(LessonRecall::Abstain {
            reason: RecallAbstention::Conflict {
                lesson_ids: explicit_conflicts.into_iter().collect(),
            },
        });
    }

    // Lessons with a confirmed tool and version come first, so a weak match
    // with unknown conditions cannot displace them. A machine that is only
    // unverified does not move a lesson down: it breaks ties further below,
    // so a lesson synced from another machine keeps its place by relevance.
    matches.sort_by(|left, right| {
        unverified_environment(&left.item)
            .cmp(&unverified_environment(&right.item))
            .then_with(|| combined_score(&right.item).total_cmp(&combined_score(&left.item)))
            .then_with(|| right.on_preferred_machine.cmp(&left.on_preferred_machine))
            .then_with(|| net_helped(&right.item).cmp(&net_helped(&left.item)))
            .then_with(|| {
                super::event_time(&right.item.artifact).cmp(&super::event_time(&left.item.artifact))
            })
            .then_with(|| {
                left.item
                    .artifact
                    .artifact_id
                    .cmp(&right.item.artifact.artifact_id)
            })
    });
    matches.truncate(query.limit);
    Ok(LessonRecall::Matches {
        lessons: matches.into_iter().map(|ranked| ranked.item).collect(),
    })
}

fn unverified_environment(item: &ApplicableLesson) -> bool {
    item.unverified_conditions
        .iter()
        .any(|field| field == "tool" || field == "version")
}

fn combined_score(item: &ApplicableLesson) -> f32 {
    item.lexical_score as f32 + item.semantic_score.unwrap_or(0.0)
}

fn net_helped(item: &ApplicableLesson) -> i64 {
    item.outcomes.map_or(0, |counts| counts.net_helped())
}

fn on_machine(lesson: &ConditionalLesson, host: Option<&str>) -> bool {
    match (lesson.applicability.machine.as_deref(), host) {
        (Some(machine), Some(host)) => machine_matches_host(machine, host),
        _ => false,
    }
}

/// Store scores of the query, by lesson artifact, paired with whether the
/// score scale is calibrated to admit zero-lexical-overlap matches.
///
/// Prefers raw un-normalized dense cosine similarity (`search_dense_scores`),
/// which stays calibrated even when hybrid reranking is the store's primary
/// mode; falls back to `search_with_scores` when no dense searcher is present.
async fn semantic_scores<S: Store + ?Sized>(
    store: &S,
    query: &LessonQuery,
) -> Result<(HashMap<String, f32>, bool)> {
    let k = query.limit.saturating_mul(10).clamp(30, 100);
    let (scored, calibrated) = match store
        .search_dense_scores(&query.tenant_id, &query.symptom, k)
        .await
    {
        Ok(Some(dense)) => (dense, true),
        Ok(None) => match store
            .search_with_scores(&query.tenant_id, &query.symptom, k)
            .await
        {
            Ok(scored) => (scored, score_is_exact(store.retrieval_mode())),
            Err(error) if is_unsupported_store_capability(&error) => {
                return Ok((HashMap::new(), false));
            }
            Err(error) => return Err(error),
        },
        Err(error) if is_unsupported_store_capability(&error) => {
            return Ok((HashMap::new(), false));
        }
        Err(error) => return Err(error),
    };
    let chunk_ids = scored
        .iter()
        .map(|(chunk, _)| chunk.chunk_id.clone())
        .collect::<Vec<_>>();
    let artifacts = store
        .resolve_artifacts_for_chunks(&query.tenant_id, &chunk_ids)
        .await?;
    let mut scores: HashMap<String, f32> = HashMap::new();
    for (chunk, score) in scored {
        if let Some(artifact) = artifacts.get(&chunk.chunk_id.to_string()) {
            let best = scores.entry(artifact.artifact_id.clone()).or_insert(score);
            *best = best.max(score);
        }
    }
    Ok((scores, calibrated))
}

async fn candidate_lessons<S: Store + ?Sized>(
    store: &S,
    query: &LessonQuery,
) -> Result<HashMap<String, TaskArtifact>> {
    let mut artifacts = HashMap::new();
    for role in [ROLE_LESSON, ROLE_CORRECTION] {
        let filters = TaskSearchFilters {
            artifact_role: Some(role.to_string()),
            project_id: if query.include_shared {
                None
            } else {
                query.project_id.as_option().map(str::to_string)
            },
            ..Default::default()
        };
        let chunk_ids = store
            .search_task_projection_chunk_ids(&query.tenant_id, &filters, EXHAUSTIVE_LIMIT)
            .await?;
        for artifact in store
            .resolve_artifacts_for_chunks(&query.tenant_id, &chunk_ids)
            .await?
            .into_values()
        {
            let shared = lesson_from_event(required_event(&artifact)?)
                .is_some_and(|lesson| lesson.visibility == LessonVisibility::Shared);
            if artifact.project_id == query.project_id || (query.include_shared && shared) {
                artifacts.insert(artifact.artifact_id.clone(), artifact);
            }
        }
    }
    Ok(artifacts)
}

fn scope_matches(artifact: &TaskArtifact, lesson: &ConditionalLesson, query: &LessonQuery) -> bool {
    artifact.project_id == query.project_id
        || (query.include_shared && lesson.visibility == LessonVisibility::Shared)
}

enum ConditionMatch {
    Eligible,
    Unknown(Vec<String>),
    Mismatch,
}

/// Compare the conditions of a lesson with the query. An explicit `machine`
/// compares exactly, as `tool` and `version` do. Without one, the preferred
/// machine confirms a lesson of that machine; a lesson of another machine is
/// excluded with `strict` and unverified otherwise.
fn conditions_match(lesson: &ConditionalLesson, query: &LessonQuery) -> ConditionMatch {
    let mut unknown = Vec::new();
    if let Some(required) = lesson.applicability.machine.as_deref() {
        match (query.machine.as_deref(), query.prefer_machine.as_deref()) {
            (Some(actual), _) if required != actual => return ConditionMatch::Mismatch,
            (Some(_), _) => {}
            (None, Some(host)) if machine_matches_host(required, host) => {}
            (None, Some(_)) if query.strict => return ConditionMatch::Mismatch,
            (None, _) => unknown.push("machine".to_string()),
        }
    }
    for (field, required, actual) in [
        (
            "tool",
            lesson.applicability.tool.as_deref(),
            query.tool.as_deref(),
        ),
        (
            "version",
            lesson.applicability.version.as_deref(),
            query.version.as_deref(),
        ),
    ] {
        match (required, actual) {
            (Some(_), None) => unknown.push(field.to_string()),
            (Some(required), Some(actual)) if required != actual => {
                return ConditionMatch::Mismatch;
            }
            _ => {}
        }
    }
    if unknown.is_empty() {
        ConditionMatch::Eligible
    } else {
        ConditionMatch::Unknown(unknown)
    }
}

fn lexical_overlap(query: &HashSet<String>, terms: &[String]) -> usize {
    let lesson_tokens = terms
        .iter()
        .flat_map(|term| lexical_tokens(term))
        .collect::<HashSet<_>>();
    query.intersection(&lesson_tokens).count()
}

pub(super) fn lexical_tokens(text: &str) -> HashSet<String> {
    text.split(|character: char| !character.is_alphanumeric())
        .filter(|token| token.len() > 1)
        .map(str::to_lowercase)
        .filter(|token| !is_stop_word(token))
        .collect()
}

fn is_stop_word(token: &str) -> bool {
    matches!(
        token,
        "a" | "an"
            | "and"
            | "are"
            | "as"
            | "at"
            | "be"
            | "by"
            | "for"
            | "from"
            | "in"
            | "is"
            | "it"
            | "not"
            | "of"
            | "on"
            | "or"
            | "that"
            | "the"
            | "this"
            | "to"
            | "was"
            | "with"
    )
}

const fn default_limit() -> usize {
    5
}

// Fits in SQLite's signed LIMIT parameter on 64-bit targets while remaining
// exhaustive for every realistic local store. The API never silently caps to
// a small candidate window.
pub(super) const EXHAUSTIVE_LIMIT: usize = usize::MAX / 2;
