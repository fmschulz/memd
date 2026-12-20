//! Reuse of stored cases: non-blocking recall, outcome counts, retirement,
//! batch ingest, reflection and host lessons.

use std::path::Path;

use memd::experience::{
    export_bundle, import_bundle, recent_host_lessons, recent_host_lessons_at, record_case,
    record_cases_jsonl, record_outcome, reflect, resolve_case, retire_case, retrieve_lessons,
    CaseFile, ExperienceCase, ExperienceContext, ExperienceEvent, ExperienceOutcomeKind,
    LessonQuery, LessonRecall, NoteOutcome, OutcomeCounts, RecallAbstention, ReflectQuery,
    SEMANTIC_MIN_SCORE,
};
use memd::store::persistent::{PersistentStore, PersistentStoreConfig};
use memd::store::{ExternalMutationOutcome, MemoryStore, Store};
use memd::task_memory::TaskSearchFilters;
use memd::types::{ProjectId, TenantId};
use serde_json::{json, Value};

const TENANT: &str = "reuse_test";
const START_MS: i64 = 1_800_000_000_000;

fn tenant() -> TenantId {
    TenantId::new(TENANT).unwrap()
}

fn context(project: &str, time: i64) -> ExperienceContext {
    ExperienceContext {
        tenant_id: tenant(),
        project_id: ProjectId::from(project),
        agent_id: Some("integration-test".to_string()),
        session_id: None,
        observed_at_ms: Some(time),
        provenance: Default::default(),
    }
}

/// A shared case about a quota error. `applies_when` and the texts vary.
fn case_json(problem: &str, symptoms: &[&str], fix: &str, applies_when: Value) -> Value {
    json!({
        "problem": problem,
        "symptoms": symptoms,
        "fix": fix,
        "check": {"method": "observed", "result": "the job ran"},
        "applies_when": applies_when,
    })
}

async fn note<S: Store>(
    store: &S,
    project: &str,
    time: i64,
    case: Value,
    shared_id: Option<&str>,
) -> NoteOutcome {
    let case = CaseFile::parse(case.to_string().as_bytes()).unwrap();
    record_case(store, context(project, time), case, shared_id, false)
        .await
        .unwrap()
}

async fn quota_case<S: Store>(store: &S, project: &str, time: i64, applies: Value) -> NoteOutcome {
    note(
        store,
        project,
        time,
        case_json(
            "sbatch rejects the job on the login node",
            &["sbatch", "quota", "exceeded"],
            "Request the debug partition before the batch partition.",
            applies,
        ),
        None,
    )
    .await
}

fn query(project: &str, symptom: &str) -> LessonQuery {
    LessonQuery {
        tenant_id: tenant(),
        project_id: ProjectId::from(project),
        symptom: symptom.to_string(),
        machine: None,
        tool: None,
        version: None,
        include_shared: true,
        limit: 5,
        strict: false,
        include_retired: false,
        prefer_machine: None,
    }
}

async fn lessons<S: Store>(store: &S, query: LessonQuery) -> Vec<Value> {
    match retrieve_lessons(store, query).await.unwrap() {
        LessonRecall::Matches { lessons } => lessons
            .into_iter()
            .map(|lesson| serde_json::to_value(lesson).unwrap())
            .collect(),
        LessonRecall::Abstain { reason } => panic!("recall abstained: {reason:?}"),
    }
}

async fn abstention<S: Store>(store: &S, query: LessonQuery) -> RecallAbstention {
    match retrieve_lessons(store, query).await.unwrap() {
        LessonRecall::Abstain { reason } => reason,
        LessonRecall::Matches { lessons } => panic!("recall returned {} lessons", lessons.len()),
    }
}

fn persistent_store(path: &Path) -> PersistentStore {
    PersistentStore::open(PersistentStoreConfig {
        data_dir: path.to_path_buf(),
        enable_dense_search: false,
        enable_hybrid_search: false,
        backfill_hnsw_on_startup: false,
        ..Default::default()
    })
    .unwrap()
}

fn chunk_rows(path: &Path) -> usize {
    let connection = rusqlite::Connection::open(path.join("metadata.db")).unwrap();
    connection
        .query_row("SELECT COUNT(*) FROM chunks", [], |row| {
            row.get::<_, i64>(0)
        })
        .unwrap() as usize
}

fn unverified(lesson: &Value) -> Vec<&str> {
    lesson["unverified_conditions"]
        .as_array()
        .map(|fields| fields.iter().map(|field| field.as_str().unwrap()).collect())
        .unwrap_or_default()
}

#[tokio::test]
async fn a_condition_the_query_leaves_out_is_a_caveat_and_strict_abstains() {
    let store = MemoryStore::new();
    let stored = quota_case(
        &store,
        "project_a",
        START_MS,
        json!({"machine": "dori:ln009", "tool": "slurm", "version": "24.05"}),
    )
    .await;

    // Default mode: the lesson comes back with every unstated condition named.
    let found = lessons(&store, query("project_b", "sbatch quota exceeded")).await;
    assert_eq!(found.len(), 1);
    assert_eq!(found[0]["artifact"]["artifact_id"], stored.lesson_id);
    assert_eq!(unverified(&found[0]), ["machine", "tool", "version"]);

    // Conditions that the query states and that agree are verified.
    let mut exact = query("project_b", "sbatch quota exceeded");
    exact.machine = Some("dori:ln009".to_string());
    exact.tool = Some("slurm".to_string());
    exact.version = Some("24.05".to_string());
    let found = lessons(&store, exact.clone()).await;
    assert!(found[0].get("unverified_conditions").is_none(), "{found:?}");

    // A stated condition that differs excludes the lesson in both modes.
    for strict in [false, true] {
        let mut other_tool = exact.clone();
        other_tool.tool = Some("pbs".to_string());
        other_tool.strict = strict;
        assert_eq!(
            abstention(&store, other_tool).await,
            RecallAbstention::NoMatch
        );
    }

    // Strict mode keeps the old contract: an unstated condition abstains.
    let mut strict = query("project_b", "sbatch quota exceeded");
    strict.strict = true;
    assert_eq!(
        abstention(&store, strict).await,
        RecallAbstention::UnknownRequiredCondition {
            fields: vec![
                "machine".to_string(),
                "tool".to_string(),
                "version".to_string()
            ]
        }
    );
}

#[tokio::test]
async fn the_calling_machine_ranks_lessons_and_never_hides_one() {
    let store = MemoryStore::new();
    let remote = quota_case(
        &store,
        "project_a",
        START_MS,
        json!({"machine": "dori:ln009"}),
    )
    .await;
    let local = note(
        &store,
        "project_a",
        START_MS + 100,
        case_json(
            "sbatch rejects the job on the workstation",
            &["sbatch", "quota", "exceeded"],
            "Lower the memory request below the workstation limit.",
            json!({"machine": "nelli-gpu"}),
        ),
        None,
    )
    .await;

    // On nelli-gpu both lessons come back. The remote one was hidden when the
    // calling machine was the `machine` filter.
    let mut on_host = query("project_b", "sbatch quota exceeded");
    on_host.prefer_machine = Some("nelli-gpu".to_string());
    let found = lessons(&store, on_host.clone()).await;
    assert_eq!(found.len(), 2, "{found:?}");
    assert_eq!(found[0]["artifact"]["artifact_id"], local.lesson_id);
    assert!(found[0].get("unverified_conditions").is_none());
    assert_eq!(found[1]["artifact"]["artifact_id"], remote.lesson_id);
    assert_eq!(unverified(&found[1]), ["machine"]);

    // A cluster node name matches the short host name of the caller.
    let mut on_node = query("project_b", "sbatch quota exceeded");
    on_node.prefer_machine = Some("ln009.dori.example.org".to_string());
    let found = lessons(&store, on_node).await;
    assert_eq!(found[0]["artifact"]["artifact_id"], remote.lesson_id);
    assert!(found[0].get("unverified_conditions").is_none());

    // With `strict` the calling machine filters, as it did before.
    on_host.strict = true;
    let found = lessons(&store, on_host).await;
    assert_eq!(found.len(), 1);
    assert_eq!(found[0]["artifact"]["artifact_id"], local.lesson_id);

    // An explicit machine always filters.
    let mut explicit = query("project_b", "sbatch quota exceeded");
    explicit.machine = Some("fw13".to_string());
    assert_eq!(
        abstention(&store, explicit).await,
        RecallAbstention::NoMatch
    );
}

#[tokio::test]
async fn confirmed_tool_and_version_rank_before_relevance_and_reuse_breaks_ties() {
    let store = MemoryStore::new();
    // Three symptom words match, but the tool is not confirmed.
    let unconfirmed = quota_case(&store, "project_a", START_MS, json!({"tool": "slurm"})).await;
    // One symptom word matches and no condition is open.
    let confirmed = note(
        &store,
        "project_a",
        START_MS + 100,
        case_json(
            "disk quota on scratch",
            &["quota"],
            "Clear the scratch directory.",
            json!({}),
        ),
        None,
    )
    .await;
    let found = lessons(&store, query("project_a", "sbatch quota exceeded")).await;
    assert_eq!(found[0]["artifact"]["artifact_id"], confirmed.lesson_id);
    assert_eq!(found[0]["lexical_score"], 2);
    assert_eq!(found[1]["artifact"]["artifact_id"], unconfirmed.lesson_id);
    assert_eq!(found[1]["lexical_score"], 6);

    // Equal scores: the case that helped more comes first, a failure counts
    // twice, and the newer case wins when nothing else differs.
    let older = note(
        &store,
        "project_a",
        START_MS + 200,
        case_json("conda solver stalls", &["conda"], "Use mamba.", json!({})),
        None,
    )
    .await;
    let newer = note(
        &store,
        "project_a",
        START_MS + 300,
        case_json("conda env is broken", &["conda"], "Recreate it.", json!({})),
        None,
    )
    .await;
    let order = |found: Vec<Value>| {
        found
            .iter()
            .map(|lesson| {
                lesson["artifact"]["artifact_id"]
                    .as_str()
                    .unwrap()
                    .to_string()
            })
            .collect::<Vec<_>>()
    };
    let conda = query("project_a", "conda");
    assert_eq!(
        order(lessons(&store, conda.clone()).await),
        [newer.lesson_id.clone(), older.lesson_id.clone()]
    );
    outcome(&store, "project_a", &older.problem_id, "helped").await;
    assert_eq!(
        order(lessons(&store, conda.clone()).await),
        [older.lesson_id.clone(), newer.lesson_id.clone()]
    );
    outcome(&store, "project_a", &older.problem_id, "failed").await;
    assert_eq!(
        order(lessons(&store, conda).await),
        [newer.lesson_id, older.lesson_id]
    );
}

#[tokio::test]
async fn guidance_words_match_with_half_the_weight_of_symptom_words() {
    let store = MemoryStore::new();
    quota_case(&store, "project_a", START_MS, json!({})).await;
    // "partition" is only in the guidance; "quota" is a symptom term.
    let found = lessons(&store, query("project_a", "partition")).await;
    assert_eq!(found[0]["lexical_score"], 1);
    let found = lessons(&store, query("project_a", "quota partition")).await;
    assert_eq!(found[0]["lexical_score"], 3);
}

/// `MemoryStore` and the substring fallback score a row 1.0 when it holds the
/// whole query. That is above the threshold, so a lesson matches without a
/// shared word, and the score is reported.
#[tokio::test]
async fn a_store_score_above_the_threshold_matches_without_a_shared_word() {
    let dir = tempfile::tempdir().unwrap();
    let persistent = persistent_store(dir.path());
    let memory = MemoryStore::new();
    quota_case(&memory, "project_a", START_MS, json!({})).await;
    quota_case(&persistent, "project_a", START_MS, json!({})).await;

    // The row of a lesson holds its role; no symptom or guidance word does.
    for found in [
        lessons(&memory, query("project_a", "experience_lesson")).await,
        lessons(&persistent, query("project_a", "experience_lesson")).await,
    ] {
        assert_eq!(found.len(), 1);
        assert_eq!(found[0]["lexical_score"], 0);
        let score = found[0]["semantic_score"].as_f64().unwrap() as f32;
        assert!(score >= SEMANTIC_MIN_SCORE, "{score}");
    }
    // A query that neither the words nor the store match still abstains.
    assert_eq!(
        abstention(&memory, query("project_a", "kernel panic")).await,
        RecallAbstention::NoMatch
    );
}

async fn outcome<S: Store>(store: &S, project: &str, problem_id: &str, kind: &str) -> Value {
    let kind: ExperienceOutcomeKind = serde_json::from_value(json!(kind)).unwrap();
    let recorded = record_outcome(store, context(project, START_MS), problem_id, kind, None)
        .await
        .unwrap();
    serde_json::to_value(recorded).unwrap()
}

#[tokio::test]
async fn recall_tracks_new_outcomes_and_retirement_across_open_stores() {
    let dir = tempfile::tempdir().unwrap();
    let writer = persistent_store(dir.path());
    let stored = quota_case(&writer, "project_a", START_MS, json!({})).await;
    let reader = PersistentStore::open(PersistentStoreConfig {
        data_dir: dir.path().to_path_buf(),
        read_only: true,
        enable_dense_search: false,
        enable_hybrid_search: false,
        ..Default::default()
    })
    .unwrap();
    let q = query("project_a", "quota partition");
    for store in [&writer, &reader] {
        let found = lessons(store, q.clone()).await;
        assert_eq!(found[0]["lexical_score"], 3);
        assert!(found[0].get("outcomes").is_none());
    }
    outcome(&writer, "project_a", &stored.problem_id, "helped").await;
    for store in [&writer, &reader] {
        assert_eq!(lessons(store, q.clone()).await[0]["outcomes"]["helped"], 1);
    }
    retire_case(
        &writer,
        context("project_a", START_MS),
        &stored.problem_id,
        "quota removed".into(),
        None,
    )
    .await
    .unwrap();
    for store in [&writer, &reader] {
        assert_eq!(
            abstention(store, q.clone()).await,
            RecallAbstention::NoMatch
        );
        let mut audit = q.clone();
        audit.include_retired = true;
        assert_eq!(
            lessons(store, audit).await[0]["retired"]["reason"],
            "quota removed"
        );
    }
}

#[tokio::test]
async fn recall_refreshes_after_the_worker_detects_an_external_link_change() {
    let dir = tempfile::tempdir().unwrap();
    let store = persistent_store(dir.path());
    let case = quota_case(&store, "project_a", START_MS, json!({})).await;
    let q = query("project_a", "quota");
    assert_eq!(lessons(&store, q.clone()).await.len(), 1);
    store.rebaseline_external_mutation_probe();

    // Change the role of an existing link without changing any row counts.
    let peer = rusqlite::Connection::open(dir.path().join("metadata.db")).unwrap();
    let changed = peer
        .execute(
            "UPDATE artifact_links SET link_kind = 'retrieval_projection_part'
             WHERE artifact_id = ?1 AND link_kind = 'retrieval_projection'",
            [case.lesson_id],
        )
        .unwrap();
    assert_eq!(changed, 1);
    assert!(matches!(
        store.probe_external_mutation().await,
        ExternalMutationOutcome::External { .. }
    ));
    assert_eq!(abstention(&store, q).await, RecallAbstention::NoMatch);
}

#[tokio::test]
async fn recall_drops_a_lesson_when_its_last_projection_link_is_purged() {
    let dir = tempfile::tempdir().unwrap();
    let store = persistent_store(dir.path());
    quota_case(&store, "project_a", START_MS, json!({})).await;
    let ids = store
        .search_task_projection_chunk_ids(
            &tenant(),
            &TaskSearchFilters {
                artifact_role: Some("experience_lesson".into()),
                ..Default::default()
            },
            10,
        )
        .await
        .unwrap();
    assert_eq!(ids.len(), 1);
    let q = query("project_a", "quota");
    assert_eq!(lessons(&store, q.clone()).await.len(), 1);
    assert!(store.delete(&tenant(), &ids[0]).await.unwrap());
    assert_eq!(
        store
            .metadata()
            .hard_delete_chunks(&tenant(), &ids)
            .unwrap(),
        1
    );
    assert_eq!(abstention(&store, q).await, RecallAbstention::NoMatch);
}

#[tokio::test]
async fn outcomes_add_up_and_never_become_searchable_rows() {
    let dir = tempfile::tempdir().unwrap();
    let store = persistent_store(dir.path());
    let stored = quota_case(&store, "project_a", START_MS, json!({})).await;
    let rows = chunk_rows(dir.path());

    // A stored case without outcome events keeps its JSON shape.
    let case = resolve_case(&store, &tenant(), &stored.problem_id)
        .await
        .unwrap();
    let json = serde_json::to_value(&case).unwrap();
    assert!(json.get("outcomes").is_none() && json.get("retired").is_none());
    let restored: ExperienceCase = serde_json::from_value(json).unwrap();
    assert_eq!(restored, case);

    outcome(&store, "project_a", &stored.problem_id, "helped").await;
    outcome(&store, "project_a", &stored.problem_id, "helped").await;
    outcome(&store, "project_a", &stored.problem_id, "not_applicable").await;
    // Another project reports on the shared lesson it reused.
    let last = outcome(&store, "project_b", &stored.problem_id, "failed").await;
    assert_eq!(last["lesson_id"], stored.lesson_id);
    assert_eq!(
        last["outcomes"],
        json!({"helped": 2, "failed": 1, "not_applicable": 1})
    );

    let case = resolve_case(&store, &tenant(), &stored.problem_id)
        .await
        .unwrap();
    assert_eq!(
        case.outcomes,
        OutcomeCounts {
            helped: 2,
            failed: 1,
            not_applicable: 1
        }
    );
    assert_eq!(case.events.len(), 4 + 4);
    assert_eq!(chunk_rows(dir.path()), rows, "an outcome wrote a chunk row");

    let found = lessons(&store, query("project_b", "sbatch quota")).await;
    assert_eq!(
        found[0]["outcomes"],
        json!({"helped": 2, "failed": 1, "not_applicable": 1})
    );
}

#[tokio::test]
async fn a_project_only_case_takes_no_outcome_or_retirement_from_another_project() {
    let store = MemoryStore::new();
    let mut case = case_json("private", &["private"], "Keep it.", json!({}));
    case["visibility"] = json!("project");
    let stored = note(&store, "project_a", START_MS, case, None).await;

    let error = record_outcome(
        &store,
        context("project_b", START_MS),
        &stored.problem_id,
        ExperienceOutcomeKind::Helped,
        None,
    )
    .await
    .unwrap_err();
    assert!(error.to_string().contains("another project"), "{error}");
    let error = retire_case(
        &store,
        context("project_b", START_MS),
        &stored.problem_id,
        "not mine".to_string(),
        None,
    )
    .await
    .unwrap_err();
    assert!(error.to_string().contains("another project"), "{error}");
}

#[tokio::test]
async fn a_retired_case_leaves_recall_until_asked_for() {
    let store = MemoryStore::new();
    let stored = quota_case(&store, "project_a", START_MS, json!({})).await;

    let retired = retire_case(
        &store,
        context("project_a", START_MS),
        &stored.problem_id,
        "the partition was removed".to_string(),
        Some("EXP-99".to_string()),
    )
    .await
    .unwrap();
    assert!(retired.changed);
    assert_eq!(retired.retired.reason, "the partition was removed");
    assert_eq!(retired.retired.superseded_by.as_deref(), Some("EXP-99"));

    assert_eq!(
        abstention(&store, query("project_a", "sbatch quota")).await,
        RecallAbstention::NoMatch
    );
    let mut with_retired = query("project_a", "sbatch quota");
    with_retired.include_retired = true;
    let found = lessons(&store, with_retired).await;
    assert_eq!(found[0]["retired"]["reason"], "the partition was removed");
    assert_eq!(found[0]["retired"]["superseded_by"], "EXP-99");

    // The same retirement again writes nothing.
    let events = |case: ExperienceCase| case.events.len();
    let before = events(
        resolve_case(&store, &tenant(), &stored.problem_id)
            .await
            .unwrap(),
    );
    let again = retire_case(
        &store,
        context("project_a", START_MS),
        &stored.problem_id,
        "the partition was removed".to_string(),
        Some("EXP-99".to_string()),
    )
    .await
    .unwrap();
    assert!(!again.changed);
    let case = resolve_case(&store, &tenant(), &stored.problem_id)
        .await
        .unwrap();
    assert_eq!(events(case), before);
}

#[tokio::test]
async fn a_bundle_carries_outcomes_and_retirement_without_rows_for_them() {
    let source = MemoryStore::new();
    let stored = quota_case(&source, "project_a", START_MS, json!({})).await;
    outcome(&source, "project_a", &stored.problem_id, "helped").await;
    retire_case(
        &source,
        context("project_a", START_MS),
        &stored.problem_id,
        "obsolete".to_string(),
        None,
    )
    .await
    .unwrap();
    let bundle = export_bundle(&source, &tenant(), std::slice::from_ref(&stored.problem_id))
        .await
        .unwrap();
    assert_eq!(bundle.artifacts.len(), 4 + 2);

    let dir = tempfile::tempdir().unwrap();
    let target = persistent_store(dir.path());
    let report = import_bundle(&target, &tenant(), bundle.clone())
        .await
        .unwrap();
    assert_eq!(report.inserted_artifact_ids.len(), 6);
    // Problem, attempt, check and lesson get a row; the two state events none.
    assert_eq!(chunk_rows(dir.path()), 4);
    let case = resolve_case(&target, &tenant(), &stored.problem_id)
        .await
        .unwrap();
    assert_eq!(case.outcomes.helped, 1);
    assert_eq!(case.retired.unwrap().reason, "obsolete");

    let replay = import_bundle(&target, &tenant(), bundle).await.unwrap();
    assert!(replay.inserted_artifact_ids.is_empty());
    assert_eq!(replay.replayed_artifact_ids.len(), 6);
}

async fn task_count<S: Store>(store: &S) -> usize {
    store.list_tasks(&tenant(), None, 1000).await.unwrap().len()
}

fn envelope(shared_id: &str, fix: &str, extra: Value) -> String {
    let mut line = json!({
        "case": case_json(
            &format!("problem of {shared_id}"),
            &["sbatch", shared_id],
            fix,
            json!({"machine": "dori"}),
        ),
        "shared_id": shared_id,
    });
    for (key, value) in extra.as_object().unwrap() {
        line[key] = value.clone();
    }
    line.to_string()
}

async fn ingest<S: Store>(store: &S, project: &str, lines: &[String]) -> Value {
    let report = record_cases_jsonl(store, context(project, START_MS), &lines.join("\n"), true)
        .await
        .unwrap();
    serde_json::to_value(report).unwrap()
}

#[tokio::test]
async fn a_jsonl_batch_stores_new_cases_and_only_syncs_the_ones_it_knows() {
    let dir = tempfile::tempdir().unwrap();
    let store = persistent_store(dir.path());
    let raw = case_json("plain case", &["plain"], "Do the plain thing.", json!({})).to_string();
    let lines = vec![
        raw.clone(),
        String::new(),
        envelope(
            "EXP-1",
            "First fix.",
            json!({"project": "hub_project", "outcomes": {"helped": 7, "failed": 1, "not_applicable": 0}}),
        ),
        envelope(
            "EXP-2",
            "Second fix.",
            json!({"retired": {"reason": "wrong", "superseded_by": "EXP-1", "at": "2026-11-30T00:00:00Z", "by": "owner"}}),
        ),
        "{not json".to_string(),
        json!({"case": {"problem": "p"}, "shared_id": "EXP-3"}).to_string(),
        envelope("EXP-4", "Fourth fix.", json!({"retired": true})),
        envelope("EXP-5", "Fifth fix.", json!({"surprise": 1})),
        envelope("EXP-6", "Sixth fix.", json!({"retired": {"reason": "  "}})),
    ];

    let report = ingest(&store, "project_a", &lines).await;
    assert_eq!(report["processed"], 8, "{report}");
    assert_eq!(report["created"], 3);
    assert_eq!(report["updated"], 0);
    assert_eq!(report["replayed"], 0);
    assert_eq!(report["failed"], 5);
    let failed_lines = report["errors"]
        .as_array()
        .unwrap()
        .iter()
        .map(|error| error["line"].as_u64().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(failed_lines, [5, 6, 7, 8, 9]);
    // A compact case has one row, its lesson. Sync events have none. Failed
    // lines (including EXP-6 with blank retired.reason) leave zero writes.
    assert_eq!(chunk_rows(dir.path()), 3);
    assert_eq!(task_count(&store).await, 3);

    // The envelope's project, counts and retirement reached the store.
    let mut all = query("hub_project", "sbatch");
    all.include_retired = true;
    let found = lessons(&store, all.clone()).await;
    let by_shared_id = |found: &[Value], id: &str| {
        found
            .iter()
            .find(|lesson| lesson["shared_id"] == id)
            .unwrap_or_else(|| panic!("{id} not found"))
            .clone()
    };
    let first = by_shared_id(&found, "EXP-1");
    assert_eq!(first["artifact"]["project_id"], "hub_project");
    assert_eq!(
        first["outcomes"],
        json!({"helped": 7, "failed": 1, "not_applicable": 0})
    );
    assert_eq!(by_shared_id(&found, "EXP-2")["retired"]["reason"], "wrong");

    // The same file again changes nothing.
    assert_eq!(task_count(&store).await, 3);
    let report = ingest(&store, "project_a", &lines).await;
    assert_eq!(report["created"], 0, "{report}");
    assert_eq!(report["replayed"], 3);
    assert_eq!(report["updated"], 0);
    assert_eq!(task_count(&store).await, 3);

    // New counts and a lifted retirement update the stored cases, also when
    // the batch runs from another project and the text of the case changed.
    let report = ingest(
        &store,
        "project_z",
        &[
            envelope(
                "EXP-1",
                "Edited fix.",
                json!({"outcomes": {"helped": 9, "failed": 1}}),
            ),
            envelope("EXP-2", "Second fix.", json!({"retired": false})),
            envelope("EXP-2", "Second fix.", json!({"retired": null})),
        ],
    )
    .await;
    assert_eq!(report["updated"], 2, "{report}");
    assert_eq!(report["replayed"], 1);
    assert_eq!(report["created"], 0);
    assert_eq!(task_count(&store).await, 3);
    let found = lessons(&store, all).await;
    assert_eq!(by_shared_id(&found, "EXP-1")["outcomes"]["helped"], 9);
    assert!(by_shared_id(&found, "EXP-2").get("retired").is_none());

    // A local outcome adds to the synced baseline; the next sync of the same
    // counts sees no change.
    let first_problem = first["artifact"]["experience"]["problem_id"]
        .as_str()
        .unwrap();
    let recorded = outcome(&store, "hub_project", first_problem, "helped").await;
    assert_eq!(recorded["outcomes"]["helped"], 10);
    let report = ingest(
        &store,
        "project_a",
        &[envelope(
            "EXP-1",
            "First fix.",
            json!({"outcomes": {"helped": 9, "failed": 1}}),
        )],
    )
    .await;
    assert_eq!(report["replayed"], 1, "{report}");
    let case = resolve_case(&store, &tenant(), first_problem)
        .await
        .unwrap();
    assert_eq!(case.outcomes.helped, 10);
    let syncs = case
        .events
        .iter()
        .filter(|event| matches!(event.experience, Some(ExperienceEvent::OutcomeSync { .. })))
        .count();
    assert_eq!(syncs, 2);
}

#[tokio::test]
async fn reflect_names_promote_candidates_and_failing_cases_and_writes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let store = persistent_store(dir.path());
    let slurm = json!({"tool": "slurm", "machine": "dori"});
    let helped = quota_case(&store, "project_a", START_MS, slurm.clone()).await;
    for _ in 0..3 {
        outcome(&store, "project_a", &helped.problem_id, "helped").await;
    }
    // Same tool and machine, and two of three symptom words: a repeat.
    let repeat = note(
        &store,
        "project_a",
        START_MS + 100,
        case_json(
            "sbatch quota again",
            &["sbatch", "quota", "again"],
            "Check the account first.",
            slurm.clone(),
        ),
        None,
    )
    .await;
    // Same tool and machine, other symptoms: not a repeat.
    let failing = note(
        &store,
        "project_a",
        START_MS + 200,
        case_json(
            "srun hangs",
            &["srun", "hangs"],
            "Pass --pty.",
            slurm.clone(),
        ),
        None,
    )
    .await;
    outcome(&store, "project_a", &failing.problem_id, "failed").await;
    let retired = note(
        &store,
        "project_a",
        START_MS + 300,
        case_json("old", &["old"], "Old advice.", json!({})),
        None,
    )
    .await;
    retire_case(
        &store,
        context("project_a", START_MS),
        &retired.problem_id,
        "obsolete".to_string(),
        None,
    )
    .await
    .unwrap();
    // Another project: its shared case counts, its private case does not.
    note(
        &store,
        "project_b",
        START_MS + 400,
        case_json(
            "shared elsewhere",
            &["elsewhere"],
            "Shared advice.",
            json!({}),
        ),
        None,
    )
    .await;
    let mut private = case_json(
        "private elsewhere",
        &["private"],
        "Private advice.",
        json!({}),
    );
    private["visibility"] = json!("project");
    note(&store, "project_b", START_MS + 500, private, None).await;

    let reflect_query = |project_only: bool, min_helped: u64| ReflectQuery {
        tenant_id: tenant(),
        project_id: ProjectId::from("project_a"),
        project_only,
        min_helped,
        limit: 20,
    };
    let artifacts_before = store.list_tasks(&tenant(), None, 1000).await.unwrap();
    let reflection = reflect(&store, reflect_query(false, 3)).await.unwrap();
    assert_eq!(
        store.list_tasks(&tenant(), None, 1000).await.unwrap(),
        artifacts_before
    );

    assert_eq!(reflection.active_count, 4);
    assert_eq!(reflection.retired_count, 1);
    assert_eq!(reflection.unverified_observed_count, 4);
    assert_eq!(reflection.executed_count, 0);
    assert_eq!(reflection.zero_reuse_count, 2);
    let ids = |cases: &[memd::experience::ReflectCase]| {
        cases
            .iter()
            .map(|case| case.problem_id.clone())
            .collect::<Vec<_>>()
    };
    // The case that helped leads; its repeat follows through the cluster.
    assert_eq!(
        ids(&reflection.promote_candidates),
        [helped.problem_id.clone(), repeat.problem_id.clone()]
    );
    assert_eq!(reflection.promote_candidates[0].cluster_size, 2);
    assert_eq!(
        reflection.promote_candidates[0].similar_problem_ids,
        std::slice::from_ref(&repeat.problem_id)
    );
    assert_eq!(
        ids(&reflection.failing_cases),
        std::slice::from_ref(&failing.problem_id)
    );

    // A higher threshold leaves the cluster as the only reason.
    let stricter = reflect(&store, reflect_query(false, 4)).await.unwrap();
    assert_eq!(stricter.promote_candidates.len(), 2);
    assert!(stricter
        .promote_candidates
        .iter()
        .all(|case| case.cluster_size == 2));

    let own = reflect(&store, reflect_query(true, 3)).await.unwrap();
    assert_eq!(own.active_count, 3);
}

#[tokio::test]
async fn host_lessons_are_the_shared_active_lessons_of_the_machine_best_first() {
    let store = MemoryStore::new();
    let host_case = |name: &str, machine: &str| {
        case_json(
            &format!("{name} problem"),
            &[name],
            &format!("{name} fix."),
            json!({"machine": machine}),
        )
    };
    let plain = note(
        &store,
        "project_a",
        START_MS,
        host_case("plain", "Dori:ln009"),
        None,
    )
    .await;
    let helped = note(
        &store,
        "project_b",
        START_MS + 100,
        host_case("helped", "dori"),
        Some("EXP-7"),
    )
    .await;
    outcome(&store, "project_b", &helped.problem_id, "helped").await;
    outcome(&store, "project_b", &helped.problem_id, "helped").await;
    let failed = note(
        &store,
        "project_a",
        START_MS + 200,
        host_case("failed", "dori"),
        None,
    )
    .await;
    outcome(&store, "project_a", &failed.problem_id, "helped").await;
    outcome(&store, "project_a", &failed.problem_id, "failed").await;
    let shown = note(
        &store,
        "project_a",
        START_MS + 300,
        host_case("shown", "dori"),
        None,
    )
    .await;
    let retired = note(
        &store,
        "project_a",
        START_MS + 400,
        host_case("retired", "dori"),
        None,
    )
    .await;
    retire_case(
        &store,
        context("project_a", START_MS),
        &retired.problem_id,
        "obsolete".to_string(),
        None,
    )
    .await
    .unwrap();
    note(
        &store,
        "project_a",
        START_MS + 500,
        host_case("elsewhere", "nelli-gpu"),
        None,
    )
    .await;
    let mut private = host_case("private", "dori");
    private["visibility"] = json!("project");
    note(&store, "project_a", START_MS + 600, private, None).await;

    let found = recent_host_lessons(
        &store,
        &tenant(),
        "dori",
        std::slice::from_ref(&shown.problem_id),
        10,
    )
    .await
    .unwrap();
    let ids = found
        .iter()
        .map(|lesson| lesson.problem_id.clone())
        .collect::<Vec<_>>();
    // helped: 2 net. failed: 1 - 2 is 0, not below. plain: 0. The newer of
    // the two with 0 comes first.
    assert_eq!(
        ids,
        [
            helped.problem_id.clone(),
            failed.problem_id.clone(),
            plain.problem_id.clone()
        ]
    );
    assert_eq!(found[0].shared_id.as_deref(), Some("EXP-7"));
    assert_eq!(found[0].outcomes.helped, 2);

    // The node name of the cluster matches too; another machine does not.
    let on_node = recent_host_lessons(&store, &tenant(), "LN009", &[], 10)
        .await
        .unwrap();
    assert_eq!(on_node.len(), 1);
    assert_eq!(on_node[0].problem_id, plain.problem_id);
    let limited = recent_host_lessons(&store, &tenant(), "dori", &[], 1)
        .await
        .unwrap();
    assert_eq!(limited.len(), 1);
    assert_eq!(limited[0].problem_id, helped.problem_id);

    // Wall-clock freshness: a 100-day-old host lesson leaves startup Host Gotchas,
    // and a 65-day-old lesson loses its helped boost against a fresh lesson.
    let now = found[0].created_at_ms + 100 * 86_400_000;
    let expired = recent_host_lessons_at(&store, &tenant(), "dori", &[], 10, Some(now))
        .await
        .unwrap();
    assert!(
        expired.is_empty(),
        "host lessons older than 90d should expire from startup digest"
    );
}

#[tokio::test]
async fn reflect_excludes_cases_with_conflicted_lesson_heads() {
    let store = MemoryStore::new();
    let stored = quota_case(&store, "project_a", START_MS, json!({})).await;
    // Record a second current lesson that explicitly conflicts with the first,
    // matching the explicit-conflict state where recall abstains.
    let mut conflicting = memd::experience::ConditionalLesson {
        problem_id: stored.problem_id.clone(),
        supporting_check_id: stored.check_id.clone(),
        guidance: "Use the contradictory guidance.".to_string(),
        symptom_terms: vec!["sbatch".to_string(), "quota".to_string()],
        applicability: memd::experience::LessonApplicability::default(),
        visibility: memd::experience::LessonVisibility::Shared,
        evidence: memd::experience::LessonEvidence::Observed,
        context: Default::default(),
        links: Vec::new(),
        conflicts_with: vec![stored.lesson_id.clone()],
    };
    conflicting.applicability.tool = Some("sbatch".to_string());
    memd::experience::record(
        &store,
        context("project_a", START_MS + 500),
        memd::experience::RecordEvent::Lesson(conflicting),
    )
    .await
    .unwrap();
    for _ in 0..5 {
        outcome(&store, "project_a", &stored.problem_id, "helped").await;
    }

    let reflection = reflect(
        &store,
        ReflectQuery {
            tenant_id: tenant(),
            project_id: ProjectId::from("project_a"),
            project_only: false,
            min_helped: 1,
            limit: 10,
        },
    )
    .await
    .unwrap();
    assert_eq!(reflection.active_count, 0);
    assert!(reflection.promote_candidates.is_empty());
}
