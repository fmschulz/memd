use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use super::note::shared_id_of;
use super::recent::machine_matches_host;
use super::{
    lesson_from_event, problem_id, required_event, validation, ConditionalLesson, LessonEvidence,
    LessonVisibility, OutcomeCounts, Retirement, ROLE_CORRECTION, ROLE_LESSON,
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
    /// Omit cases where twice the failure count exceeds the success count.
    #[serde(default)]
    pub exclude_failing: bool,
    /// The caller's machine breaks ranking ties. With `strict`, it stands in
    /// for an unstated `machine`.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub prefer_machine: Option<String>,
}

/// One current lesson that matched, with its match scores and case state.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ApplicableLesson {
    pub artifact: TaskArtifact,
    #[serde(default)]
    pub lesson_id: String,
    #[serde(default)]
    pub visibility: LessonVisibility,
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
    /// Reuse counts for the current lesson heads, when they have any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcomes: Option<OutcomeCounts>,
    /// Up to eight most recent distinct failures, in chronological order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub failed_attempts: Vec<String>,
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

/// One scoped list of problem IDs, in conflict resolution order.
type Scope = (TenantId, ProjectId, bool);
type Problem = (TenantId, String);

/// Derived state owned by the metadata store. A generation guards publication
/// across concurrent commits. Neither SQLite reads nor awaits hold the lock.
#[derive(Default)]
pub struct LessonIndex(parking_lot::Mutex<IndexState>);

#[derive(Default)]
struct IndexState {
    generation: u64,
    scopes: HashMap<Scope, Arc<[Problem]>>,
    cases: HashMap<Problem, Arc<CurrentCase>>,
}

const LESSON_INDEX_MAX_CASES: usize = 8192;

impl LessonIndex {
    pub(crate) fn invalidate(&self) {
        let mut state = self.0.lock();
        state.generation += 1;
        state.scopes.clear();
        state.cases.clear();
    }

    pub(crate) fn committed(&self, artifact: &TaskArtifact, links_changed: bool) {
        let mut state = self.0.lock();
        state.generation += 1;
        if links_changed || artifact.artifact_role.as_deref() == Some(super::ROLE_VISIBILITY) {
            state
                .scopes
                .retain(|(tenant, _, _), _| tenant != &artifact.tenant_id);
        }
        state
            .cases
            .retain(|_, case| case.task_id != artifact.task_id);
    }

    fn publish(
        &self,
        generation: u64,
        scope: Scope,
        ids: Arc<[Problem]>,
        cases: &[Arc<CurrentCase>],
        mut missing: Vec<usize>,
    ) -> bool {
        const MAX_SCOPES: usize = 16;
        let mut state = self.0.lock();
        if state.generation != generation {
            return false;
        }
        if state.scopes.len() >= MAX_SCOPES && !state.scopes.contains_key(&scope) {
            state.scopes.clear();
        }
        if state.cases.len() + missing.len() > LESSON_INDEX_MAX_CASES {
            state.cases.clear();
            missing = (0..ids.len()).collect();
        }
        for i in missing {
            state.cases.insert(ids[i].clone(), cases[i].clone());
        }
        state.scopes.insert(scope, ids);
        true
    }
}

struct CurrentCase {
    task_id: String,
    heads: Vec<Current>,
    conflicts: Vec<Vec<String>>,
    outcomes: OutcomeCounts,
    failed_attempts: Vec<String>,
    retired: Option<Retirement>,
}

struct Current {
    artifact: TaskArtifact,
    symptoms: HashSet<String>,
    guidance: HashSet<String>,
}

impl Current {
    fn lesson(&self) -> &ConditionalLesson {
        lesson_from_event(
            self.artifact
                .experience
                .as_ref()
                .expect("validated current lesson head must carry an experience event"),
        )
        .expect("validated current lesson head must contain lesson data")
    }
}

impl CurrentCase {
    fn build(case: super::ExperienceCase) -> Result<Self> {
        let mut heads = Vec::new();
        for artifact in case.lesson_heads() {
            let lesson = lesson_from_event(required_event(&artifact)?)
                .expect("current lesson head must contain lesson data");
            heads.push(Current {
                symptoms: lesson
                    .symptom_terms
                    .iter()
                    .flat_map(|term| lexical_tokens(term))
                    .collect(),
                guidance: lexical_tokens(&lesson.guidance),
                artifact,
            });
        }
        let failed_attempts = case
            .failed_actions()
            .into_iter()
            .take(8)
            .rev()
            .map(str::to_owned)
            .collect();
        Ok(Self {
            outcomes: case.current_outcomes(),
            task_id: case.problem.task_id,
            heads,
            conflicts: case.lesson_conflicts,
            failed_attempts,
            retired: case.retired,
        })
    }
}

async fn current_cases<S: Store + ?Sized>(
    store: &S,
    query: &LessonQuery,
) -> Result<Vec<Arc<CurrentCase>>> {
    // These bounds limit retained state only. Larger queries still resolve
    // every problem and keep every conflict until ranking is complete.
    let index = store.lesson_index();
    let scope = (
        query.tenant_id.clone(),
        query.project_id.clone(),
        query.include_shared,
    );
    let (generation, cached) = index
        .map(|index| {
            let state = index.0.lock();
            (state.generation, state.scopes.get(&scope).cloned())
        })
        .unwrap_or_default();
    let scope_miss = cached.is_none();
    let ids = match cached {
        Some(ids) => ids,
        None => candidate_problems(store, query).await?,
    };
    let mut cases = Vec::with_capacity(ids.len());
    let mut missing = Vec::new();
    {
        let state = index.map(|index| index.0.lock());
        for id in ids.iter() {
            let case = state
                .as_ref()
                .and_then(|state| state.cases.get(id))
                .cloned();
            if case.is_none() {
                missing.push(cases.len());
            }
            cases.push(case);
        }
    }
    for batch in missing.chunks(256) {
        let problems: Vec<_> = batch.iter().map(|&i| ids[i].1.as_str()).collect();
        let resolved = store
            .resolve_experience_cases(&query.tenant_id, &problems)
            .await?;
        for (&position, case) in batch.iter().zip(resolved) {
            cases[position] = Some(Arc::new(CurrentCase::build(case)?));
        }
    }
    let cases: Vec<_> = cases
        .into_iter()
        .collect::<Option<_>>()
        .ok_or_else(|| validation("store returned an incomplete case batch"))?;
    if let Some(index) =
        index.filter(|_| ids.len() <= LESSON_INDEX_MAX_CASES && (scope_miss || !missing.is_empty()))
    {
        index.publish(generation, scope, ids, &cases, missing);
    }
    Ok(cases)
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

    // Poll dense search first so its blocking inference can run during cold case loading.
    let (scores, cases) =
        tokio::join!(biased; semantic_scores(store, &query), current_cases(store, &query));
    let cases = cases?;
    let (semantic, semantic_calibrated) = scores?;
    let query_tokens = lexical_tokens(&query.symptom);
    let admits = |score: Option<f32>| {
        semantic_calibrated && score.is_some_and(|score| score >= SEMANTIC_MIN_SCORE)
    };
    let mut unknown_fields = BTreeSet::new();
    let mut matches = Vec::new();
    for case in &cases {
        if query.exclude_failing && case.outcomes.net_helped() < 0 {
            continue;
        }
        for entry in &case.heads {
            let artifact = &entry.artifact;
            let lesson = entry.lesson();
            if !scope_matches(artifact, lesson, &query) {
                continue;
            }
            if case.retired.is_some() && !query.include_retired {
                continue;
            }
            let lexical_score = 2 * query_tokens.intersection(&entry.symptoms).count()
                + query_tokens.intersection(&entry.guidance).count();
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
                    lesson_id: artifact.artifact_id.clone(),
                    visibility: lesson.visibility,
                    lexical_score,
                    evidence: lesson.evidence,
                    semantic_score,
                    unverified_conditions,
                    shared_id: shared_id_of(artifact),
                    outcomes: Some(case.outcomes).filter(|counts| !counts.is_zero()),
                    failed_attempts: case.failed_attempts.clone(),
                    retired: case.retired.clone(),
                },
            });
        }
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
    for ids in cases.iter().flat_map(|case| &case.conflicts) {
        if !ids.iter().any(|id| matched_ids.contains(id.as_str())) {
            continue;
        }
        let mut ids = ids.clone();
        ids.sort();
        ids.dedup();
        return Ok(LessonRecall::Abstain {
            reason: RecallAbstention::Conflict { lesson_ids: ids },
        });
    }

    let mut explicit_conflicts = BTreeSet::new();
    for ranked in &matches {
        let artifact = &ranked.item.artifact;
        let Some(lesson) = artifact.experience.as_ref().and_then(lesson_from_event) else {
            continue;
        };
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
            .then_with(|| effective_score(&right.item).total_cmp(&effective_score(&left.item)))
            .then_with(|| right.on_preferred_machine.cmp(&left.on_preferred_machine))
            .then_with(|| net_helped(&right.item).cmp(&net_helped(&left.item)))
            .then_with(|| {
                (right.item.evidence == LessonEvidence::Executed)
                    .cmp(&(left.item.evidence == LessonEvidence::Executed))
            })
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

// Only rank admitted matches. The raw scores still decide whether a lesson matches.
fn effective_score(item: &ApplicableLesson) -> f32 {
    let base = combined_score(item);
    let net = net_helped(item);
    if net > 0 {
        base + 0.25 * (1.0 + net as f32).ln().min(2.0)
    } else if net < 0 {
        base - 0.60 * (1.0 + net.unsigned_abs() as f32).ln().min(3.0)
    } else {
        base
    }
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

/// Both original lessons and corrections can carry a shared case ID.
pub(super) async fn lesson_artifacts<S: Store + ?Sized>(
    store: &S,
    tenant_id: &TenantId,
    project: Option<&str>,
) -> Result<Vec<TaskArtifact>> {
    let mut chunk_ids = Vec::new();
    for role in [ROLE_LESSON, ROLE_CORRECTION] {
        let filters = TaskSearchFilters {
            artifact_role: Some(role.to_string()),
            project_id: project.map(str::to_string),
            ..Default::default()
        };
        chunk_ids.extend(
            store
                .search_task_projection_chunk_ids(tenant_id, &filters, EXHAUSTIVE_LIMIT)
                .await?,
        );
    }
    Ok(store
        .resolve_artifacts_for_chunks(tenant_id, &chunk_ids)
        .await?
        .into_values()
        .collect())
}

async fn candidate_problems<S: Store + ?Sized>(
    store: &S,
    query: &LessonQuery,
) -> Result<Arc<[Problem]>> {
    let mut problems = BTreeSet::new();
    let visibility = if query.include_shared {
        super::outcome::visibility_changes(store, &query.tenant_id).await?
    } else {
        HashMap::new()
    };
    let project = if query.include_shared {
        None
    } else {
        query.project_id.as_option()
    };
    for artifact in lesson_artifacts(store, &query.tenant_id, project).await? {
        let event = required_event(&artifact)?;
        let shared = lesson_from_event(event).is_some_and(|lesson| {
            visibility
                .get(&artifact.artifact_id)
                .copied()
                .unwrap_or(lesson.visibility)
                == LessonVisibility::Shared
        });
        if artifact.project_id == query.project_id || (query.include_shared && shared) {
            if let Some(id) = problem_id(event) {
                problems.insert(id.to_string());
            }
        }
    }
    Ok(problems
        .into_iter()
        .map(|id| (query.tenant_id.clone(), id))
        .collect())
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

#[cfg(all(test, unix))]
#[tokio::test]
async fn warm_queries_rebuild_only_changed_cases() {
    use crate::experience::{
        record_case, record_outcome, CaseFile, ExperienceContext, ExperienceOutcomeKind,
    };
    use crate::store::persistent::{PersistentStore, PersistentStoreConfig};

    let dir = tempfile::tempdir().unwrap();
    let store = PersistentStore::open(PersistentStoreConfig {
        data_dir: dir.path().into(),
        enable_dense_search: false,
        enable_hybrid_search: false,
        ..Default::default()
    })
    .unwrap();
    let context: ExperienceContext =
        serde_json::from_str(r#"{"tenant_id":"tenant","project_id":"proj"}"#).unwrap();
    let case = |symptom: &str| -> CaseFile {
        serde_json::from_value(serde_json::json!({
            "problem": format!("submission failed with {symptom}"),
            "symptoms": [symptom],
            "fix": "retry submission",
            "check": {"method": "observed", "result": "job ran"}
        }))
        .unwrap()
    };
    let first_problem = record_case(&store, context.clone(), case("quota"), None, true)
        .await
        .unwrap()
        .problem_id;
    let mut query: LessonQuery =
        serde_json::from_str(r#"{"tenant_id":"tenant","project_id":"proj","symptom":"timeout"}"#)
            .unwrap();
    assert_eq!(
        retrieve_lessons(&store, query.clone()).await.unwrap(),
        LessonRecall::Abstain {
            reason: RecallAbstention::NoMatch
        }
    );
    let cached_ptr = |problem_id: &str| {
        let tenant = TenantId::new("tenant").unwrap();
        store
            .lesson_index()
            .unwrap()
            .0
            .lock()
            .cases
            .get(&(tenant, problem_id.to_string()))
            .cloned()
    };
    let first_before = cached_ptr(&first_problem).expect("first case should be cached");

    let second_problem = record_case(&store, context.clone(), case("timeout"), None, true)
        .await
        .unwrap()
        .problem_id;
    assert!(matches!(
        retrieve_lessons(&store, query.clone()).await.unwrap(),
        LessonRecall::Matches { .. }
    ));
    let first_after_insert = cached_ptr(&first_problem).expect("first case stays cached");
    let second_before = cached_ptr(&second_problem).expect("second case should be cached");
    assert!(Arc::ptr_eq(&first_before, &first_after_insert));

    query.symptom = "quota".into();
    retrieve_lessons(&store, query.clone()).await.unwrap();
    assert!(Arc::ptr_eq(
        &first_after_insert,
        &cached_ptr(&first_problem).unwrap()
    ));
    assert!(Arc::ptr_eq(
        &second_before,
        &cached_ptr(&second_problem).unwrap()
    ));

    record_outcome(
        &store,
        context,
        &second_problem,
        ExperienceOutcomeKind::Helped,
        None,
    )
    .await
    .unwrap();
    query.symptom = "timeout".into();
    let LessonRecall::Matches { lessons } = retrieve_lessons(&store, query).await.unwrap() else {
        panic!("expected matching lesson")
    };
    assert_eq!(lessons[0].outcomes.unwrap().helped, 1);
    // Unchanged first case was reused; mutated second case was rebuilt.
    assert!(Arc::ptr_eq(
        &first_after_insert,
        &cached_ptr(&first_problem).unwrap()
    ));
    assert!(!Arc::ptr_eq(
        &second_before,
        &cached_ptr(&second_problem).unwrap()
    ));
}

#[test]
fn stale_generation_publish_is_discarded() {
    let index = LessonIndex::default();
    let generation = index.0.lock().generation;
    let tenant = TenantId::new("tenant").unwrap();
    let scope = (tenant.clone(), ProjectId::from("proj"), true);
    let ids: Arc<[Problem]> = Arc::from([(tenant.clone(), "prob-1".to_string())]);
    let case = Arc::new(CurrentCase {
        task_id: "task-1".to_string(),
        heads: Vec::new(),
        conflicts: Vec::new(),
        outcomes: OutcomeCounts::default(),
        failed_attempts: Vec::new(),
        retired: None,
    });

    // A concurrent commit or invalidation bumps the generation before publish.
    index.invalidate();
    let published = index.publish(
        generation,
        scope.clone(),
        ids.clone(),
        std::slice::from_ref(&case),
        vec![0],
    );
    assert!(!published, "stale generation must not publish");
    let state = index.0.lock();
    assert!(state.scopes.is_empty());
    assert!(state.cases.is_empty());
}
