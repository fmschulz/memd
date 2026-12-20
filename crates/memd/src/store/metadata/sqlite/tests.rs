use super::schema::{detect_chunks_unique_shape, ChunksUniqueShape};
use super::*;
use crate::task_memory::{ArtifactKind, DatasetRef, TaskArtifact, TaskSearchFilters};
use crate::types::ProjectId;
use rusqlite::Connection;
use tempfile::tempdir;

fn current_timestamp_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
}

fn create_test_metadata(tenant: &str, chunk_id: &ChunkId) -> ChunkMetadata {
    ChunkMetadata {
        chunk_id: chunk_id.clone(),
        tenant_id: TenantId::new(tenant).unwrap(),
        project_id: None,
        segment_id: 1,
        ordinal: 0,
        chunk_type: ChunkType::Doc,
        status: ChunkStatus::Final,
        timestamp_created: 1234567890,
        hash: "abc123".to_string(),
        source_uri: None,
        lifecycle: LifecycleMetadata::default(),
        canonical_text: None,
        ingestion_mode: crate::types::IngestionMode::Document,
    }
}

fn seed_chunk(store: &SqliteMetadataStore, tenant: &str) -> ChunkMetadata {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT_SEGMENT: AtomicU64 = AtomicU64::new(1_000);
    let segment_id = NEXT_SEGMENT.fetch_add(1, Ordering::SeqCst);

    let chunk_id = ChunkId::new();
    let mut meta = create_test_metadata(tenant, &chunk_id);
    meta.segment_id = segment_id;
    meta.ordinal = 0;
    store.insert(&meta).unwrap();
    meta
}

fn seed_scoped_chunk(
    store: &SqliteMetadataStore,
    tenant: &str,
    project_id: Option<&str>,
    status: ChunkStatus,
) -> ChunkMetadata {
    let mut metadata = seed_chunk(store, tenant);
    let conn = store.pool.get();
    conn.execute(
        "UPDATE chunks SET project_id = ?1, status = ?2 WHERE chunk_id = ?3",
        rusqlite::params![
            project_id,
            status.to_string(),
            metadata.chunk_id.to_string()
        ],
    )
    .unwrap();
    metadata.project_id = project_id.map(str::to_string);
    metadata.status = status;
    metadata
}

fn consolidation_plan(
    tenant_id: &TenantId,
    project_id: Option<&str>,
    input_hash: &str,
    source_id: &ChunkId,
    candidate_id: &ChunkId,
) -> (
    ConsolidationRun,
    Vec<ConsolidationEntryRecord>,
    Vec<MemoryLineage>,
) {
    let run_id = ConsolidationRunId::new();
    let run = ConsolidationRun {
        run_id: run_id.clone(),
        tenant_id: tenant_id.clone(),
        project_id: project_id.map(str::to_string),
        input_hash: input_hash.to_string(),
        state: ConsolidationState::Planned,
        consolidator: "test".to_string(),
        consolidator_command: Some("internal-test".to_string()),
        consolidator_model: None,
        consolidator_version: Some(env!("CARGO_PKG_VERSION").to_string()),
        prompt_hash: Some("prompt".to_string()),
        response_hash: Some("response".to_string()),
        audit_artifact_path: None,
        validation_result: None,
        error: None,
        sparse_cleanup_done: false,
        promotion_requested: true,
        created_at_ms: 100,
        updated_at_ms: 100,
    };
    let entries = vec![ConsolidationEntryRecord {
        run_id: run_id.clone(),
        entry_index: 0,
        candidate_chunk_id: Some(candidate_id.clone()),
        source_set_hash: format!("source-{source_id}"),
        state: ConsolidationState::Planned,
        validation_error: None,
        created_at_ms: 100,
        updated_at_ms: 100,
    }];
    let lineage = vec![MemoryLineage {
        run_id,
        tenant_id: tenant_id.clone(),
        project_id: project_id.map(str::to_string),
        source_chunk_id: source_id.clone(),
        result_chunk_id: candidate_id.clone(),
        relation: if project_id.is_some() {
            LineageRelation::Supersedes
        } else {
            LineageRelation::DerivesFrom
        },
        created_at_ms: 100,
    }];
    (run, entries, lineage)
}

fn validate_planned_run(store: &SqliteMetadataStore, run_id: &ConsolidationRunId) {
    assert!(store
        .transition_consolidation_run(
            run_id,
            ConsolidationState::Planned,
            ConsolidationState::CandidateWritten,
            200,
            None,
            None,
        )
        .unwrap());
    assert!(store
        .transition_consolidation_run(
            run_id,
            ConsolidationState::CandidateWritten,
            ConsolidationState::Validated,
            300,
            Some("accepted"),
            None,
        )
        .unwrap());
}

fn make_episode_and_outcome(
    store: &SqliteMetadataStore,
    tenant: &TenantId,
    chunk: &ChunkId,
    query: &str,
    created_at_ms: i64,
    expires_at_ms: i64,
    outcome_ts: i64,
) {
    let episode = RetrievalEpisode {
        episode_id: RetrievalEpisodeId::new(),
        tenant_id: tenant.clone(),
        project_id: None,
        query_hash: crate::store::stable_query_hash(query),
        query_mode: "generic".to_string(),
        requested_k: 1,
        fetched_k: 1,
        rendered_k: 1,
        policy_version: "outcome-v1".to_string(),
        policy_mode: RankingPolicyMode::Shadow,
        task_id: None,
        thread_id: None,
        created_at_ms,
        expires_at_ms,
    };
    let item = RetrievalEpisodeItem {
        episode_id: episode.episode_id.clone(),
        chunk_id: chunk.clone(),
        origin_tenant_id: tenant.clone(),
        origin_project_id: None,
        original_rank: 0,
        original_score: 0.5,
        lane_scores_json: "{}".to_string(),
        outcome_adjustment: 0.0,
        served_rank: Some(0),
        shadow_rank: Some(0),
        rendered: true,
        source_dedup_group: None,
    };
    store.insert_retrieval_episode(&episode, &[item]).unwrap();
    let outcome = OutcomeEvent::new(
        episode.episode_id,
        OutcomeKind::Passed,
        OutcomeVerifier::AutomatedTest,
        vec![chunk.clone()],
        vec![],
        Some("artifact:test".to_string()),
        outcome_ts,
    );
    store.insert_outcome_event(tenant, &outcome).unwrap();
}

#[test]
fn crud_insert_many_tenant_isolation_pagination_soft_delete_and_wal() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("test.db");
    let store = SqliteMetadataStore::open(&db_path).unwrap();

    let tenant_a = TenantId::new("tenant_a").unwrap();
    let tenant_b = TenantId::new("tenant_b").unwrap();

    // Empty insert_many is a noop.
    store.insert_many(&[]).unwrap();
    assert!(store.list(&tenant_a, 10, 0).unwrap().is_empty());

    // Single insert, get, WAL journal mode, and tenant isolation.
    let single_id = ChunkId::new();
    let single = create_test_metadata("tenant_a", &single_id);
    store.insert(&single).unwrap();
    let retrieved = store.get(&tenant_a, &single_id).unwrap().unwrap();
    assert_eq!(retrieved.chunk_id, single_id);
    assert_eq!(retrieved.tenant_id, tenant_a);
    assert_eq!(retrieved.hash, "abc123");
    assert!(store.get(&tenant_b, &single_id).unwrap().is_none());
    assert!(db_path.exists());
    let journal_mode: String = store
        .pool
        .get()
        .pragma_query_value(None, "journal_mode", |row| row.get(0))
        .unwrap();
    assert_eq!(journal_mode.to_lowercase(), "wal");

    // Soft delete hides chunk and is idempotent.
    assert!(store.mark_deleted(&tenant_a, &single_id).unwrap());
    assert!(store.get(&tenant_a, &single_id).unwrap().is_none());
    assert!(!store.mark_deleted(&tenant_a, &single_id).unwrap());

    // Batch insert_many, DESC pagination, and count_by_status.
    let tenant_p = TenantId::new("tenant_page").unwrap();
    let mut rows = Vec::new();
    let mut ids = Vec::new();
    for i in 0..10u32 {
        let id = ChunkId::new();
        ids.push(id.clone());
        let mut row = create_test_metadata("tenant_page", &id);
        row.segment_id = 100 + i as u64;
        row.ordinal = i;
        row.timestamp_created = 1000 + i as i64;
        rows.push(row);
    }
    store.insert_many(&rows).unwrap();
    let p1 = store.list(&tenant_p, 5, 0).unwrap();
    let p2 = store.list(&tenant_p, 5, 5).unwrap();
    assert_eq!((p1.len(), p2.len()), (5, 5));
    assert!(p1[0].timestamp_created > p1[4].timestamp_created);
    assert!(p2[0].timestamp_created < p1[4].timestamp_created);

    assert_eq!(store.count_by_status(&tenant_p).unwrap(), (10, 0, 0));
    store.mark_deleted(&tenant_p, &ids[0]).unwrap();
    store.mark_deleted(&tenant_p, &ids[1]).unwrap();
    assert_eq!(store.count_by_status(&tenant_p).unwrap(), (8, 2, 0));
}

#[test]
fn regression_store_soft_delete_starts_purge_grace_at_deletion() {
    let store = SqliteMetadataStore::open_in_memory().unwrap();
    let chunk_id = ChunkId::new();
    let tenant = TenantId::new("delete_grace").unwrap();
    let mut row = create_test_metadata(tenant.as_str(), &chunk_id);
    row.lifecycle.tier = MemoryTier::History;
    row.lifecycle.expires_at_ms = Some(1);
    store.insert(&row).unwrap();
    let before_delete = current_timestamp_ms();
    assert!(store.mark_deleted(&tenant, &chunk_id).unwrap());
    assert!(store
        .list_hard_purge_candidates(&tenant, None, before_delete - 1, 10)
        .unwrap()
        .is_empty());
    let rows = store
        .list_hard_purge_candidates(&tenant, None, i64::MAX, 10)
        .unwrap();
    assert_eq!(rows.len(), 1);
    assert!(rows[0].lifecycle.lifecycle_updated_at_ms >= before_delete);
    let deletion_time = rows[0].lifecycle.lifecycle_updated_at_ms;
    assert!(!store.mark_deleted(&tenant, &chunk_id).unwrap());
    assert_eq!(
        store
            .list_hard_purge_candidates(&tenant, None, i64::MAX, 10)
            .unwrap()[0]
            .lifecycle
            .lifecycle_updated_at_ms,
        deletion_time
    );
}

#[test]
fn regression_store_unknown_legacy_deletion_time_gets_full_grace_once() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("legacy_delete.db");
    let tenant = TenantId::new("legacy_delete_grace").unwrap();
    let chunk_id = ChunkId::new();
    {
        let store = SqliteMetadataStore::open(&path).unwrap();
        let mut row = create_test_metadata(tenant.as_str(), &chunk_id);
        row.status = ChunkStatus::Deleted;
        row.lifecycle.lifecycle_updated_at_ms = 42;
        store.insert(&row).unwrap();
    }
    let first_open = current_timestamp_ms();
    let first_stamp = {
        let store = SqliteMetadataStore::open(&path).unwrap();
        assert!(store
            .list_hard_purge_candidates(&tenant, None, first_open - 1, 10)
            .unwrap()
            .is_empty());
        store
            .list_hard_purge_candidates(&tenant, None, i64::MAX, 10)
            .unwrap()[0]
            .lifecycle
            .lifecycle_updated_at_ms
    };
    assert!(first_stamp >= first_open);
    let store = SqliteMetadataStore::open(&path).unwrap();
    assert_eq!(
        store
            .list_hard_purge_candidates(&tenant, None, i64::MAX, 10)
            .unwrap()[0]
            .lifecycle
            .lifecycle_updated_at_ms,
        first_stamp
    );
}

#[test]
fn resolve_artifacts_for_chunks_only_returns_requested_tenant_projections() {
    let store = SqliteMetadataStore::open_in_memory().unwrap();
    let tenant = TenantId::new("tenant_a").unwrap();
    let other = TenantId::new("tenant_b").unwrap();
    let artifact = TaskArtifact::new_digest(tenant.clone(), "task", "key", "project_brief");
    let foreign =
        TaskArtifact::new_digest(other.clone(), "other_task", "other_key", "project_brief");
    let (first, second, part) = (ChunkId::new(), ChunkId::new(), ChunkId::new());
    store
        .insert_task_artifact_bundle(
            &artifact,
            &[first.to_string(), second.to_string()],
            &[],
            &[part.to_string()],
        )
        .unwrap();
    store
        .insert_task_artifact_bundle(&foreign, &[first.to_string()], &[], &[])
        .unwrap();

    assert!(store
        .resolve_artifacts_for_chunks(&tenant, &[])
        .unwrap()
        .is_empty());
    let ids = [
        second.clone(),
        first.clone(),
        part,
        ChunkId::new(),
        first.clone(),
    ];
    assert_eq!(
        store.resolve_artifacts_for_chunks(&tenant, &ids).unwrap(),
        HashMap::from([
            (first.to_string(), artifact.clone()),
            (second.to_string(), artifact)
        ])
    );
    assert_eq!(
        store.resolve_artifacts_for_chunks(&other, &ids).unwrap(),
        HashMap::from([(first.to_string(), foreign)])
    );
}

#[test]
fn resolve_artifacts_for_chunks_last_link_wins_for_shared_chunk() {
    let store = SqliteMetadataStore::open_in_memory().unwrap();
    let tenant = TenantId::new("tenant_a").unwrap();
    let chunk = ChunkId::new();
    let first = TaskArtifact::new_digest(tenant.clone(), "first", "key1", "project_brief");
    let last = TaskArtifact::new_digest(tenant.clone(), "last", "key2", "project_brief");
    store
        .pool
        .get()
        .pragma_update(None, "reverse_unordered_selects", true)
        .unwrap();
    for artifact in [&first, &last, &first] {
        store
            .insert_task_artifact_bundle(artifact, &[chunk.to_string()], &[], &[])
            .unwrap();
        let resolved = store
            .resolve_artifacts_for_chunks(&tenant, std::slice::from_ref(&chunk))
            .unwrap();
        assert_eq!(
            resolved[&chunk.to_string()].artifact_id,
            artifact.artifact_id
        );
    }
}

#[test]
fn resolve_artifacts_for_chunks_exceeds_sqlite_parameter_limit() {
    let store = SqliteMetadataStore::open_in_memory().unwrap();
    let tenant = TenantId::new("tenant_a").unwrap();
    let artifact = TaskArtifact::new_digest(tenant.clone(), "task", "key", "project_brief");
    let ids: Vec<_> = (0..32_767).map(|_| ChunkId::new()).collect();
    let hit = ids.last().unwrap().to_string();
    store
        .insert_task_artifact_bundle(&artifact, std::slice::from_ref(&hit), &[], &[])
        .unwrap();
    assert_eq!(
        store.resolve_artifacts_for_chunks(&tenant, &ids).unwrap(),
        HashMap::from([(hit, artifact)])
    );
}

#[test]
fn resolve_artifacts_for_chunks_looks_up_links_before_artifacts() {
    let store = SqliteMetadataStore::open_in_memory().unwrap();
    let conn = store.pool.get();
    let sql = format!("EXPLAIN QUERY PLAN {}", super::tasks::ARTIFACT_LOOKUP_SQL);
    let mut statement = conn.prepare(&sql).unwrap();
    let plan = statement
        .query_map(["tenant_a", "[]"], |row| row.get::<_, String>(3))
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    assert!(
        !plan.iter().any(|line| line.contains("TEMP B-TREE")),
        "{plan:?}"
    );
    let mut searches = plan.iter().filter(|line| line.starts_with("SEARCH "));
    assert!(
        searches
            .next()
            .is_some_and(|line| line.contains("idx_artifact_links_chunk")),
        "{plan:?}"
    );
    assert!(
        searches
            .next()
            .is_some_and(|line| line.contains("artifact_id=")),
        "{plan:?}"
    );
}

#[test]
fn digest_replacement_retires_part_links_and_rows() {
    let store = SqliteMetadataStore::open_in_memory().unwrap();
    let tenant = TenantId::new("digest_parts").unwrap();
    let (primary, part, replacement) = (ChunkId::new(), ChunkId::new(), ChunkId::new());
    for (ordinal, chunk) in [&primary, &part, &replacement].into_iter().enumerate() {
        let mut row = create_test_metadata(tenant.as_str(), chunk);
        row.ordinal = ordinal as u32;
        store.insert(&row).unwrap();
    }
    let artifact =
        TaskArtifact::new_digest(tenant.clone(), "digest_task", "digest_key", "project_brief");
    store
        .insert_task_artifact_bundle(
            &artifact,
            &[primary.to_string()],
            &["digest".to_string()],
            &[part.to_string()],
        )
        .unwrap();
    let link_kinds = |chunk: &ChunkId| -> Vec<String> {
        let conn = store.pool.get();
        let mut statement = conn
            .prepare("SELECT link_kind FROM artifact_links WHERE chunk_id = ?1")
            .unwrap();
        statement
            .query_map([chunk.to_string()], |row| row.get::<_, String>(0))
            .unwrap()
            .map(|row| row.unwrap())
            .collect()
    };
    assert_eq!(link_kinds(&primary), vec!["retrieval_projection"]);
    assert_eq!(link_kinds(&part), vec!["retrieval_projection_part"]);

    let mut newer = artifact.clone();
    newer.timestamp_created += 10;
    store
        .insert_task_artifact_bundle(
            &newer,
            &[replacement.to_string()],
            &["digest".to_string()],
            &[],
        )
        .unwrap();

    assert!(link_kinds(&part).is_empty());
    assert!(link_kinds(&primary).is_empty());
    assert_eq!(link_kinds(&replacement), vec!["retrieval_projection"]);
    for old in [&primary, &part] {
        assert_eq!(
            store.get(&tenant, old).unwrap().unwrap().status,
            ChunkStatus::Superseded
        );
    }
    assert_eq!(
        store.get(&tenant, &replacement).unwrap().unwrap().status,
        ChunkStatus::Final
    );
}

#[test]
fn regression_store_digest_collision_cannot_replace_another_tenant() {
    let store = SqliteMetadataStore::open_in_memory().unwrap();
    let tenant_a = TenantId::new("digest_a").unwrap();
    let tenant_b = TenantId::new("digest_b").unwrap();
    let chunk_a = ChunkId::new();
    let chunk_b = ChunkId::new();
    store
        .insert(&create_test_metadata(tenant_a.as_str(), &chunk_a))
        .unwrap();
    store
        .insert(&create_test_metadata(tenant_b.as_str(), &chunk_b))
        .unwrap();
    let mut first = TaskArtifact::new_digest(
        tenant_a.clone(),
        "digest_task",
        "digest_key",
        "project_brief",
    );
    first.artifact_id = "shared_legacy_digest_id".to_string();
    store
        .insert_task_artifact_bundle(&first, &[chunk_a.to_string()], &["digest".to_string()], &[])
        .unwrap();
    let mut incoming = first.clone();
    incoming.tenant_id = tenant_b;
    assert!(store.ensure_task_artifact_write_safe(&incoming).is_err());
    assert!(store
        .insert_task_artifact_bundle(
            &incoming,
            &[chunk_b.to_string()],
            &["digest".to_string()],
            &[]
        )
        .is_err());
    assert_eq!(
        store
            .get_task_artifact(&tenant_a, &first.artifact_id)
            .unwrap(),
        Some(first)
    );
    let conn = store.pool.get();
    let linked: String = conn
        .query_row(
            "SELECT chunk_id FROM artifact_links WHERE artifact_id = 'shared_legacy_digest_id'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(linked, chunk_a.to_string());
}

#[test]
fn regression_store_outcome_priors_exclude_expired_episodes_and_old_history() {
    let store = SqliteMetadataStore::open_in_memory().unwrap();
    let tenant = TenantId::new("prior_retention").unwrap();
    let chunk = ChunkId::new();
    store
        .insert(&create_test_metadata(tenant.as_str(), &chunk))
        .unwrap();
    let now = 20_000_000_000;
    let ttl = 90 * 24 * 60 * 60 * 1_000;
    for (created, expires, timestamp) in [
        (now - 10, now, now - 1),
        (now - ttl - 1, now + 10, now - 1),
        (now - 10, now + 10, now - 1),
    ] {
        make_episode_and_outcome(
            &store,
            &tenant,
            &chunk,
            "retention",
            created,
            expires,
            timestamp,
        );
    }
    let priors = store.outcome_priors(&tenant, None, &[chunk], now).unwrap();
    assert_eq!(priors.len(), 1);
    assert_eq!(priors[0].eligible_episode_count, 1);
    assert_eq!(
        store
            .prune_expired_retrieval_episodes(&tenant, None, now)
            .unwrap(),
        1
    );
    for table in [
        "retrieval_episodes",
        "retrieval_episode_items",
        "outcome_events",
    ] {
        let count: i64 = store
            .pool
            .get()
            .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(count, 2, "expired dependent rows remained in {table}");
    }
}

#[test]
fn outcome_priors_accept_more_chunk_ids_than_the_bind_limit() {
    let store = SqliteMetadataStore::open_in_memory().unwrap();
    let tenant = TenantId::new("prior_many").unwrap();
    let chunk = ChunkId::new();
    store
        .insert(&create_test_metadata(tenant.as_str(), &chunk))
        .unwrap();
    let mut requested = (0..40_000).map(|_| ChunkId::new()).collect::<Vec<_>>();
    let now = 20_000_000_000;
    assert!(store
        .outcome_priors(&tenant, None, &requested, now)
        .unwrap()
        .is_empty());

    make_episode_and_outcome(&store, &tenant, &chunk, "many", now - 10, now + 10, now - 1);
    requested.insert(35_000, chunk.clone());

    let priors = store
        .outcome_priors(&tenant, None, &requested, now)
        .unwrap();
    assert_eq!(priors.len(), 1);
    assert_eq!(priors[0].chunk_id, chunk);
    assert_eq!(priors[0].eligible_episode_count, 1);
}

#[test]
fn regression_store_outcome_priors_time_window_uses_scope_index() {
    let store = SqliteMetadataStore::open_in_memory().unwrap();
    let conn = store.pool.get();
    let sql = format!(
        "EXPLAIN QUERY PLAN {}",
        super::episodes::outcome_priors_query(1)
    );
    let mut statement = conn.prepare(&sql).unwrap();
    let plan = statement
        .query_map(
            rusqlite::params![
                "plan_tenant",
                "project",
                20_000_000_000_i64,
                12_224_000_000_i64,
                ChunkId::new().to_string()
            ],
            |row| row.get::<_, String>(3),
        )
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    assert!(
        plan.iter().any(|line| {
            line.contains("idx_retrieval_episodes_scope_created")
                && line.contains("created_at_ms>?")
                && line.contains("created_at_ms<?")
        }),
        "{plan:?}"
    );
    assert!(
        plan.first()
            .is_some_and(|line| line
                .starts_with("SEARCH e USING INDEX idx_retrieval_episodes_scope_created")),
        "{plan:?}"
    );
}

#[test]
fn regression_store_checkpoint_reports_busy_reader() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("checkpoint.db");
    let store = SqliteMetadataStore::open(&path).unwrap();
    store
        .insert(&create_test_metadata("checkpoint", &ChunkId::new()))
        .unwrap();
    let reader = Connection::open(&path).unwrap();
    reader.execute_batch("BEGIN").unwrap();
    reader
        .query_row("SELECT COUNT(*) FROM chunks", [], |row| {
            row.get::<_, i64>(0)
        })
        .unwrap();
    let mut second = create_test_metadata("checkpoint", &ChunkId::new());
    second.segment_id = 2;
    store.insert(&second).unwrap();
    store
        .pool
        .get()
        .busy_timeout(std::time::Duration::ZERO)
        .unwrap();
    assert!(store.checkpoint_wal().is_err());
    reader.execute_batch("COMMIT").unwrap();
    store.checkpoint_wal().unwrap();
}

#[test]
fn health_duplicate_limit_only_limits_examples() {
    let store = SqliteMetadataStore::open_in_memory().unwrap();
    let tenant_id = TenantId::new("tenant_health").unwrap();
    let texts = [
        "alpha duplicate",
        "alpha duplicate",
        "beta duplicate",
        "beta duplicate",
        "gamma duplicate",
        "gamma duplicate",
        "delta duplicate",
        "delta duplicate",
        "unique text",
    ];
    let rows: Vec<_> = texts
        .iter()
        .enumerate()
        .map(|(idx, text)| {
            let mut m = create_test_metadata("tenant_health", &ChunkId::new());
            m.segment_id = idx as u64 + 1;
            m.timestamp_created = 1000 + idx as i64;
            m.hash = format!("hash-{idx}");
            m.canonical_text = Some((*text).to_string());
            m
        })
        .collect();
    store.insert_many(&rows).unwrap();

    let snapshot = store.health_snapshot(&tenant_id, None, 2).unwrap();
    assert_eq!(snapshot.duplicates.unique_text_count, 5);
    assert_eq!(snapshot.duplicates.exact_duplicate_group_count, 4);
    assert_eq!(snapshot.duplicates.duplicate_row_count, 4);
    assert_eq!(snapshot.duplicates.examples.len(), 2);
    assert!((snapshot.duplicates.duplicate_row_ratio - (4.0 / 9.0)).abs() < f64::EPSILON);
    assert!(snapshot.duplicates.duplicate_byte_ratio > 0.0);
}

#[test]
fn get_by_segment_ordering_and_cross_tenant_coexistence() {
    let store = SqliteMetadataStore::open_in_memory().unwrap();
    let t_a = TenantId::new("tenant_a").unwrap();
    let t_b = TenantId::new("tenant_b").unwrap();

    // Insert identical (segment_id, ordinal) pairs for two tenants across 3 segments.
    let mut a_seg1_ord0 = None;
    let mut b_seg1_ord0 = None;
    for seg in 0..3u64 {
        for ord in 0..3u32 {
            for (t, slot) in [
                ("tenant_a", &mut a_seg1_ord0),
                ("tenant_b", &mut b_seg1_ord0),
            ] {
                let id = ChunkId::new();
                let mut m = create_test_metadata(t, &id);
                m.segment_id = seg;
                m.ordinal = ord;
                store.insert(&m).unwrap();
                if seg == 1 && ord == 0 {
                    *slot = Some(id);
                }
            }
        }
    }

    // Both cross-tenant rows at (seg=1, ord=0) coexist without overwriting.
    let a0 = store
        .get(&t_a, a_seg1_ord0.as_ref().unwrap())
        .unwrap()
        .unwrap();
    let b0 = store
        .get(&t_b, b_seg1_ord0.as_ref().unwrap())
        .unwrap()
        .unwrap();
    assert_eq!((a0.segment_id, a0.ordinal), (b0.segment_id, b0.ordinal));
    assert_ne!(a0.chunk_id, b0.chunk_id);

    // get_by_segment returns ordered rows strictly scoped to the requested tenant.
    for tenant in [&t_a, &t_b] {
        let seg1 = store.get_by_segment(tenant, 1).unwrap();
        assert_eq!(seg1.len(), 3);
        for (i, chunk) in seg1.iter().enumerate() {
            assert_eq!(chunk.tenant_id, *tenant);
            assert_eq!(chunk.segment_id, 1);
            assert_eq!(chunk.ordinal, i as u32);
        }
    }
}

#[test]
fn feedback_and_index_state_roundtrips() {
    let store = SqliteMetadataStore::open_in_memory().unwrap();
    let tenant = TenantId::new("tenant_ops").unwrap();
    let chunk_id = ChunkId::new();
    store
        .insert(&create_test_metadata("tenant_ops", &chunk_id))
        .unwrap();

    // Feedback query normalization roundtrip.
    store
        .insert_feedback(&FeedbackEntry::new(
            tenant.clone(),
            "Find parse config",
            chunk_id.clone(),
            RelevanceLabel::Relevant,
            123456789,
        ))
        .unwrap();
    let loaded = store
        .list_feedback_for_query(&tenant, " find   parse  config ", 10)
        .unwrap();
    assert_eq!(loaded.len(), 1);
    assert_eq!(loaded[0].chunk_id, chunk_id);
    assert_eq!(loaded[0].relevance, RelevanceLabel::Relevant);

    // index_state transitions and counts.
    assert_eq!(store.count_by_index_state(&tenant).unwrap(), (0, 1, 0));
    store
        .mark_index_pending(&tenant, std::slice::from_ref(&chunk_id), 101)
        .unwrap();
    assert_eq!(
        store.list_pending_index_chunk_ids(&tenant, 10).unwrap(),
        vec![chunk_id.clone()]
    );
    assert_eq!(store.count_by_index_state(&tenant).unwrap(), (1, 0, 0));
    store
        .mark_index_failed(&tenant, &chunk_id, "boom", 102)
        .unwrap();
    assert_eq!(store.count_by_index_state(&tenant).unwrap(), (0, 0, 1));
    store
        .mark_indexed(&tenant, std::slice::from_ref(&chunk_id), 103)
        .unwrap();
    assert_eq!(store.count_by_index_state(&tenant).unwrap(), (0, 1, 0));
}

#[test]
fn task_artifact_bundle_and_projection_dimension_filters() {
    let store = SqliteMetadataStore::open_in_memory().unwrap();
    let tenant_id = TenantId::new("tenant_task").unwrap();

    // 1. TaskStart artifact bundle roundtrip + link count.
    let mut start_art = TaskArtifact::new_task_start(tenant_id.clone());
    start_art.project_id = ProjectId::new(Some("project_alpha".to_string()));
    start_art.goal = Some("Profile the perturbation response".to_string());
    start_art.motivation = Some("The regulator remains unresolved".to_string());
    start_art.hypothesis = Some("RpoS drives the induced genes".to_string());
    start_art.scientific_question =
        Some("Which genes increase after the perturbation?".to_string());
    start_art.dataset_refs = vec![DatasetRef {
        name: "rna_seq".to_string(),
        version: Some("v1".to_string()),
        description: Some("Count matrix".to_string()),
    }];
    store
        .insert_task_artifact_bundle(
            &start_art,
            &["chunk-1".to_string(), "chunk-2".to_string()],
            &["task_goal".to_string(), "task_summary".to_string()],
            &[],
        )
        .unwrap();
    let loaded = store
        .get_task_artifact(&tenant_id, &start_art.artifact_id)
        .unwrap()
        .unwrap();
    assert_eq!(loaded.task_id, start_art.task_id);
    assert_eq!(loaded.goal, start_art.goal);
    assert_eq!(loaded.dataset_refs, start_art.dataset_refs);
    let link_count: i64 = store
        .pool
        .get()
        .query_row(
            "SELECT COUNT(*) FROM artifact_links WHERE artifact_id = ?1",
            rusqlite::params![start_art.artifact_id.as_str()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(link_count, 2);

    // 2. Multi-dimension projection search filters precisely.
    let chunk_a = ChunkId::new().to_string();
    let chunk_b = ChunkId::new().to_string();
    let mut run_a = TaskArtifact::new_run_start(tenant_id.clone(), "task-a");
    run_a.project_id = ProjectId::new(Some("project_alpha".to_string()));
    run_a.status = Some("started".to_string());
    run_a.tool_name = Some("mmseqs".to_string());
    run_a.dataset_refs = vec![DatasetRef {
        name: "rna_seq".to_string(),
        version: Some("v1".to_string()),
        description: None,
    }];
    store
        .insert_task_artifact_bundle(&run_a, std::slice::from_ref(&chunk_a), &["run".into()], &[])
        .unwrap();
    let mut run_b = TaskArtifact::new_run_start(tenant_id.clone(), "task-b");
    run_b.project_id = ProjectId::new(Some("project_beta".to_string()));
    run_b.status = Some("started".to_string());
    run_b.tool_name = Some("blast".to_string());
    run_b.dataset_refs = vec![DatasetRef {
        name: "proteomics".to_string(),
        version: Some("v2".to_string()),
        description: None,
    }];
    store
        .insert_task_artifact_bundle(&run_b, &[chunk_b], &["run".into()], &[])
        .unwrap();

    let found = store
        .search_task_projection_chunk_ids(
            &tenant_id,
            &TaskSearchFilters {
                task_id: Some("task-a".to_string()),
                artifact_kind: Some(ArtifactKind::RunStart),
                status: Some("started".to_string()),
                dataset_name: Some("rna_seq".to_string()),
                dataset_version: Some("v1".to_string()),
                tool_name: Some("mmseqs".to_string()),
                project_id: Some("project_alpha".to_string()),
                ..Default::default()
            },
            20,
        )
        .unwrap();
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].to_string(), chunk_a);
}

#[test]
fn fresh_schema_columns_unique_constraint_and_unknown_status_guard() {
    let store = SqliteMetadataStore::open_in_memory().unwrap();
    let conn = store.pool.get();

    // 1. Fresh DB has all lifecycle columns and tenant-scoped UNIQUE.
    let cols: Vec<String> = {
        let mut stmt = conn.prepare("PRAGMA table_info(chunks)").unwrap();
        let rows = stmt.query_map([], |r| r.get::<usize, String>(1)).unwrap();
        let mut names = Vec::new();
        for row in rows {
            names.push(row.unwrap());
        }
        names
    };
    for c in [
        "tier",
        "supersedes",
        "superseded_by",
        "expires_at_ms",
        "review_after_ms",
        "lifecycle_updated_at_ms",
        "canonical_text",
    ] {
        assert!(cols.iter().any(|x| x == c), "missing column: {c}");
    }
    let sql: String = conn
        .query_row(
            "SELECT sql FROM sqlite_master WHERE type='table' AND name='chunks'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(
        sql.contains("UNIQUE(tenant_id, segment_id, ordinal)"),
        "{sql}"
    );

    // 2. Unknown status fails closed on read.
    conn.execute(
        "INSERT INTO chunks (chunk_id, tenant_id, segment_id, ordinal, chunk_type, status,
                             timestamp_created, hash, tier, lifecycle_updated_at_ms)
         VALUES (?,?,?,?,?,?,?,?,?,?)",
        rusqlite::params![
            "019d0000-0000-7000-8000-000000000001",
            "t",
            0_i64,
            0_i32,
            "doc",
            "bogus_status",
            1_i64,
            "h",
            "long_term",
            0_i64
        ],
    )
    .unwrap();
    drop(conn);
    assert!(store
        .get(
            &TenantId::new("t").unwrap(),
            &ChunkId::parse("019d0000-0000-7000-8000-000000000001").unwrap(),
        )
        .is_err());
}

#[test]
fn legacy_db_migrations_index_lifecycle_and_unique_constraint() {
    let cases = [
        (
            "legacy_compact_unique",
            "UNIQUE(segment_id, ordinal)",
            "019d0000-0000-7000-8000-0000000000aa",
            1_i64,
            0_i32,
        ),
        (
            "legacy_spaced_unique",
            "UNIQUE (segment_id, ordinal)",
            "019d0000-0000-7000-8000-000000000ac1",
            7_i64,
            3_i32,
        ),
        (
            "legacy_no_unique",
            "",
            "019d0000-0000-7000-8000-000000000010",
            0_i64,
            0_i32,
        ),
    ];

    for (label, unique_clause, uuid, seg, ord) in cases {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join(format!("{label}.db"));
        {
            let conn = Connection::open(&db_path).unwrap();
            let trailing = if unique_clause.is_empty() {
                String::new()
            } else {
                format!(", {unique_clause}")
            };
            conn.execute(
                &format!(
                    "CREATE TABLE chunks (
                        chunk_id TEXT PRIMARY KEY,
                        tenant_id TEXT NOT NULL,
                        project_id TEXT,
                        segment_id INTEGER NOT NULL,
                        ordinal INTEGER NOT NULL,
                        chunk_type TEXT NOT NULL,
                        status TEXT NOT NULL DEFAULT 'final',
                        timestamp_created INTEGER NOT NULL,
                        hash TEXT NOT NULL,
                        source_uri TEXT{trailing}
                    )"
                ),
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO chunks (chunk_id, tenant_id, segment_id, ordinal, chunk_type, status, timestamp_created, hash)
                 VALUES (?1, 'tenant_a', ?2, ?3, 'doc', 'final', 1, 'h')",
                rusqlite::params![uuid, seg, ord],
            )
            .unwrap();
        }

        let store = SqliteMetadataStore::open(&db_path).unwrap();
        let conn = store.pool.get();
        let cols: std::collections::HashSet<String> = {
            let mut stmt = conn.prepare("PRAGMA table_info(chunks)").unwrap();
            let rows = stmt.query_map([], |r| r.get::<usize, String>(1)).unwrap();
            let mut names = std::collections::HashSet::new();
            for row in rows {
                names.insert(row.unwrap());
            }
            names
        };
        for col in [
            "index_state",
            "index_attempts",
            "index_last_error",
            "indexed_at_ms",
            "index_updated_at_ms",
            "tier",
            "supersedes",
            "superseded_by",
            "expires_at_ms",
            "review_after_ms",
            "lifecycle_updated_at_ms",
            "canonical_text",
        ] {
            assert!(cols.contains(col), "{label}: missing column {col}");
        }
        if !unique_clause.is_empty() {
            assert_eq!(
                detect_chunks_unique_shape(&conn).unwrap(),
                ChunksUniqueShape::TenantScoped,
                "{label}: expected tenant-scoped UNIQUE after migration"
            );
        }
        drop(conn);

        let meta = store
            .get(
                &TenantId::new("tenant_a").unwrap(),
                &ChunkId::parse(uuid).unwrap(),
            )
            .unwrap()
            .expect("pre-migration row must survive");
        assert_eq!((meta.segment_id, meta.ordinal), (seg as u64, ord as u32));
        assert_eq!(meta.status, ChunkStatus::Final);
        assert_eq!(meta.lifecycle.tier, crate::types::MemoryTier::LongTerm);
        assert_eq!(meta.lifecycle.lifecycle_updated_at_ms, 0);
        assert!(meta.lifecycle.supersedes.is_none());
        assert!(meta.lifecycle.superseded_by.is_none());
        assert!(meta.lifecycle.expires_at_ms.is_none());
        assert!(meta.lifecycle.review_after_ms.is_none());
        assert!(meta.canonical_text.is_none());
    }
}

#[test]
fn legacy_db_gains_consolidation_schema_and_reopens_idempotently() {
    let tmp = tempdir().unwrap();
    let db_path = tmp.path().join("pre_consolidation.db");
    {
        let conn = Connection::open(&db_path).unwrap();
        conn.execute(
            "CREATE TABLE chunks (
                chunk_id TEXT PRIMARY KEY,
                tenant_id TEXT NOT NULL,
                project_id TEXT,
                segment_id INTEGER NOT NULL,
                ordinal INTEGER NOT NULL,
                chunk_type TEXT NOT NULL,
                status TEXT NOT NULL DEFAULT 'final',
                timestamp_created INTEGER NOT NULL,
                hash TEXT NOT NULL,
                source_uri TEXT
            )",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO chunks (
                chunk_id, tenant_id, segment_id, ordinal, chunk_type,
                status, timestamp_created, hash
             ) VALUES (?1, 'legacy_tenant', 0, 0, 'doc', 'final', 1, 'h')",
            ["019d0000-0000-7000-8000-000000000011"],
        )
        .unwrap();
        conn.execute_batch(
            "CREATE TABLE consolidation_runs (
                 run_id TEXT PRIMARY KEY,
                 tenant_id TEXT NOT NULL,
                 project_id TEXT,
                 input_hash TEXT NOT NULL,
                 state TEXT NOT NULL,
                 consolidator TEXT NOT NULL,
                 prompt_hash TEXT,
                 response_hash TEXT,
                 validation_result TEXT,
                 error TEXT,
                 created_at_ms INTEGER NOT NULL,
                 updated_at_ms INTEGER NOT NULL
             );",
        )
        .unwrap();
    }

    for reopen in 0..2 {
        let store = SqliteMetadataStore::open(&db_path).unwrap();
        let conn = store.pool.get();
        for table in [
            "consolidation_runs",
            "consolidation_entries",
            "memory_lineage",
        ] {
            let exists: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = ?1",
                    [table],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(exists, 1, "missing {table} after reopen {reopen}");
        }
        for column in [
            "sparse_cleanup_done",
            "consolidator_command",
            "consolidator_model",
            "consolidator_version",
            "audit_artifact_path",
            "promotion_requested",
        ] {
            let count: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM pragma_table_info('consolidation_runs') WHERE name = ?1",
                    [column],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(count, 1, "missing {column} after reopen {reopen}");
        }
    }

    let store = SqliteMetadataStore::open(&db_path).unwrap();
    let legacy = store
        .get(
            &TenantId::new("legacy_tenant").unwrap(),
            &ChunkId::parse("019d0000-0000-7000-8000-000000000011").unwrap(),
        )
        .unwrap()
        .expect("legacy row survives consolidation schema migration");
    assert_eq!(legacy.status, ChunkStatus::Final);
}

#[test]
fn detect_chunks_unique_shape_classification_cases() {
    let cases = [
        (
            "spaced_legacy",
            "CREATE TABLE chunks (chunk_id TEXT PRIMARY KEY, tenant_id TEXT NOT NULL, segment_id INTEGER NOT NULL, ordinal INTEGER NOT NULL, UNIQUE (segment_id, ordinal));",
            ChunksUniqueShape::Legacy,
        ),
        (
            "named_legacy",
            "CREATE TABLE chunks (chunk_id TEXT PRIMARY KEY, tenant_id TEXT NOT NULL, segment_id INTEGER NOT NULL, ordinal INTEGER NOT NULL, CONSTRAINT chunks_legacy_uniq UNIQUE(segment_id, ordinal));",
            ChunksUniqueShape::Legacy,
        ),
        (
            "tenant_scoped",
            "CREATE TABLE chunks (chunk_id TEXT PRIMARY KEY, tenant_id TEXT NOT NULL, segment_id INTEGER NOT NULL, ordinal INTEGER NOT NULL, UNIQUE(tenant_id, segment_id, ordinal));",
            ChunksUniqueShape::TenantScoped,
        ),
        (
            "manual_unique_index_origin_c",
            "CREATE TABLE chunks (chunk_id TEXT PRIMARY KEY, segment_id INTEGER NOT NULL, ordinal INTEGER NOT NULL); CREATE UNIQUE INDEX chunks_manual_uniq ON chunks(segment_id, ordinal);",
            ChunksUniqueShape::Other,
        ),
        ("empty_db", "", ChunksUniqueShape::Other),
        (
            "foreign_schema",
            "CREATE TABLE chunks (chunk_id TEXT PRIMARY KEY, foreign_field TEXT, UNIQUE(foreign_field));",
            ChunksUniqueShape::Other,
        ),
    ];

    for (label, ddl, expected) in cases {
        let conn = Connection::open_in_memory().unwrap();
        if !ddl.is_empty() {
            conn.execute_batch(ddl).unwrap();
        }
        assert_eq!(
            detect_chunks_unique_shape(&conn).unwrap(),
            expected,
            "case {label}"
        );
    }
}

#[test]
fn begin_consolidation_run_is_idempotent_by_scope_and_input() {
    let store = SqliteMetadataStore::open_in_memory().unwrap();
    let source = seed_scoped_chunk(&store, "t", Some("p"), ChunkStatus::Final);
    let candidate = seed_scoped_chunk(&store, "t", Some("p"), ChunkStatus::Candidate);
    let (first, entries, lineage) = consolidation_plan(
        &source.tenant_id,
        Some("p"),
        "same-input",
        &source.chunk_id,
        &candidate.chunk_id,
    );
    let created = store
        .begin_consolidation_run(&first, &entries, &lineage)
        .unwrap();
    assert_eq!(created.run_id, first.run_id);

    let other_candidate = seed_scoped_chunk(&store, "t", Some("p"), ChunkStatus::Candidate);
    let (duplicate, duplicate_entries, duplicate_lineage) = consolidation_plan(
        &source.tenant_id,
        Some("p"),
        "same-input",
        &source.chunk_id,
        &other_candidate.chunk_id,
    );
    let reused = store
        .begin_consolidation_run(&duplicate, &duplicate_entries, &duplicate_lineage)
        .unwrap();
    assert_eq!(reused.run_id, first.run_id);
    assert_ne!(reused.run_id, duplicate.run_id);
    assert_eq!(
        store
            .get_consolidation_entries(&first.run_id)
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn project_and_tenant_wide_consolidation_promotion_semantics() {
    let store = SqliteMetadataStore::open_in_memory().unwrap();

    // 1. Project-scoped promotion is atomic, idempotent, supersedes source, and tracks sparse cleanup.
    let src = seed_scoped_chunk(&store, "t", Some("p"), ChunkStatus::Final);
    let cand = seed_scoped_chunk(&store, "t", Some("p"), ChunkStatus::Candidate);
    let (run, entries, lineage) = consolidation_plan(
        &src.tenant_id,
        Some("p"),
        "project-input",
        &src.chunk_id,
        &cand.chunk_id,
    );
    store
        .begin_consolidation_run(&run, &entries, &lineage)
        .unwrap();
    validate_planned_run(&store, &run.run_id);

    assert_eq!(
        store
            .atomic_promote_consolidation_run(&run.run_id, 400)
            .unwrap(),
        PromotionOutcome::Committed
    );
    assert_eq!(
        store
            .atomic_promote_consolidation_run(&run.run_id, 500)
            .unwrap(),
        PromotionOutcome::AlreadyCommitted
    );
    let src_after = store.get(&src.tenant_id, &src.chunk_id).unwrap().unwrap();
    let cand_after = store.get(&cand.tenant_id, &cand.chunk_id).unwrap().unwrap();
    assert_eq!(src_after.status, ChunkStatus::Superseded);
    assert_eq!(
        src_after.lifecycle.superseded_by,
        Some(cand.chunk_id.clone())
    );
    assert_eq!(cand_after.status, ChunkStatus::Final);
    assert_eq!(
        store
            .get_consolidation_run(&run.run_id)
            .unwrap()
            .unwrap()
            .state,
        ConsolidationState::Committed
    );
    let pending = store
        .list_consolidation_runs_pending_sparse_cleanup(10)
        .unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].run_id, run.run_id);
    assert!(store
        .mark_consolidation_sparse_cleanup_done(&run.run_id, 600)
        .unwrap());
    assert!(store
        .list_consolidation_runs_pending_sparse_cleanup(10)
        .unwrap()
        .is_empty());
    assert!(
        store
            .get_consolidation_run(&run.run_id)
            .unwrap()
            .unwrap()
            .sparse_cleanup_done
    );

    // 2. Tenant-wide promotion keeps project-scoped source active (Final).
    let tw_src = seed_scoped_chunk(&store, "t", Some("owned"), ChunkStatus::Final);
    let tw_cand = seed_scoped_chunk(&store, "t", None, ChunkStatus::Candidate);
    let (tw_run, tw_entries, tw_lineage) = consolidation_plan(
        &tw_src.tenant_id,
        None,
        "tenant-input",
        &tw_src.chunk_id,
        &tw_cand.chunk_id,
    );
    store
        .begin_consolidation_run(&tw_run, &tw_entries, &tw_lineage)
        .unwrap();
    validate_planned_run(&store, &tw_run.run_id);
    store
        .atomic_promote_consolidation_run(&tw_run.run_id, 400)
        .unwrap();
    assert_eq!(
        store
            .get(&tw_src.tenant_id, &tw_src.chunk_id)
            .unwrap()
            .unwrap()
            .status,
        ChunkStatus::Final
    );
    assert_eq!(
        store
            .get(&tw_cand.tenant_id, &tw_cand.chunk_id)
            .unwrap()
            .unwrap()
            .status,
        ChunkStatus::Final
    );
}

#[test]
fn promotion_conflict_and_post_validation_expiry_roll_back() {
    let store = SqliteMetadataStore::open_in_memory().unwrap();

    // 1. Source superseded after validation causes rollback.
    let src1 = seed_scoped_chunk(&store, "t", Some("p"), ChunkStatus::Final);
    let cand1 = seed_scoped_chunk(&store, "t", Some("p"), ChunkStatus::Candidate);
    let (run1, entries1, lineage1) = consolidation_plan(
        &src1.tenant_id,
        Some("p"),
        "conflict-input",
        &src1.chunk_id,
        &cand1.chunk_id,
    );
    store
        .begin_consolidation_run(&run1, &entries1, &lineage1)
        .unwrap();
    validate_planned_run(&store, &run1.run_id);
    store
        .update_lifecycle(
            &src1.tenant_id,
            &src1.chunk_id,
            &LifecycleDelta {
                status: Some(ChunkStatus::Superseded),
                ..Default::default()
            },
        )
        .unwrap();
    assert!(store
        .atomic_promote_consolidation_run(&run1.run_id, 400)
        .is_err());
    assert_eq!(
        store
            .get(&cand1.tenant_id, &cand1.chunk_id)
            .unwrap()
            .unwrap()
            .status,
        ChunkStatus::Candidate
    );
    assert_eq!(
        store
            .get_consolidation_run(&run1.run_id)
            .unwrap()
            .unwrap()
            .state,
        ConsolidationState::Validated
    );

    // 2. Source expiring before promotion timestamp causes rollback.
    let src2 = seed_scoped_chunk(&store, "t", Some("p"), ChunkStatus::Final);
    let cand2 = seed_scoped_chunk(&store, "t", Some("p"), ChunkStatus::Candidate);
    let (run2, entries2, lineage2) = consolidation_plan(
        &src2.tenant_id,
        Some("p"),
        "expired-source-input",
        &src2.chunk_id,
        &cand2.chunk_id,
    );
    store
        .begin_consolidation_run(&run2, &entries2, &lineage2)
        .unwrap();
    validate_planned_run(&store, &run2.run_id);
    store
        .update_lifecycle(
            &src2.tenant_id,
            &src2.chunk_id,
            &LifecycleDelta {
                expires_at_ms: Some(Some(350)),
                ..Default::default()
            },
        )
        .unwrap();
    assert!(store
        .atomic_promote_consolidation_run(&run2.run_id, 400)
        .is_err());
    assert_eq!(
        store
            .get(&cand2.tenant_id, &cand2.chunk_id)
            .unwrap()
            .unwrap()
            .status,
        ChunkStatus::Candidate
    );
    assert_eq!(
        store
            .get(&src2.tenant_id, &src2.chunk_id)
            .unwrap()
            .unwrap()
            .status,
        ChunkStatus::Final
    );
    assert_eq!(
        store
            .get_consolidation_run(&run2.run_id)
            .unwrap()
            .unwrap()
            .state,
        ConsolidationState::Validated
    );
}

#[test]
fn update_lifecycle_overlay_and_triple_state_clears() {
    let store = SqliteMetadataStore::open_in_memory().unwrap();
    let meta = seed_chunk(&store, "t");
    let new_id = ChunkId::new();

    store
        .update_lifecycle(
            &meta.tenant_id,
            &meta.chunk_id,
            &LifecycleDelta {
                status: Some(ChunkStatus::Superseded),
                superseded_by: Some(new_id.clone()),
                expires_at_ms: Some(Some(1_000_000)),
                review_after_ms: Some(Some(2_000_000)),
                lifecycle_updated_at_ms: Some(1_700_000_000_000),
                ..Default::default()
            },
        )
        .unwrap();
    let r1 = store.get(&meta.tenant_id, &meta.chunk_id).unwrap().unwrap();
    assert_eq!(r1.status, ChunkStatus::Superseded);
    assert_eq!(r1.lifecycle.superseded_by.as_ref(), Some(&new_id));
    assert_eq!(r1.lifecycle.expires_at_ms, Some(1_000_000));
    assert_eq!(r1.lifecycle.review_after_ms, Some(2_000_000));
    assert_eq!(r1.lifecycle.lifecycle_updated_at_ms, 1_700_000_000_000);

    // Clear both optional timestamps via Some(None).
    store
        .update_lifecycle(
            &meta.tenant_id,
            &meta.chunk_id,
            &LifecycleDelta {
                expires_at_ms: Some(None),
                review_after_ms: Some(None),
                ..Default::default()
            },
        )
        .unwrap();
    let r2 = store.get(&meta.tenant_id, &meta.chunk_id).unwrap().unwrap();
    assert!(r2.lifecycle.expires_at_ms.is_none());
    assert!(r2.lifecycle.review_after_ms.is_none());
}

#[test]
fn atomic_supersede_links_rows_and_rolls_back_on_missing_endpoints() {
    let store = SqliteMetadataStore::open_in_memory().unwrap();
    let old = seed_chunk(&store, "t");
    let new = seed_chunk(&store, "t");
    let bogus = ChunkId::new();

    // Missing old chunk leaves new untouched.
    assert!(store
        .atomic_supersede(&new.tenant_id, &bogus, &new.chunk_id, 1_900_000_000_000)
        .is_err());
    let new_before = store.get(&new.tenant_id, &new.chunk_id).unwrap().unwrap();
    assert!(new_before.lifecycle.supersedes.is_none());
    assert_eq!(new_before.lifecycle.lifecycle_updated_at_ms, 0);

    // Missing new chunk leaves old untouched.
    let old_before = store.get(&old.tenant_id, &old.chunk_id).unwrap().unwrap();
    assert!(store
        .atomic_supersede(&old.tenant_id, &old.chunk_id, &bogus, 1_900_000_000_000)
        .is_err());
    let old_after_err = store.get(&old.tenant_id, &old.chunk_id).unwrap().unwrap();
    assert_eq!(old_after_err.status, old_before.status);
    assert!(old_after_err.lifecycle.superseded_by.is_none());
    assert_eq!(
        old_after_err.lifecycle.lifecycle_updated_at_ms,
        old_before.lifecycle.lifecycle_updated_at_ms
    );

    // Valid pair links both rows atomically.
    store
        .atomic_supersede(
            &old.tenant_id,
            &old.chunk_id,
            &new.chunk_id,
            1_800_000_000_000,
        )
        .unwrap();
    let old_r = store.get(&old.tenant_id, &old.chunk_id).unwrap().unwrap();
    let new_r = store.get(&new.tenant_id, &new.chunk_id).unwrap().unwrap();
    assert_eq!(old_r.status, ChunkStatus::Superseded);
    assert_eq!(old_r.lifecycle.superseded_by.as_ref(), Some(&new.chunk_id));
    assert_eq!(old_r.lifecycle.lifecycle_updated_at_ms, 1_800_000_000_000);
    assert_eq!(new_r.lifecycle.supersedes.as_ref(), Some(&old.chunk_id));
    assert_eq!(new_r.lifecycle.lifecycle_updated_at_ms, 1_800_000_000_000);
}

#[test]
fn list_expired_before_and_canonical_text_filtering() {
    let store = SqliteMetadataStore::open_in_memory().unwrap();
    let tenant = TenantId::new("t").unwrap();

    // 1. list_expired_before returns only Final rows expiring before cutoff.
    let early = seed_chunk(&store, "t");
    store
        .update_lifecycle(
            &tenant,
            &early.chunk_id,
            &LifecycleDelta {
                expires_at_ms: Some(Some(500)),
                ..Default::default()
            },
        )
        .unwrap();
    let already_expired = seed_chunk(&store, "t");
    store
        .update_lifecycle(
            &tenant,
            &already_expired.chunk_id,
            &LifecycleDelta {
                expires_at_ms: Some(Some(500)),
                status: Some(ChunkStatus::Expired),
                ..Default::default()
            },
        )
        .unwrap();
    let later = seed_chunk(&store, "t");
    store
        .update_lifecycle(
            &tenant,
            &later.chunk_id,
            &LifecycleDelta {
                expires_at_ms: Some(Some(2000)),
                ..Default::default()
            },
        )
        .unwrap();
    let _never = seed_chunk(&store, "t");
    assert_eq!(
        store.list_expired_before(&tenant, 1000).unwrap(),
        vec![early.chunk_id]
    );

    // 2. list_by_canonical_text filters by project and text.
    let mut a = seed_chunk(&store, "t");
    a.project_id = Some("proj_a".to_string());
    a.canonical_text = Some("alpha".to_string());
    store.insert(&a).unwrap();
    let mut b = seed_chunk(&store, "t");
    b.project_id = Some("proj_b".to_string());
    b.canonical_text = Some("alpha".to_string());
    store.insert(&b).unwrap();
    let mut c = seed_chunk(&store, "t");
    c.project_id = Some("proj_a".to_string());
    c.canonical_text = Some("beta".to_string());
    store.insert(&c).unwrap();

    let scoped = store
        .list_by_canonical_text(&tenant, Some("proj_a"), "alpha")
        .unwrap();
    assert_eq!(scoped.len(), 1);
    assert_eq!(scoped[0].chunk_id, a.chunk_id);
    let all_proj: std::collections::HashSet<_> = store
        .list_by_canonical_text(&tenant, None, "alpha")
        .unwrap()
        .into_iter()
        .map(|m| m.chunk_id)
        .collect();
    assert_eq!(
        all_proj,
        std::collections::HashSet::from([a.chunk_id, b.chunk_id])
    );
    assert!(store
        .list_by_canonical_text(&tenant, None, "gamma")
        .unwrap()
        .is_empty());
}

#[test]
fn digest_rows_split_scope_status_and_unscoped_rows() {
    let store = SqliteMetadataStore::open_in_memory().unwrap();
    let tenant = TenantId::new("tenant_digest").unwrap();
    let row = |project: Option<&str>, status: ChunkStatus, ordinal: u32| {
        let mut row = create_test_metadata("tenant_digest", &ChunkId::new());
        row.project_id = project.map(str::to_string);
        row.status = status;
        row.ordinal = ordinal;
        row.timestamp_created = 100 + ordinal as i64;
        row
    };
    let rows = vec![
        row(Some("main"), ChunkStatus::Final, 0),
        row(Some("alias"), ChunkStatus::Final, 1),
        row(Some("main"), ChunkStatus::Superseded, 2),
        row(Some("other"), ChunkStatus::Final, 3),
        row(None, ChunkStatus::Final, 4),
        row(None, ChunkStatus::Deleted, 5),
    ];
    store.insert_many(&rows).unwrap();

    let scope = DigestScope {
        project_ids: vec!["main".to_string(), "alias".to_string()],
        include_unscoped: false,
    };
    let ordinals = |rows: Vec<ChunkMetadata>| rows.iter().map(|r| r.ordinal).collect::<Vec<_>>();
    assert_eq!(
        ordinals(
            store
                .list_digest_rows(&tenant, DigestRows::InScope(&scope), 10)
                .unwrap()
        ),
        vec![1, 0]
    );
    assert_eq!(
        ordinals(
            store
                .list_digest_rows(&tenant, DigestRows::OutOfScope(&scope), 10)
                .unwrap()
        ),
        vec![4, 3]
    );
    assert_eq!(
        ordinals(
            store
                .list_digest_rows(&tenant, DigestRows::OutOfScope(&scope), 1)
                .unwrap()
        ),
        vec![4]
    );
    let counts = DigestCounts {
        visible: 2,
        experience_projections: 0,
        generated_digests: 0,
        not_visible: 1,
    };
    assert_eq!(
        store.count_digest_rows(&tenant, &scope).unwrap(),
        DigestScopeCounts {
            inside: counts,
            outside: counts,
        }
    );

    let unscoped = DigestScope {
        project_ids: Vec::new(),
        include_unscoped: true,
    };
    assert_eq!(
        ordinals(
            store
                .list_digest_rows(&tenant, DigestRows::InScope(&unscoped), 10)
                .unwrap()
        ),
        vec![4]
    );
    let ucounts = store.count_digest_rows(&tenant, &unscoped).unwrap();
    assert_eq!((ucounts.inside.visible, ucounts.inside.not_visible), (1, 1));
    assert_eq!(
        (ucounts.outside.visible, ucounts.outside.not_visible),
        (3, 1)
    );
}
